use libpulse_binding::{
    callbacks::ListResult,
    context::{
        Context, FlagSet as ContextFlagSet, State as ContextState,
        introspect::SinkInfo as PASinkInfo,
        subscribe::{Facility, InterestMaskSet},
    },
    mainloop::threaded::Mainloop,
    volume::{ChannelVolumes, Volume},
};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::{
    device::{Device, DeviceId},
    event::CoreEvent,
    protocol::{PacketType, ProtocolPacket},
};

const MAX_VOLUME: u32 = 0x10000;

// ---------------------------------------------------------------------------
// Protocol types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SinkInfo {
    pub name: String,
    pub description: String,
    pub muted: bool,
    pub volume: u32,
    #[serde(rename = "maxVolume")]
    pub max_volume: u32,
    pub enabled: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SystemVolume {
    #[serde(rename = "sinkList")]
    pub sink_list: Vec<SinkInfo>,
}

/// Outgoing per-sink change, the short form of a `kdeconnect.systemvolume` packet.
#[derive(Debug, Clone, Serialize)]
struct SinkUpdate<'a> {
    name: &'a str,
    volume: u32,
    muted: bool,
    enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemVolumeRequest {
    #[serde(rename = "requestSinks")]
    pub request_sinks: Option<bool>,
    pub name: Option<String>,
    pub volume: Option<u32>,
    pub muted: Option<bool>,
    pub enabled: Option<bool>,
}

// ---------------------------------------------------------------------------
// Internal PA thread messages
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum PaMessage {
    GetSinks,
    SinksChanged,
    SetSinkVolume(String, u32),
    SetSinkMute(String, bool),
}

// ---------------------------------------------------------------------------
// Connection wrapper
// ---------------------------------------------------------------------------

/// One device's PulseAudio worker. Owned by the engine; dropping it ends the worker.
#[derive(Clone)]
pub struct PaConnection {
    tx: mpsc::UnboundedSender<PaMessage>,
    initialized: Arc<AtomicBool>,
}

impl PaConnection {
    fn send(&self, msg: PaMessage) {
        let _ = self.tx.send(msg);
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

impl SystemVolumeRequest {
    pub fn handle(&self, device: &Device, conn: Option<&PaConnection>) {
        info!(
            "[systemvolume] handle called: request_sinks={:?} name={:?} volume={:?} muted={:?}",
            self.request_sinks, self.name, self.volume, self.muted
        );
        let Some(conn) = conn else {
            warn!("[systemvolume] no PA connection for {}", device.device_id);
            return;
        };

        if self.request_sinks == Some(true) {
            debug!("[systemvolume] phone requested sink list");
            conn.send(PaMessage::GetSinks);
            return;
        }

        if !conn.initialized.load(Ordering::Acquire) {
            return;
        }

        if let Some(name) = self
            .name
            .clone()
            .filter(|name| !name.is_empty() && !name.contains('\0'))
        {
            if let Some(vol) = self.volume {
                debug!("[systemvolume] set volume {} on '{}'", vol, name);
                conn.send(PaMessage::SetSinkVolume(name.clone(), vol.min(MAX_VOLUME)));
            }
            if let Some(muted) = self.muted {
                debug!("[systemvolume] set mute {} on '{}'", muted, name);
                conn.send(PaMessage::SetSinkMute(name, muted));
            }
        }
    }
}

impl PaConnection {
    /// Start the persistent PA thread for this device. The thread ends once the
    /// returned handle and its clones are dropped.
    pub fn start(device_id: DeviceId, core_tx: mpsc::UnboundedSender<CoreEvent>) -> Self {
        info!("[systemvolume] starting PA worker for {}", device_id.0);
        let (tx, rx) = mpsc::unbounded_channel::<PaMessage>();
        let changes = tx.downgrade();
        let initialized = Arc::new(AtomicBool::new(false));
        let worker_initialized = initialized.clone();
        std::thread::spawn(move || pa_thread(device_id, core_tx, rx, changes, worker_initialized));
        Self { tx, initialized }
    }
}

// ---------------------------------------------------------------------------
// PA thread — persistent connection with exponential backoff retry
// ---------------------------------------------------------------------------

fn pa_thread(
    device_id: DeviceId,
    core_tx: mpsc::UnboundedSender<CoreEvent>,
    mut rx: mpsc::UnboundedReceiver<PaMessage>,
    changes: mpsc::WeakUnboundedSender<PaMessage>,
    initialized: Arc<AtomicBool>,
) {
    let mut retry_count: u32 = 0;

    'outer: while !rx.is_closed() {
        if retry_count > 0 {
            let delay_ms = (100u64 * (1u64 << (retry_count - 1).min(6))).min(5000);
            info!(
                "[systemvolume] PA reconnect in {}ms (attempt {})",
                delay_ms, retry_count
            );
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }

        let mut mainloop = match Mainloop::new() {
            Some(m) => m,
            None => {
                warn!("[systemvolume] could not create the PulseAudio main loop");
                retry_count += 1;
                continue;
            }
        };

        let mut context = match Context::new(&mainloop, "kdeconnect-systemvolume") {
            Some(c) => c,
            None => {
                warn!("[systemvolume] could not create the PulseAudio context");
                retry_count += 1;
                continue;
            }
        };

        mainloop.lock();

        let server = std::env::var("PULSE_SERVER").ok();
        let server_ref = server.as_deref();
        info!("[systemvolume] connecting to: {:?}", server_ref);
        if context
            .connect(server_ref, ContextFlagSet::NOFLAGS, None)
            .is_err()
        {
            warn!("[systemvolume] could not connect to PulseAudio");
            mainloop.unlock();
            retry_count += 1;
            continue;
        }

        if mainloop.start().is_err() {
            warn!("[systemvolume] could not start the PulseAudio main loop");
            mainloop.unlock();
            retry_count += 1;
            continue;
        }

        info!("[systemvolume] connecting to PulseAudio...");

        // Wait for context ready with timeout.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let ready = loop {
            match context.get_state() {
                ContextState::Ready => break true,
                ContextState::Failed | ContextState::Terminated => break false,
                _ => {
                    if std::time::Instant::now() > deadline {
                        warn!("[systemvolume] connection to PulseAudio timed out after 5 seconds");
                        break false;
                    }
                    // Use timed wait instead of blocking wait
                    mainloop.unlock();
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    mainloop.lock();
                }
            }
        };

        if !ready {
            mainloop.unlock();
            context.disconnect();
            mainloop.stop();
            retry_count += 1;
            continue;
        }

        info!("[systemvolume] PA connected");
        retry_count = 0;

        // A server change can switch the default output without changing a sink.
        let changes = changes.clone();
        context.set_subscribe_callback(Some(Box::new(move |facility, _op, _index| {
            if matches!(facility, Some(Facility::Sink | Facility::Server))
                && let Some(tx) = changes.upgrade()
            {
                let _ = tx.send(PaMessage::SinksChanged);
            }
        })));
        context.subscribe(InterestMaskSet::SINK | InterestMaskSet::SERVER, |_| {});

        mainloop.unlock();
        // Never replay commands from before the audio server reconnected.
        while rx.try_recv().is_ok() {}
        let mut previous = enumerate_sinks(&mut mainloop, &context);
        if let Some(sinks) = &previous {
            send_sink_list(sinks, &device_id, &core_tx, &initialized);
        }

        // Message loop.
        while !rx.is_closed() {
            // Check context is still alive.
            mainloop.lock();
            let state = context.get_state();
            mainloop.unlock();

            match state {
                ContextState::Ready => {}
                _ => {
                    initialized.store(false, Ordering::Release);
                    warn!("[systemvolume] lost the PulseAudio connection; reconnecting");
                    context.disconnect();
                    mainloop.stop();
                    retry_count += 1;
                    continue 'outer;
                }
            }

            match rx.try_recv() {
                Ok(message @ (PaMessage::GetSinks | PaMessage::SinksChanged)) => {
                    if let Some(sinks) = enumerate_sinks(&mut mainloop, &context) {
                        if let Some(old) = previous
                            .as_deref()
                            .filter(|_| matches!(message, PaMessage::SinksChanged))
                            && let Some(updates) = sink_updates(old, &sinks)
                        {
                            for packet in updates {
                                send_sink_packet(packet, &device_id, &core_tx);
                            }
                        } else {
                            send_sink_list(&sinks, &device_id, &core_tx, &initialized);
                        }
                        previous = Some(sinks);
                    }
                }
                Ok(PaMessage::SetSinkVolume(name, volume))
                    if initialized.load(Ordering::Acquire) =>
                {
                    set_volume(&mut mainloop, &context, &name, volume);
                }
                Ok(PaMessage::SetSinkMute(name, muted)) if initialized.load(Ordering::Acquire) => {
                    info!("[systemvolume] set mute {} on '{}'", muted, name);
                    set_mute(&mut mainloop, &context, &name, muted);
                }
                Ok(_) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    // Nothing pending — yield briefly.
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        context.disconnect();
        mainloop.stop();
    }
}

// ---------------------------------------------------------------------------
// PA operations
// ---------------------------------------------------------------------------

/// Polls a PulseAudio operation until it completes or `timeout_secs` elapses.
/// The threaded mainloop's lock must be held by the caller before calling this
/// and is held again on return; the loop releases it between checks so PA's
/// background thread can make progress. Returns false on timeout.
fn wait_for_operation<T: ?Sized>(
    mainloop: &mut Mainloop,
    op: &libpulse_binding::operation::Operation<T>,
    timeout_secs: u64,
) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    while op.get_state() == libpulse_binding::operation::State::Running {
        if std::time::Instant::now() > deadline {
            return false;
        }
        mainloop.unlock();
        std::thread::sleep(std::time::Duration::from_millis(50));
        mainloop.lock();
    }
    true
}

fn enumerate_sinks(mainloop: &mut Mainloop, context: &Context) -> Option<Vec<SinkInfo>> {
    // First get the default sink name.
    let default_sink: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let default_sink_cb = Arc::clone(&default_sink);

    mainloop.lock();
    let introspect = context.introspect();
    let op = introspect.get_server_info(move |info| {
        *default_sink_cb
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            info.default_sink_name.as_deref().map(|s| s.to_string());
    });

    if !wait_for_operation(mainloop, &op, 3) {
        warn!("[systemvolume] get_server_info timed out");
        mainloop.unlock();
        return None;
    }
    mainloop.unlock();

    let default_name = default_sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    info!("[systemvolume] default sink: {:?}", default_name);

    // Now enumerate sinks.
    let sinks: Arc<Mutex<Vec<SinkInfo>>> = Arc::new(Mutex::new(Vec::new()));
    let sinks_cb = Arc::clone(&sinks);
    let default_name_cb = default_name.clone();

    mainloop.lock();
    let op = introspect.get_sink_info_list(move |result| {
        if let ListResult::Item(info) = result
            && let Some(sink) = pa_sink_to_info(info, &default_name_cb)
        {
            sinks_cb
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(sink);
        }
    });

    if !wait_for_operation(mainloop, &op, 5) {
        warn!("[systemvolume] enumerate_sinks timed out");
        mainloop.unlock();
        return None;
    }
    mainloop.unlock();

    Arc::try_unwrap(sinks).ok()?.into_inner().ok()
}

fn set_volume(mainloop: &mut Mainloop, context: &Context, name: &str, volume: u32) {
    let channels = Arc::new(Mutex::new(None));
    let channels_cb = Arc::clone(&channels);

    mainloop.lock();
    let mut introspect = context.introspect();
    let op = introspect.get_sink_info_by_name(name, move |result| {
        if let ListResult::Item(info) = result {
            *channels_cb
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(info.channel_map.len());
        }
    });

    let ready = wait_for_operation(mainloop, &op, 3);
    let channels = *channels
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(ch) = channels.filter(|&ch| ready && ch > 0) else {
        mainloop.unlock();
        return;
    };
    let mut cvol = ChannelVolumes::default();
    cvol.set(ch, Volume(volume));

    let op = introspect.set_sink_volume_by_name(name, &cvol, None::<Box<dyn FnMut(bool)>>);
    wait_for_operation(mainloop, &op, 3);
    mainloop.unlock();
}

fn set_mute(mainloop: &mut Mainloop, context: &Context, name: &str, muted: bool) {
    mainloop.lock();
    let mut introspect = context.introspect();
    let op = introspect.set_sink_mute_by_name(name, muted, None::<Box<dyn FnMut(bool)>>);
    wait_for_operation(mainloop, &op, 3);
    mainloop.unlock();
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn pa_sink_to_info(info: &PASinkInfo, default_sink: &Option<String>) -> Option<SinkInfo> {
    let name = info.name.as_deref()?.to_string();
    let description = info.description.as_deref().unwrap_or(&name).to_string();
    let enabled = default_sink.as_deref() == Some(name.as_str());
    info!(
        "[systemvolume] sink '{}' volume={} max={} enabled={}",
        name,
        info.volume.avg().0,
        MAX_VOLUME,
        enabled
    );
    Some(SinkInfo {
        name,
        description,
        muted: info.mute,
        volume: info.volume.avg().0,
        max_volume: MAX_VOLUME,
        enabled,
    })
}

/// Keep the phone's existing sink objects when only their values changed.
/// A different output layout needs a complete list instead.
fn sink_updates(old: &[SinkInfo], new: &[SinkInfo]) -> Option<Vec<ProtocolPacket>> {
    if old.len() != new.len()
        || old.iter().zip(new).any(|(a, b)| {
            a.name != b.name || a.description != b.description || a.max_volume != b.max_volume
        })
    {
        return None;
    }

    Some(
        old.iter()
            .zip(new)
            .filter(|(a, b)| a != b)
            .map(|(_, sink)| {
                ProtocolPacket::from_body(
                    PacketType::SystemVolume,
                    &SinkUpdate {
                        name: &sink.name,
                        volume: sink.volume,
                        muted: sink.muted,
                        enabled: sink.enabled,
                    },
                )
            })
            .collect(),
    )
}

fn send_sink_list(
    sinks: &[SinkInfo],
    device_id: &DeviceId,
    core_tx: &mpsc::UnboundedSender<CoreEvent>,
    initialized: &AtomicBool,
) {
    let packet = ProtocolPacket::from_body(
        PacketType::SystemVolume,
        &SystemVolume {
            sink_list: sinks.to_vec(),
        },
    );
    let queued = send_sink_packet(packet, device_id, core_tx);
    initialized.store(queued && !sinks.is_empty(), Ordering::Release);
}

fn send_sink_packet(
    packet: ProtocolPacket,
    device_id: &DeviceId,
    core_tx: &mpsc::UnboundedSender<CoreEvent>,
) -> bool {
    core_tx
        .send(CoreEvent::SendPacket {
            device: device_id.clone(),
            packet,
        })
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn phone_volume_starts_from_the_pc_and_updates_after_initialization() {
        let device = Device {
            device_id: DeviceId("volume-test".into()),
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let initialized = Arc::new(AtomicBool::new(false));
        let conn = PaConnection {
            tx,
            initialized: initialized.clone(),
        };
        let set = SystemVolumeRequest {
            request_sinks: None,
            name: Some("speakers".into()),
            volume: Some(45_875),
            muted: None,
            enabled: None,
        };
        set.handle(&device, Some(&conn));
        assert!(
            rx.try_recv().is_err(),
            "the phone must not overwrite the initial volume"
        );

        let initial = SinkInfo {
            name: "speakers".into(),
            description: "Speakers".into(),
            muted: false,
            volume: 32_768,
            max_volume: MAX_VOLUME,
            enabled: true,
        };
        let (core, mut packets) = mpsc::unbounded_channel();
        send_sink_list(
            std::slice::from_ref(&initial),
            &device.device_id,
            &core,
            &initialized,
        );
        let first = packets.try_recv().ok().and_then(|event| match event {
            CoreEvent::SendPacket { packet, .. } => Some(packet.body),
            _ => None,
        });
        assert_eq!(
            first.map(|body| body["sinkList"][0]["volume"].clone()),
            Some(32_768.into())
        );

        set.handle(&device, Some(&conn));
        assert!(
            matches!(rx.try_recv(), Ok(PaMessage::SetSinkVolume(name, 45_875)) if name == "speakers")
        );

        let changed = SinkInfo {
            volume: 45_875,
            ..initial.clone()
        };
        let updates = sink_updates(&[initial], std::slice::from_ref(&changed)).unwrap_or_default();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].body["volume"], 45_875);
        assert_eq!(updates[0].body["name"], "speakers");
        assert!(sink_updates(&[], std::slice::from_ref(&changed)).is_none());
        assert_eq!(
            sink_updates(
                std::slice::from_ref(&changed),
                std::slice::from_ref(&changed)
            )
            .map(|packets| packets.len()),
            Some(0)
        );
    }
}
