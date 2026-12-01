use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};
use tokio::{
    select,
    sync::{Mutex, mpsc},
};
use tracing::{debug, info};

use crate::{
    device::{Device, DeviceId, DeviceManager},
    event::{AppEvent, ConnectionEvent, CoreEvent},
    filetransfer::{FileTransfer, TransferAdapter},
    pairing::PairingManager,
    plugin_interface::PluginRegistry,
    plugins::{ping::Ping, share::ShareRequest},
    protocol::{DeviceFile, Pair},
    transport::{TcpTransport, TransportEvent, UdpTransport},
};

pub mod config;
pub mod contacts;
pub(crate) mod crypto;
pub mod device;
pub mod event;
pub mod filetransfer;
pub(crate) mod pairing;
pub mod plugin_config;
pub(crate) mod plugin_interface;
pub mod plugins;
pub(crate) mod protocol;
pub mod qsettings;
pub(crate) mod transport;
pub mod trust;

// Re-export commonly used protocol types for external crates
pub use protocol::{PacketType, ProtocolPacket};

pub static GLOBAL_CONFIG: OnceLock<config::Config> = OnceLock::new();

/// A desktop notification. On Windows it is shown as "Lasso"; without a
/// registered AppUserModelID, notify-rust shows it as Windows PowerShell.
pub(crate) fn toast() -> notify_rust::Notification {
    #[allow(unused_mut)]
    let mut notification = notify_rust::Notification::new();
    #[cfg(windows)]
    notification.app_id(windows_app_id());
    notification
}

/// Registers Lasso's AppUserModelID once, so toasts show as "Lasso".
#[cfg(windows)]
pub(crate) fn windows_app_id() -> &'static str {
    const APP_ID: &str = "Lasso";
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    REGISTERED.call_once(|| {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let key = format!(r"HKCU\Software\Classes\AppUserModelId\{APP_ID}");
        let status = std::process::Command::new("reg")
            .args(["add", &key, "/v", "DisplayName", "/d", APP_ID, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if !status.is_ok_and(|o| o.status.success()) {
            tracing::warn!("cannot register the notification app ID");
        }
    });
    APP_ID
}

/// The loaded configuration. Only `KdeConnectCore::new` sets it.
pub(crate) fn global_config() -> anyhow::Result<&'static config::Config> {
    GLOBAL_CONFIG
        .get()
        .ok_or_else(|| anyhow::anyhow!("KdeConnectCore is not initialised"))
}

pub struct KdeConnectCore {
    device_manager: Arc<DeviceManager>,
    pairing: Arc<PairingManager>,
    plugin_registry: Arc<PluginRegistry>,
    transport_rx: mpsc::UnboundedReceiver<TransportEvent>,
    writer_map: Arc<Mutex<HashMap<DeviceId, mpsc::UnboundedSender<ProtocolPacket>>>>,
    /// Tracks the conn_id of the most recently accepted connection per device.
    /// A `Disconnected` event whose conn_id doesn't match is from a superseded
    /// connection and is discarded so it cannot wipe a live writer_map entry.
    conn_id_map: Arc<Mutex<HashMap<DeviceId, u64>>>,
    event_tx: mpsc::UnboundedSender<CoreEvent>,
    event_rx: mpsc::UnboundedReceiver<CoreEvent>,
    udp_transport: Arc<UdpTransport>,
    out_tx: Arc<mpsc::UnboundedSender<AppEvent>>,
    in_rx: mpsc::UnboundedReceiver<AppEvent>,
    conn_tx: mpsc::UnboundedSender<ConnectionEvent>,
    mpris_conn_tx: mpsc::UnboundedSender<ConnectionEvent>,
    pending_pair: Arc<Mutex<std::collections::HashSet<DeviceId>>>,
    requested_sms_threads: Mutex<HashMap<DeviceId, std::collections::HashSet<i64>>>,
}

impl KdeConnectCore {
    pub async fn new() -> anyhow::Result<(Self, mpsc::UnboundedReceiver<ConnectionEvent>)> {
        let (out_tx, in_rx) = mpsc::unbounded_channel();
        let (conn_tx, conn_rx) = mpsc::unbounded_channel();
        let (mpris_conn_tx, mpris_conn_rx) = mpsc::unbounded_channel();

        let plugin_registry = Arc::new(PluginRegistry::new());

        let config = config::Config::load().await?;
        let config = GLOBAL_CONFIG.get_or_init(|| config);

        let (transport_tx, transport_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let writer_map = Arc::new(Mutex::new(HashMap::new()));
        let conn_id_map = Arc::new(Mutex::new(HashMap::new()));

        let device_manager = DeviceManager::new(event_tx.clone());
        let pairing = Arc::new(PairingManager::new(device_manager.clone()));

        let tcp_transport = TcpTransport::new(config, &transport_tx);
        let udp_transport = Arc::new(UdpTransport::new(config, &transport_tx).await?);

        tokio::spawn(async move {
            if let Err(e) = tcp_transport.listen().await {
                tracing::error!("TCP listener failed: {}", e);
            }
        });

        let udp = Arc::clone(&udp_transport);
        tokio::spawn(async move {
            let _ = udp.listen().await;
        });

        plugins::mpris::expose_phone_mpris(mpris_conn_rx, event_tx.clone());

        Ok((
            Self {
                device_manager: Arc::new(device_manager),
                pairing,
                plugin_registry,
                transport_rx,
                writer_map,
                conn_id_map,
                event_tx,
                event_rx,
                udp_transport,
                out_tx: Arc::new(out_tx),
                in_rx,
                conn_tx,
                mpris_conn_tx,
                pending_pair: Arc::new(Mutex::new(std::collections::HashSet::new())),
                requested_sms_threads: Mutex::new(HashMap::new()),
            },
            conn_rx,
        ))
    }

    pub async fn run_event_loop(&mut self) {
        info!("Starting KdeConnect event loop");

        #[cfg(target_os = "linux")]
        plugins::mpris::monitor_mpris((*self.device_manager).clone(), self.event_tx.clone());

        loop {
            select! {
                maybe = self.event_rx.recv() => {
                    match maybe {
                        Some(event) => self.core_events(event).await,
                        None => {
                            let _ = self.event_tx.send(CoreEvent::Error("CoreEvent channel closed".to_string()));
                        }
                    }
                }
                maybe_event = self.transport_rx.recv() => {
                    match maybe_event {
                        Some(event) => self.transport_events(event).await,
                        None => {
                            let _ = self.event_tx.send(CoreEvent::Error("Transport channel closed".to_string()));
                        }
                    }
                }
                maybe_kde = self.in_rx.recv() => {
                    match maybe_kde {
                        Some(event) => self.kde_events(event).await,
                        None => {
                            let _ = self.event_tx.send(CoreEvent::Error("KdeEvent channel closed".to_string()));
                        }
                    }
                }
            }
        }
    }

    async fn core_events(&self, event: CoreEvent) {
        let guard = self.writer_map.lock().await;

        match event {
            CoreEvent::PacketReceived { device, packet } => {
                info!("[core] packet received from device: {}", device);
                match self.device_manager.get_device(&device).await {
                    // As in KDE Connect: only paired devices reach plugins.
                    Some(device_obj)
                        if device_obj.pair_state == crate::device::PairState::Paired =>
                    {
                        let sms_batch = (packet.packet_type == PacketType::SmsMessages)
                            .then(|| {
                                serde_json::from_value::<crate::plugins::sms::SmsMessages>(
                                    packet.body.clone(),
                                )
                                .ok()
                            })
                            .flatten();
                        self.plugin_registry
                            .dispatch(
                                device_obj,
                                packet,
                                self.event_tx.clone(),
                                self.conn_tx.clone(),
                                self.mpris_conn_tx.clone(),
                            )
                            .await;
                        if let Some(batch) = sms_batch
                            && self
                                .plugin_registry
                                .is_plugin_enabled(&device.0, "sms")
                                .await
                            && let Some(sender) = guard.get(&device)
                            && let Some(seen) =
                                self.requested_sms_threads.lock().await.get_mut(&device)
                        {
                            for request in sms_history_requests(&batch, seen) {
                                let _ = sender.send(request);
                            }
                        }
                    }
                    Some(_) => debug!(
                        "[core] dropped {:?} from unpaired {}",
                        packet.packet_type, device
                    ),
                    None => {}
                }
            }
            CoreEvent::DeviceDiscovered(_device) => {
                debug!("[core] device discovered.");
            }
            CoreEvent::DevicePaired((device_id, device)) => {
                info!("[core] device paired: {}", device_id);

                if self
                    .plugin_registry
                    .is_plugin_enabled(&device_id.0, "contacts")
                    .await
                    && let Some(sender) = guard.get(&device_id)
                {
                    let contacts_pkt = ProtocolPacket::new(
                        PacketType::ContactsRequestAllUidsTimestamps,
                        serde_json::json!({}),
                    );
                    let _ = sender.send(contacts_pkt);
                }

                // Bootstrap MPRIS: request the phone's player list so
                // expose_phone_mpris can register D-Bus proxies for them.
                if self
                    .plugin_registry
                    .is_plugin_enabled(&device_id.0, "mpris")
                    .await
                    && let Some(sender) = guard.get(&device_id)
                {
                    let mpris_pkt = ProtocolPacket::from_body(
                        PacketType::MprisRequest,
                        &crate::plugins::mpris::MprisRequest {
                            request_player_list: Some(true),
                            ..Default::default()
                        },
                    );
                    let _ = sender.send(mpris_pkt);
                }

                if self
                    .plugin_registry
                    .is_plugin_enabled(&device_id.0, "notification")
                    .await
                    && let Some(sender) = guard.get(&device_id)
                {
                    let _ = sender.send(ProtocolPacket::new(
                        PacketType::NotificationRequest,
                        serde_json::json!({ "request": true }),
                    ));
                }

                if self
                    .plugin_registry
                    .is_plugin_enabled(&device_id.0, "sms")
                    .await
                    && let Some(sender) = guard.get(&device_id)
                {
                    self.requested_sms_threads
                        .lock()
                        .await
                        .entry(device_id.clone())
                        .or_default();
                    let _ = sender.send(ProtocolPacket::new(
                        PacketType::SmsRequestConversations,
                        serde_json::json!({}),
                    ));
                }

                let conn_event = ConnectionEvent::DevicePaired((device_id, device));
                self.broadcast_conn_event(conn_event);
            }
            CoreEvent::DevicePairCancelled(device_id) => {
                info!("[core] device pair cancelled.");
                let conn_event = ConnectionEvent::PairStateChanged((
                    device_id,
                    crate::device::PairState::NotPaired,
                ));
                self.broadcast_conn_event(conn_event);
            }
            CoreEvent::DevicePairStateChanged((device_id, pair_state)) => {
                let conn_event = ConnectionEvent::PairStateChanged((device_id, pair_state));
                self.broadcast_conn_event(conn_event);
            }
            CoreEvent::SendPacket { device, packet } => {
                info!("[core] sending packet");
                if let Some(sender) = guard.get(&device) {
                    let _ = sender.send(packet);
                }
            }
            CoreEvent::SendPaylod {
                device,
                packet,
                payload,
                payload_size,
            } => {
                info!("[core] sending packet w/ payload");

                // crate transfer adapter to get file transfer progress
                let transfer_adapter =
                    TransferAdapter::new(payload, payload_size, self.conn_tx.clone());

                if let Some(sender) = guard.get(&device) {
                    self.plugin_registry
                        .send_payload(packet, sender, transfer_adapter, payload_size, None)
                        .await;
                }
            }
            CoreEvent::Error(msg) => {
                tracing::error!("{}", msg);
            }
        };
    }

    async fn transport_events(&self, event: TransportEvent) {
        match event {
            TransportEvent::NewConnection {
                addr,
                id,
                name,
                device_type,
                protocol_version,
                certificate,
                write_tx,
                conn_id,
            } => {
                debug!("[core] new connection from: {}", addr);

                let mut device = Device::new(id.0.clone(), name, addr);
                device.device_type = device_type;
                device.protocol_version = protocol_version;
                device.certificate = certificate;
                if device.pair_state == crate::device::PairState::Paired
                    && let Err(e) = trust::update_info(
                        &id.0,
                        &device.name,
                        &device.device_type,
                        protocol_version,
                    )
                {
                    tracing::warn!("[core] cannot refresh trusted device {}: {e:#}", id);
                }

                self.device_manager
                    .add_or_update_device(id.clone(), device.clone())
                    .await;

                // Record this connection's ID before inserting the writer so that
                // any Disconnected event from a previous connection that arrives
                // concurrently will see a mismatched conn_id and be dropped.
                self.conn_id_map.lock().await.insert(id.clone(), conn_id);

                // Always replace — the phone reconnecting means the old connection
                // is intentionally superseded. Dropping the old write_tx here causes
                // the old writer task's recv() to return None, ending that task cleanly.
                self.writer_map.lock().await.insert(id.clone(), write_tx);

                self.pending_pair.lock().await.remove(&id);
                self.requested_sms_threads.lock().await.remove(&id);

                if device.pair_state == crate::device::PairState::Paired {
                    let guard = self.writer_map.lock().await;
                    if let Some(sender) = guard.get(&id) {
                        if self.plugin_registry.is_plugin_enabled(&id.0, "mpris").await {
                            let _ = sender.send(ProtocolPacket::from_body(
                                PacketType::MprisRequest,
                                &crate::plugins::mpris::MprisRequest {
                                    request_player_list: Some(true),
                                    ..Default::default()
                                },
                            ));
                        }
                        if self
                            .plugin_registry
                            .is_plugin_enabled(&id.0, "contacts")
                            .await
                        {
                            let _ = sender.send(ProtocolPacket::new(
                                PacketType::ContactsRequestAllUidsTimestamps,
                                serde_json::json!({}),
                            ));
                        }
                        // The phone sends new messages only after this request.
                        if self.plugin_registry.is_plugin_enabled(&id.0, "sms").await {
                            self.requested_sms_threads
                                .lock()
                                .await
                                .entry(id.clone())
                                .or_default();
                            let _ = sender.send(ProtocolPacket::new(
                                PacketType::SmsRequestConversations,
                                serde_json::json!({}),
                            ));
                        }
                        if self
                            .plugin_registry
                            .is_plugin_enabled(&id.0, "notification")
                            .await
                        {
                            let _ = sender.send(ProtocolPacket::new(
                                PacketType::NotificationRequest,
                                serde_json::json!({ "request": true }),
                            ));
                        }
                    }
                    drop(guard);
                    // Send our local command list so the Android app shows
                    // the Run Command option (requires canAddCommand: true).
                    plugins::run_command::send_command_list(&id, self.event_tx.clone()).await;

                    #[cfg(target_os = "linux")]
                    if self
                        .plugin_registry
                        .is_plugin_enabled(&id.0, "systemvolume")
                        .await
                    {
                        plugins::systemvolume::on_device_connect(id.clone(), self.event_tx.clone());
                    }
                }

                let conn_event = ConnectionEvent::Connected((id.clone(), device.clone()));
                self.broadcast_conn_event(conn_event);
            }
            TransportEvent::IncomingPacket { addr, id, raw } => {
                info!("[core] incoming packet.");
                match serde_json::from_str::<ProtocolPacket>(&raw) {
                    Ok(pkt) => {
                        if let PacketType::Pair = pkt.packet_type {
                            if let Ok(pair_body) = serde_json::from_value::<Pair>(pkt.body.clone())
                                && let Some(device) = self.device_manager.get_device(&id).await
                            {
                                if !pair_body.pair {
                                    // Phone sent pair:false — either it's unpairing from us, or
                                    // it's a fresh device announcing it doesn't know us yet.
                                    // Fresh discovery announcements leave NotPaired unchanged.
                                    self.pending_pair.lock().await.remove(&id);
                                    if device.pair_state == crate::device::PairState::Paired {
                                        info!(
                                            "[core] Phone unpairing from us — cleaning up {}",
                                            id
                                        );
                                        self.device_manager
                                            .update_pair_state(
                                                &id,
                                                crate::device::PairState::NotPaired,
                                            )
                                            .await;
                                        cleanup_device_data(&id.0).await;
                                        let conn_event = ConnectionEvent::PairStateChanged((
                                            id.clone(),
                                            crate::device::PairState::NotPaired,
                                        ));
                                        self.broadcast_conn_event(conn_event);
                                    } else if device.pair_state
                                        != crate::device::PairState::NotPaired
                                    {
                                        self.device_manager
                                            .update_pair_state(
                                                &id,
                                                crate::device::PairState::NotPaired,
                                            )
                                            .await;
                                    } else {
                                        info!(
                                            "[core] pair:false from {} — device not paired, ignoring",
                                            id
                                        );
                                    }
                                } else {
                                    let device_name = device.name.clone();
                                    let device_id_clone = id.clone();
                                    let is_new_request = self
                                        .pairing
                                        .handle_pair_request(device, pkt)
                                        .await
                                        .unwrap_or(false);
                                    if is_new_request {
                                        let ev = ConnectionEvent::PairingRequested((
                                            device_id_clone,
                                            device_name,
                                        ));
                                        self.broadcast_conn_event(ev);
                                    }
                                }
                            }
                        } else {
                            let _ = self.event_tx.send(CoreEvent::PacketReceived {
                                device: id.clone(),
                                packet: pkt.clone(),
                            });
                        }
                    }
                    Err(e) => {
                        let _ = self.event_tx.send(CoreEvent::Error(format!(
                            "Invalid packet from {}: {}",
                            addr, e
                        )));
                    }
                }
            }
            TransportEvent::Disconnected { id, conn_id } => {
                // Check whether this disconnect belongs to the connection that is
                // currently live for this device. If conn_id_map holds a *different*
                // (higher) ID, a newer connection has already taken over and this
                // event is stale — dropping it avoids wiping the live writer entry.
                let is_current = {
                    let guard = self.conn_id_map.lock().await;
                    guard
                        .get(&id)
                        .map(|&current| current == conn_id)
                        // No entry means we never registered this connection (e.g. a
                        // Disconnected that raced ahead of its NewConnection). Treat as
                        // current so cleanup still runs if the writer entry somehow exists.
                        .unwrap_or(true)
                };

                if !is_current {
                    info!(
                        "[core] stale Disconnected for {} (conn_id {} != current) — ignoring",
                        id, conn_id
                    );
                    return;
                }

                self.writer_map.lock().await.remove(&id);
                self.conn_id_map.lock().await.remove(&id);
                self.requested_sms_threads.lock().await.remove(&id);
                info!("[core] removed dead connection for {}", id);
                self.broadcast_conn_event(ConnectionEvent::Disconnected(id));
            }
        }
    }

    async fn announce(&self, to: std::net::SocketAddr) {
        if let Err(e) = self.udp_transport.send_identity(to).await {
            tracing::warn!("cannot send our identity to {to}: {e:#}");
        }
    }

    async fn kde_events(&self, event: AppEvent) {
        let mut guard = self.writer_map.lock().await;

        match event {
            AppEvent::Broadcasting => self.announce(crate::transport::BROADCAST_ADDR).await,
            AppEvent::Scan(on) => {
                self.udp_transport.set_discovering(on);
                if on {
                    self.announce(crate::transport::BROADCAST_ADDR).await;
                }
            }
            AppEvent::ConnectTo(addr) => {
                // The user chose this device, so its reply may be accepted.
                self.udp_transport.set_discovering(true);
                self.announce(addr).await;
            }
            AppEvent::Pair(device_id) => {
                info!("frontend sent pair event to device: {}", device_id);
                Self::send_pair_packet(&guard, &device_id, true);
                self.device_manager
                    .update_pair_state(&device_id, crate::device::PairState::Requesting)
                    .await;
            }
            AppEvent::Ping((device_id, msg)) => {
                info!("frontend sent ping event to device: {}", device_id);
                let pkt = ProtocolPacket::from_body(PacketType::Ping, &Ping { message: Some(msg) });
                if let Some(device) = self.device_manager.get_device(&device_id).await {
                    self.plugin_registry
                        .send(device.clone(), pkt, self.event_tx.clone())
                        .await;
                };
            }
            AppEvent::SendPacket(device_id, packet) => {
                info!("Sending packet to device: {}", device_id);
                if let Some(sender) = guard.get(&device_id) {
                    let _ = sender.send(packet);
                } else {
                    debug!(
                        "No sender for device {} — available: {:?}",
                        device_id,
                        guard.keys().collect::<Vec<_>>()
                    );
                }
            }
            AppEvent::SendPacketWithReply(device_id, packet, reply) => {
                info!("Sending acknowledged packet to device: {}", device_id);
                let result = if let Some(plugin_id) =
                    crate::plugin_interface::packet_plugin_id(&packet.packet_type)
                    && !self
                        .plugin_registry
                        .is_plugin_enabled(&device_id.0, plugin_id)
                        .await
                {
                    Err(format!("Plugin '{plugin_id}' is disabled for {device_id}"))
                } else if let Some(sender) = guard.get(&device_id) {
                    sender
                        .send(packet)
                        .map_err(|_| format!("Connection writer is closed for device {device_id}"))
                } else {
                    Err(format!("No active connection for device {device_id}"))
                };
                let _ = reply.send(result);
            }
            AppEvent::PushLocalCommands(device_id) => {
                plugins::run_command::send_command_list(&device_id, self.event_tx.clone()).await;
            }
            AppEvent::SendFiles((device_id, files_list)) => {
                info!("frontend trying to sent files to device: {}", device_id);

                // Clone the sender and drop the lock immediately — send_payload
                // spawns a background task that can take seconds, and holding
                // the writer_map lock that whole time would stall the event loop.
                let sender = guard.get(&device_id).cloned();
                drop(guard);

                let paired = self
                    .device_manager
                    .get_device(&device_id)
                    .await
                    .is_some_and(|device| device.pair_state == crate::device::PairState::Paired);
                if let Some(sender) = sender.filter(|_| paired) {
                    debug!("sender available.");
                    let pkts = match ShareRequest::share_files(files_list).await {
                        Ok(pkts) => pkts,
                        Err(error) => {
                            tracing::warn!("Could not prepare shared files: {error}");
                            return;
                        }
                    };
                    for (pkt_body, path) in pkts {
                        let ShareRequest::File(ref request) = pkt_body else {
                            continue;
                        };
                        let file = match DeviceFile::open(&path).await {
                            Ok(file) => file,
                            Err(error) => {
                                FileTransfer::new(
                                    &device_id.0,
                                    &request.filename,
                                    "upload",
                                    0,
                                    self.conn_tx.clone(),
                                )
                                .finish(&Err::<(), _>(error));
                                continue;
                            }
                        };
                        let mut progress = FileTransfer::new(
                            &device_id.0,
                            &request.filename,
                            "upload",
                            file.size,
                            self.conn_tx.clone(),
                        );
                        progress.set_path(std::path::Path::new(&path));
                        let packet = ProtocolPacket::from_body(PacketType::ShareRequest, &pkt_body);
                        self.plugin_registry
                            .send_payload(packet, &sender, file.buf, file.size, Some(progress))
                            .await;
                    }

                    debug!("file transfer tasks spawned.");
                } else {
                    for path in files_list {
                        let filename = std::path::Path::new(&path)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or(&path);
                        FileTransfer::new(
                            &device_id.0,
                            filename,
                            "upload",
                            0,
                            self.conn_tx.clone(),
                        )
                        .finish(&Err::<(), _>(anyhow::anyhow!(
                            "Device is offline or unpaired"
                        )));
                    }
                }
                // guard already dropped above — skip the implicit drop at end of match
            }
            AppEvent::MprisAction((device_id, player_name, action)) => {
                info!(
                    "frontend sent mpris action to device: {} player: {}",
                    device_id, player_name
                );
                let request = crate::plugins::mpris::MprisRequest {
                    player: Some(player_name),
                    action: Some(action),
                    ..Default::default()
                };
                let pkt = ProtocolPacket::from_body(PacketType::MprisRequest, &request);
                if let Some(device) = self.device_manager.get_device(&device_id).await {
                    self.plugin_registry
                        .send(device.clone(), pkt, self.event_tx.clone())
                        .await;
                };
            }
            AppEvent::SendMprisRequest((device_id, request)) => {
                info!("frontend sent mpris request to device: {}", device_id);
                let pkt = ProtocolPacket::from_body(PacketType::MprisRequest, &request);
                if let Some(device) = self.device_manager.get_device(&device_id).await {
                    self.plugin_registry
                        .send(device.clone(), pkt, self.event_tx.clone())
                        .await;
                };
            }
            AppEvent::Unpair(device_id) => {
                info!("frontend sent unpair event to device: {}", device_id);

                // Send pair:false to the phone so it knows we've unpaired.
                Self::send_pair_packet(&guard, &device_id, false);
                drop(guard);

                let _ = self.pairing.cancel_pairing(device_id.clone()).await;
                cleanup_device_data(&device_id.0).await;

                self.broadcast_conn_event(ConnectionEvent::PairStateChanged((
                    device_id,
                    crate::device::PairState::NotPaired,
                )));
            }
            AppEvent::AcceptPairing(device_id) => {
                info!("User accepted pairing from {}", device_id);
                // Send pair:true to the phone — it is waiting for our response.
                Self::send_pair_packet(&guard, &device_id, true);
                self.device_manager.set_paired(&device_id, true).await;
            }
            AppEvent::RejectPairing(device_id) => {
                info!("User rejected pairing from {}", device_id);
                // Send pair:false to the phone so it knows we declined.
                Self::send_pair_packet(&guard, &device_id, false);
                self.device_manager
                    .update_pair_state(&device_id, crate::device::PairState::NotPaired)
                    .await;
            }
            AppEvent::Disconnect(device_id) => {
                info!("frontend sent disconnect event to device: {}", device_id);
                if guard.remove(&device_id).is_some() {
                    self.conn_id_map.lock().await.remove(&device_id);
                    self.broadcast_conn_event(ConnectionEvent::Disconnected(device_id));
                    info!("Connection closed.");
                }
            }
            AppEvent::SetPluginEnabled {
                device_id,
                plugin_id,
                enabled,
            } => {
                info!(
                    "[plugin] {} plugin '{}' for device {}",
                    if enabled { "enabling" } else { "disabling" },
                    plugin_id,
                    device_id
                );
                let mut disabled: std::collections::HashSet<String> =
                    plugin_config::load_disabled_plugins(&device_id.0).await;
                if enabled {
                    disabled.remove(&plugin_id);
                } else {
                    disabled.insert(plugin_id.clone());
                }
                plugin_config::save_disabled_plugins(&device_id.0, &disabled).await;
                self.plugin_registry
                    .set_device_disabled(&device_id.0, disabled.clone())
                    .await;

                // Drop the connection so the phone reconnects. On reconnect the
                // transport sends a filtered identity at handshake time, which is the
                // correct mechanism for telling the phone which plugins are disabled.
                // The phone processes capabilities only during connection setup.
                if guard.remove(&device_id).is_some() {
                    self.conn_id_map.lock().await.remove(&device_id);
                    info!(
                        "[plugin] dropped connection to {} — phone will reconnect with updated capabilities",
                        device_id
                    );
                }
            }
        }
    }

    pub fn take_events(&self) -> Arc<mpsc::UnboundedSender<AppEvent>> {
        self.out_tx.clone()
    }

    /// Broadcasts a connection-state event to both the applet and the MPRIS
    /// D-Bus bridge — every state change needs to reach both listeners.
    fn broadcast_conn_event(&self, event: ConnectionEvent) {
        let _ = self.conn_tx.send(event.clone());
        let _ = self.mpris_conn_tx.send(event);
    }

    /// Sends a `kdeconnect.pair` packet with the given response if a writer
    /// exists for the device. Used for both pair requests and pair/unpair
    /// responses — only the boolean and surrounding log context differ.
    fn send_pair_packet(
        guard: &HashMap<DeviceId, mpsc::UnboundedSender<ProtocolPacket>>,
        device_id: &DeviceId,
        pair: bool,
    ) {
        if let Some(sender) = guard.get(device_id) {
            let pkt = ProtocolPacket::from_body(PacketType::Pair, &Pair::new(pair));
            let _ = sender.send(pkt);
            info!("[core] sent pair:{} to {}", pair, device_id);
        }
    }
}

/// A conversation-list reply has one recent message per thread. Fetch the latest
/// page once per thread per connection; further packets for that thread are updates.
fn sms_history_requests(
    batch: &crate::plugins::sms::SmsMessages,
    seen: &mut std::collections::HashSet<i64>,
) -> Vec<ProtocolPacket> {
    // ponytail: at most 50 threads and 50 messages each on connect; add paging on demand for older history.
    batch
        .messages
        .iter()
        .filter(|message| {
            seen.len() < 50 && message.thread_id >= 0 && seen.insert(message.thread_id)
        })
        .map(|message| {
            ProtocolPacket::new(
                PacketType::SmsRequestConversation,
                serde_json::json!({
                    "threadID": message.thread_id,
                    "rangeStartTimestamp": -1,
                    "numberToRequest": 50,
                }),
            )
        })
        .collect()
}

/// Forget a device on unpair. Like KDE Connect, only its `trusted_devices`
/// entry goes; per-device files in `~/.config/kdeconnect/<id>/` stay.
async fn cleanup_device_data(device_id: &str) {
    if let Err(e) = trust::remove(device_id) {
        tracing::warn!("[cleanup] cannot remove {device_id} from trusted_devices: {e:#}");
    }
}

#[cfg(test)]
mod sms_sync_tests {
    use super::*;

    #[test]
    fn history_requests_are_bounded_and_not_repeated() {
        let mut seen = std::collections::HashSet::new();
        let batch = crate::plugins::sms::SmsMessages {
            messages: (0..52)
                .map(|id| crate::plugins::sms::SmsMessage {
                    id,
                    addresses: vec![],
                    attachments: vec![],
                    body: String::new(),
                    date: 0,
                    message_type: 1,
                    read: 0,
                    thread_id: id,
                    sub_id: None,
                    event: None,
                })
                .collect(),
            version: None,
        };
        let first = sms_history_requests(&batch, &mut seen);
        assert_eq!(first.len(), 50);
        assert_eq!(
            first[0].body,
            serde_json::json!({
                "threadID": 0, "rangeStartTimestamp": -1, "numberToRequest": 50
            })
        );
        assert!(sms_history_requests(&batch, &mut seen).is_empty());
        seen.clear();
        assert_eq!(sms_history_requests(&batch, &mut seen).len(), 50);
    }
}
