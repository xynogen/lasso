//! Connects the Slint window to the KDE Connect engine.
//!
//! The engine runs on a tokio runtime in a background thread. Its events are
//! applied to `AppState` on the UI thread, which then refreshes the models.
//! UI callbacks become `AppEvent`s sent to the engine.

mod art;
mod bar;
mod callbacks;
mod clipboard;
#[cfg(target_os = "linux")]
mod desktop_mpris;
mod local_media;
mod messages;
mod models;
mod notifications;
mod pc_notifications;
#[cfg(target_os = "linux")]
mod system_volume;
#[cfg(target_os = "linux")]
mod web_chat;
#[cfg(any(target_os = "linux", windows))]
mod whatsapp;

pub use art::ArtSource;
pub use messages::conversations;
pub use models::refresh;

use callbacks::{bind_tray, bind_window};
use models::refresh_tray;

use std::{
    cell::RefCell,
    sync::{Arc, mpsc as std_mpsc},
    thread::JoinHandle,
    time::Duration,
};

use kdeconnect_core::{
    KdeConnectCore, ProtocolPacket,
    device::DeviceId,
    event::{AppEvent, ConnectionEvent},
    trust,
};
use slint::{ComponentHandle, Model};
use tokio::sync::{mpsc::UnboundedSender, oneshot};

use crate::{
    platform::Os,
    state::{self, AppState},
    ui::{MainWindow, Tray},
};

/// How the window talks to the engine.
pub type Engine = Arc<UnboundedSender<AppEvent>>;

pub struct Live {
    stop: Option<oneshot::Sender<()>>,
    done: std_mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if self.done.recv_timeout(Duration::from_secs(3))
            == Err(std_mpsc::RecvTimeoutError::Timeout)
        {
            tracing::warn!("timed out stopping KDE Connect");
        } else if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("KDE Connect thread panicked");
        }
    }
}

/// Start the engine and bind the window and tray to it. `os` is everything the operating system
/// does for the app (dialogs, players, notifications); pass `platform::native()` or a fake.
/// Returns once the engine is up, or the error that stopped it.
pub fn start(window: &MainWindow, tray: Option<&Tray>, os: Arc<dyn Os>) -> anyhow::Result<Live> {
    let (stop, stopping) = oneshot::channel();
    let (done_tx, done) = std_mpsc::channel();
    let (ready_tx, ready_rx) = std_mpsc::channel::<anyhow::Result<Engine>>();
    let ui_weak = window.as_weak();
    let tray_weak = tray.map(Tray::as_weak);
    let trust = trust::TrustStore::open()?;
    let state = AppState::with_trusted(trust.list());

    let clipboard = clipboard::ClipboardSync::default();
    let incoming_clipboard = clipboard.clone();
    let thread = std::thread::Builder::new()
        .name("kdeconnect".into())
        .spawn(move || {
            let _done = done_tx;
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.into()));
                    return;
                }
            };
            runtime.block_on(async move {
                let paths = kdeconnect_core::ReceivePaths {
                    downloads: dirs::download_dir().unwrap_or_else(std::env::temp_dir),
                    cache: crate::state::media_cache_dir(),
                    data: dirs::data_local_dir()
                        .unwrap_or_else(std::env::temp_dir)
                        .join("kdeconnect"),
                };
                let (mut core, mut events) = match KdeConnectCore::new(trust, paths).await {
                    Ok(started) => started,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let engine = core.take_events();
                clipboard.watch(engine.clone());
                let _ = engine.send(AppEvent::Broadcasting);
                let _ = ready_tx.send(Ok(engine.clone()));
                let incoming = clipboard::incoming(move |text| {
                    incoming_clipboard.write_from_phone(text);
                });
                let forward = async move {
                    #[cfg(target_os = "linux")]
                    let mut volume_workers = std::collections::HashMap::new();
                    #[cfg(target_os = "linux")]
                    let (media_events, covers, calls) = {
                        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                        desktop_mpris::expose_phone_mpris(rx, engine.clone());
                        let covers = desktop_mpris::ArtUrls::default();
                        let calls = desktop_mpris::monitor_mpris(engine.clone(), covers.clone());
                        (tx, covers, calls)
                    };
                    while let Some(event) = events.recv().await {
                        #[cfg(target_os = "linux")]
                        system_volume::handle_event(&mut volume_workers, &event, &engine);
                        #[cfg(target_os = "linux")]
                        {
                            desktop_mpris::handle_event(&event, &engine, &covers, &calls).await;
                            if matches!(
                                event,
                                ConnectionEvent::Mpris(_) | ConnectionEvent::Disconnected(_)
                            ) {
                                let _ = media_events.send(event.clone());
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        if let ConnectionEvent::MprisRequested(device, request) = &event
                            && request.request_player_list == Some(true)
                        {
                            use kdeconnect_core::{PacketType, plugins::mpris::Mpris};
                            let packet = ProtocolPacket::from_body(
                                PacketType::Mpris,
                                &Mpris::List {
                                    player_list: vec![],
                                    supports_album_art_payload: true,
                                },
                            );
                            let _ = engine.send(AppEvent::SendPacket(device.clone(), packet));
                        }
                        if let ConnectionEvent::ClipboardReceived(content) = event {
                            if !content.is_empty() && incoming.send(Some(content)).is_err() {
                                tracing::warn!("clipboard worker stopped");
                            }
                            continue;
                        }
                        if let ConnectionEvent::LocalCommandRequested(command) = event {
                            callbacks::run_local_command(command);
                            continue;
                        }
                        notifications::desktop_popup(&event, &engine);
                        let ui = ui_weak.clone();
                        let tray = tray_weak.clone();
                        // One UI update per event, on the UI thread. Posted closures run
                        // only once the event loop starts, after `start` installed STATE.
                        let posted = slint::invoke_from_event_loop(move || {
                            let ui = ui.upgrade();
                            if let ConnectionEvent::SmsConversationsRequested(_, Ok(deadline)) =
                                &event
                            {
                                let weak = ui.as_ref().map(ComponentHandle::as_weak);
                                slint::Timer::single_shot(
                                    deadline.saturating_duration_since(std::time::Instant::now()),
                                    move || {
                                        if let Some(ui) = weak.and_then(|weak| weak.upgrade()) {
                                            update(Some(&ui), |_| {
                                                (
                                                    state::Changed {
                                                        messages: true,
                                                        ..Default::default()
                                                    },
                                                    (),
                                                )
                                            });
                                        }
                                    },
                                );
                            }
                            update(ui.as_ref(), |state| (state.apply(event), ()));
                            if let Some(tray) = tray.as_ref().and_then(slint::Weak::upgrade) {
                                with_shared(|shared| refresh_tray(&tray, &shared.state));
                            }
                        });
                        if posted.is_err() {
                            break; // UI is gone.
                        }
                    }
                };
                tokio::select! {
                    biased;
                    () = core.run_event_loop(stopping) => {},
                    () = forward => {},
                }
            });
            // The transport listeners belong to this runtime, not the dispatch loop.
            // ponytail: MPRIS iterators can block past quit; use cancellable D-Bus subscriptions if the engine needs to restart in-process.
            runtime.shutdown_timeout(Duration::from_secs(1));
        })?;

    let engine = ready_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("engine thread stopped"))??;
    STATE.with(|s| *s.borrow_mut() = Some(Shared { state }));

    window.set_live(true);
    with_shared(|shared| {
        refresh(window, &shared.state, &state::Changed::all());
        if let Some(tray) = tray {
            refresh_tray(tray, &shared.state);
        }
    });
    pc_notifications::start(&*os, panel_notification_sink(window));
    install_media(window, tray, &engine, os.clone(), Arc::new(art::Itunes));
    bind_window(window, engine.clone(), os.clone());
    if let Some(tray) = tray {
        bind_tray(tray, window, engine.clone(), os);
    }
    Ok(Live {
        stop: Some(stop),
        done,
        thread: Some(thread),
    })
}

/// Put the media bar, the Home player card and the tray line on the phone first, then on this computer's
/// players. `art` finds covers that the player did not give. Tests pass fakes for both.
pub fn install_media(
    window: &MainWindow,
    tray: Option<&Tray>,
    engine: &Engine,
    os: Arc<dyn Os>,
    art: Arc<dyn ArtSource>,
) {
    // One cover lookup shared by both sources: it redraws the bar on an answer.
    let weak = window.as_weak();
    let covers = Arc::new(art::Covers::new(
        art,
        Arc::new(move || {
            let _ = weak.upgrade_in_event_loop(|ui| bar::redraw(&ui));
        }),
    ));
    let bar = bar::MediaBar::new(vec![
        // The phone comes first: when it has a track, the bar shows it.
        Box::new(bar::PhoneSource::new(
            window,
            engine.clone(),
            covers.clone(),
        )),
        Box::new(local_media::ComputerSource::new(
            window,
            covers,
            os,
            engine.clone(),
        )),
    ]);
    bar::install(
        window,
        match tray {
            Some(tray) => bar.with_tray(tray),
            None => bar,
        },
    );
}

struct Shared {
    state: AppState,
}

thread_local! {
    /// App state, owned by the UI thread.
    static STATE: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

/// A producer delivers one notice; false means the consumer has stopped.
type NotificationSink =
    Arc<dyn Fn(kdeconnect_core::plugins::notification::Notification) -> bool + Send + Sync>;

/// Configure the native host before Slint creates a window. `true` means this was a worker run.
pub fn prepare_whatsapp() -> anyhow::Result<bool> {
    #[cfg(target_os = "linux")]
    return whatsapp::prepare();
    #[cfg(not(target_os = "linux"))]
    Ok(false)
}

pub fn bind_whatsapp(ui: &MainWindow) -> Vec<slint::Timer> {
    #[cfg(any(target_os = "linux", windows))]
    return whatsapp::bind(ui);
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = ui;
        Vec::new()
    }
}

#[cfg(any(target_os = "linux", windows))]
fn show_local_transfer(
    ui: &MainWindow,
    transfer: kdeconnect_core::filetransfer::TransferInfo,
    active: Option<String>,
) {
    use kdeconnect_core::filetransfer::TransferState;
    let status = match &transfer.state {
        TransferState::Completed => format!("Saved to Downloads: {}", transfer.filename),
        TransferState::Failed(error) => format!("Download failed: {error}"),
        _ => return,
    };
    ui.set_web_download_ready(active.is_none());
    ui.set_web_download_status(active.unwrap_or(status).into());
    update(Some(ui), |state| {
        (
            state.apply(ConnectionEvent::FileTransferProgress(transfer)),
            (),
        )
    });
}

fn panel_notification_sink(ui: &MainWindow) -> NotificationSink {
    let weak = ui.as_weak();
    Arc::new(move |notice| {
        weak.upgrade_in_event_loop(move |ui| {
            update(Some(&ui), |state| (state.add_pc_notification(notice), ()));
        })
        .is_ok()
    })
}

fn with_shared<T>(f: impl FnOnce(&mut Shared) -> T) -> Option<T> {
    STATE.with(|s| s.borrow_mut().as_mut().map(f))
}

fn update<T>(
    ui: Option<&MainWindow>,
    change: impl FnOnce(&mut AppState) -> (state::Changed, T),
) -> Option<T> {
    with_shared(|shared| {
        let (changed, result) = change(&mut shared.state);
        if let Some(ui) = ui {
            refresh(ui, &shared.state, &changed);
        }
        result
    })
}

/// Index into the window's device list -> device ID.
fn selected_id(ui: &MainWindow) -> Option<DeviceId> {
    let devices = ui.get_devices();
    let row = usize::try_from(ui.get_selected_device()).ok()?;
    let id = devices.row_data(row)?.id;
    (!id.is_empty()).then(|| DeviceId(id.to_string()))
}

fn send(engine: &Engine, event: AppEvent) {
    if engine.send(event).is_err() {
        tracing::error!("KDE Connect engine stopped");
    }
}

fn packet(device: DeviceId, packet: ProtocolPacket) -> AppEvent {
    AppEvent::SendPacket(device, packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kdeconnect_core::plugins::notification::Notification;
    use slint::platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };
    use std::rc::Rc;

    #[test]
    fn dismissing_a_notice_refreshes_the_window_and_whatsapp_badge() {
        struct Headless;
        impl Platform for Headless {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        slint::platform::set_platform(Box::new(Headless)).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.set_live(true);
        STATE.with(|slot| {
            *slot.borrow_mut() = Some(Shared {
                state: AppState::default(),
            })
        });
        let (engine, _commands) = tokio::sync::mpsc::unbounded_channel();
        notifications::bind_notifications(&ui, &Arc::new(engine));
        update(Some(&ui), |state| {
            let changed = state.add_pc_notification(Notification {
                id: Some("notice".into()),
                app_name: Some("WhatsApp".into()),
                title: Some("New message".into()),
                is_clearable: Some(true),
                ..Notification::default()
            });
            (changed, ())
        });
        assert_eq!(ui.get_whatsapp_badge(), 1);
        ui.invoke_dismiss_notice("notice".into());
        assert_eq!(ui.get_whatsapp_badge(), 0);
    }
}
