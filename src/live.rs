//! Connects the Slint window to the KDE Connect engine.
//!
//! The engine runs on a tokio runtime in a background thread. Its events are
//! applied to `AppState` on the UI thread, which then refreshes the models.
//! UI callbacks become `AppEvent`s sent to the engine.

mod art;
mod bar;
mod callbacks;
mod local_media;
mod messages;
mod models;
mod notifications;
mod pc_notifications;

pub use art::ArtSource;
pub use messages::conversations;
pub use models::refresh;

use callbacks::{bind_tray, bind_window};
use models::refresh_tray;

use std::{
    cell::RefCell,
    sync::{Arc, mpsc as std_mpsc},
};

use kdeconnect_core::{
    KdeConnectCore, ProtocolPacket,
    device::DeviceId,
    event::{AppEvent, ConnectionEvent},
    trust,
};
use slint::{ComponentHandle, Model};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    platform::Os,
    state::{self, AppState},
    ui::{MainWindow, Tray},
};

/// How the window talks to the engine.
pub type Engine = Arc<UnboundedSender<AppEvent>>;

/// Releases what the engine leaves on the system (sshfs mounts) before exit.
pub struct Shutdown(Engine);

impl Shutdown {
    /// Ask the engine to unmount, and wait for it. The engine bounds the unmount
    /// itself; this wait adds a margin so a stuck engine cannot hold up exit.
    pub fn run(self) {
        let (done, finished) = tokio::sync::oneshot::channel();
        if self.0.send(AppEvent::Shutdown(done)).is_err() {
            return;
        }
        // ponytail: 20 s, just over sftp's 15 s unmount budget; raise both together.
        let wait = std::time::Duration::from_secs(20);
        let (tx, rx) = std_mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(finished.blocking_recv());
        });
        if rx.recv_timeout(wait).is_err() {
            tracing::warn!("engine did not finish shutdown in time; exiting anyway");
        }
    }
}

/// Start the engine and bind the window and tray to it. `os` is everything the operating system
/// does for the app (dialogs, players, notifications); pass `platform::native()` or a fake.
/// Returns once the engine is up, or the error that stopped it. Call the returned
/// [`Shutdown`] after the UI loop ends.
pub fn start(
    window: &MainWindow,
    tray: Option<&Tray>,
    os: Arc<dyn Os>,
) -> anyhow::Result<Shutdown> {
    let (ready_tx, ready_rx) = std_mpsc::channel::<anyhow::Result<Engine>>();
    let ui_weak = window.as_weak();
    let tray_weak = tray.map(Tray::as_weak);
    let trust = trust::TrustStore::open()?;
    let state = AppState::with_trusted(trust.list());

    std::thread::Builder::new()
        .name("kdeconnect".into())
        .spawn(move || {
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
                let (mut core, mut events) = match KdeConnectCore::new(trust).await {
                    Ok(started) => started,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let engine = core.take_events();
                let _ = engine.send(AppEvent::Broadcasting);
                let _ = ready_tx.send(Ok(engine));
                tokio::spawn(async move { core.run_event_loop().await });
                while let Some(event) = events.recv().await {
                    if let ConnectionEvent::ClipboardReceived(content) = event {
                        match tokio::task::spawn_blocking(move || {
                            if content.is_empty() {
                                return Ok(());
                            }
                            arboard::Clipboard::new().and_then(|mut c| c.set_text(content))
                        })
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => tracing::warn!("cannot write phone clipboard: {e}"),
                            Err(e) => tracing::warn!("clipboard worker failed: {e}"),
                        }
                        continue;
                    }
                    let ui = ui_weak.clone();
                    let tray = tray_weak.clone();
                    // One UI update per event, on the UI thread. Posted closures run
                    // only once the event loop starts, after `start` installed STATE.
                    let posted = slint::invoke_from_event_loop(move || {
                        with_shared(|shared| {
                            let changed = shared.state.apply(event);
                            if let Some(ui) = ui.upgrade() {
                                refresh(&ui, &shared.state, &changed);
                            }
                            if let Some(tray) = tray.as_ref().and_then(slint::Weak::upgrade) {
                                refresh_tray(&tray, &shared.state);
                            }
                        });
                    });
                    if posted.is_err() {
                        break; // UI is gone.
                    }
                }
            });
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
    pc_notifications::start(window, &*os);
    install_media(window, tray, &engine, os.clone(), Arc::new(art::Itunes));
    bind_window(window, engine.clone(), os.clone());
    if let Some(tray) = tray {
        bind_tray(tray, window, engine.clone(), os);
    }
    Ok(Shutdown(engine))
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

/// Add a notification from this computer's apps to the panel. Called on the UI thread.
fn show_pc_notification(
    ui: &MainWindow,
    notification: kdeconnect_core::plugins::notification::Notification,
) {
    with_shared(|shared| {
        let changed = shared.state.add_pc_notification(notification);
        refresh(ui, &shared.state, &changed);
    });
}

fn with_shared(f: impl FnOnce(&mut Shared)) {
    STATE.with(|s| {
        if let Some(shared) = s.borrow_mut().as_mut() {
            f(shared);
        }
    });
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
