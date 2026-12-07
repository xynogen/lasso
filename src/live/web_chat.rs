//! GTK/WebKit runs in a child process and embeds its X11 window in Slint's panel.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, ensure};
use kdeconnect_core::plugins::notification::Notification;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use slint::{
    CloseRequestResponse, ComponentHandle, Timer, TimerMode, winit_030::WinitWindowAccessor,
};
use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use x11rb::{
    connection::Connection, protocol::xproto::ConnectionExt, rust_connection::RustConnection,
};

use crate::{state::now_ms, ui::MainWindow};

mod downloads;
mod worker;

pub use worker::run_web_chat_worker;

#[derive(Clone, Copy)]
pub(super) struct Site {
    pub app_name: &'static str,
    pub page_name: &'static str,
    /// HTTPS origin with a trailing slash and no path, query, or fragment.
    pub url: &'static str,
    pub profile: &'static str,
    pub worker_arg: &'static str,
    pub notice_prefix: &'static str,
    pub notification_script: &'static str,
    pub attachments: bool,
}

pub(super) struct Chat {
    pub site: Site,
    pub enable: fn(&MainWindow, bool),
    pub panel: fn(&MainWindow) -> Panel,
    pub set_error: fn(&MainWindow, slint::SharedString),
}

// Only compiled-in services may select a URL, profile, or initialization script.
const CHATS: &[Chat] = &[super::whatsapp::CHAT];

const MAX_FRAME: u64 = 64 * 1024;
/// Delay preloading until the main window has settled.
const PRELOAD_DELAY: Duration = Duration::from_secs(1);

/// Where the panel is inside the Slint window, sent to the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Panel {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    visible: bool,
    dark: bool,
    toast: [u16; 4],
    /// Bumped by the Refresh button; the worker reloads the page when it changes.
    reloads: u32,
}

impl Panel {
    pub(super) fn new(
        ui: &MainWindow,
        [x, y, width, height]: [f32; 4],
        visible: bool,
        dark: bool,
        toast: [f32; 4],
    ) -> Self {
        let scale = ui.window().scale_factor();
        Self {
            x: (x * scale).round() as i16,
            y: (y * scale).round() as i16,
            width: (width * scale).round().max(1.0) as u16,
            height: (height * scale).round().max(1.0) as u16,
            visible: ui.window().is_visible() && visible && width > 0.0 && height > 0.0,
            dark,
            toast: toast.map(|value| (value * scale).round() as u16),
            reloads: ui.get_whatsapp_reloads().max(0) as u32,
        }
    }
}

/// What Lasso tells the worker.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ToWorker {
    Layout(Panel),
    /// Files dropped on the tab, for the page's own file input.
    Attach(Vec<PathBuf>),
}

/// What the worker tells Lasso.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum WorkerEvent {
    /// The worker's top-level X11 window; Lasso places it in its own window.
    Window(u32),
    LoadFailed,
    AttachmentStarted {
        id: u64,
        filename: String,
    },
    Attachment {
        id: u64,
        filename: String,
        bytes: u64,
        result: Result<std::path::PathBuf, String>,
    },
    Notice {
        id: u64,
        title: String,
        text: String,
    },
}

fn read_frame<T: DeserializeOwned>(input: &mut impl BufRead) -> io::Result<Option<T>> {
    let mut frame = Vec::new();
    if io::Read::take(input, MAX_FRAME).read_until(b'\n', &mut frame)? == 0 {
        return Ok(None);
    }
    if frame.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete or oversized web chat frame",
        ));
    }
    serde_json::from_slice(&frame)
        .map(Some)
        .map_err(io::Error::other)
}

fn write_frame(output: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut frame = serde_json::to_vec(value)?;
    if frame.len() >= MAX_FRAME as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized web chat frame",
        ));
    }
    frame.push(b'\n');
    output.write_all(&frame)?;
    output.flush()
}

impl Site {
    fn validate_origin(self) -> anyhow::Result<()> {
        let origin: wry::http::Uri = self.url.parse().context("invalid web chat origin")?;
        let authority = origin.authority().context("missing web chat host")?;
        ensure!(
            !authority.as_str().contains('@') && self.url == format!("https://{authority}/"),
            "web chat URL must be an HTTPS origin with a trailing slash"
        );
        Ok(())
    }

    fn allows(self, url: &str) -> bool {
        super::whatsapp::in_origin(self.url, url)
    }

    /// A blob the page made itself, when this site keeps attachments in the tab.
    fn own_blob(self, url: &str) -> bool {
        self.attachments && super::whatsapp::own_blob(self.url, url)
    }

    fn external_link(self, url: &str) -> bool {
        super::whatsapp::external_link(self.url, url)
    }
}

/// Lasso's own X11 connection, used to move the worker's window between parents.
struct X11 {
    conn: RustConnection,
    root: u32,
}

impl X11 {
    fn connect() -> anyhow::Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("could not connect to X11")?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .context("missing X11 screen")?
            .root;
        Ok(Self { conn, root })
    }

    /// Checked requests round-trip, so a later pipe message cannot overtake them.
    /// At the root the window waits far off-screen and stays mapped, so the page keeps running.
    fn reparent(&self, window: u32, parent: u32) -> anyhow::Result<()> {
        let at = if parent == self.root { -10_000 } else { 0 };
        self.conn.reparent_window(window, parent, at, at)?.check()?;
        Ok(())
    }
}

struct Browser {
    child: Child,
    layout: Option<SyncSender<ToWorker>>,
    sent: Option<Panel>,
    /// The worker's X11 window, 0 until it reports it.
    window: Arc<AtomicU32>,
    load_failed: Arc<AtomicBool>,
    /// Lasso's X11 window holding the worker; `None` while parked at the root.
    parent: Option<u32>,
}

impl Browser {
    /// Move the worker out of Slint's window before Slint destroys it (close to tray).
    fn park(&mut self, x11: &X11) -> anyhow::Result<()> {
        let window = self.window.load(Ordering::Acquire);
        if window != 0 && self.parent.take().is_some() {
            x11.reparent(window, x11.root)?;
        }
        self.sent = None;
        Ok(())
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // EOF lets WebKit finish writing its session; do not wait forever for a hung worker.
        self.layout.take();
        for _ in 0..10 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

thread_local! {
    /// The WhatsApp worker, for files dropped on its tab. UI thread only.
    static DROP_TARGET: RefCell<Option<Rc<RefCell<Option<Browser>>>>> = const { RefCell::new(None) };
}

/// Send files dropped on the WhatsApp tab to the page on screen.
pub(super) fn send_files(files: Vec<PathBuf>) -> anyhow::Result<()> {
    DROP_TARGET.with(|target| {
        let target = target.borrow();
        let mut browser = target
            .as_ref()
            .context("WhatsApp is not running")?
            .borrow_mut();
        let browser = browser
            .as_mut()
            .filter(|browser| browser.parent.is_some())
            .context("WhatsApp is not open")?;
        browser
            .layout
            .as_ref()
            .context("web chat worker stopped")?
            .try_send(ToWorker::Attach(files))
            .map_err(|_| anyhow::anyhow!("WhatsApp is busy; drop the files again"))
    })
}

pub(super) fn bind_web_chats(ui: &MainWindow, publish: super::NotificationSink) -> Vec<Timer> {
    let chats = CHATS;
    for chat in chats {
        (chat.enable)(ui, true);
    }
    let x11 = match X11::connect() {
        Ok(x11) => Rc::new(x11),
        Err(error) => {
            tracing::warn!(%error, "embedded web chat is unavailable");
            for chat in chats {
                (chat.set_error)(ui, "Could not run the embedded browser.".into());
            }
            return Vec::new();
        }
    };
    ui.set_whatsapp_disconnect_available(true);
    let mut browsers = Vec::new();
    let timers = chats
        .iter()
        .map(|chat| {
            let browser = Rc::new(RefCell::new(None::<Browser>));
            browsers.push(browser.clone());
            bind_chat(ui, chat, browser, x11.clone(), publish.clone())
        })
        .collect();
    // CHATS holds only WhatsApp.
    DROP_TARGET.with(|target| *target.borrow_mut() = browsers.first().cloned());
    let close_ui = ui.as_weak();
    ui.window().on_close_requested(move || {
        // Park every child before Slint destroys its X11 window; notices still reach Home.
        for browser in &browsers {
            let mut browser = browser.borrow_mut();
            if let Some(running) = browser.as_mut()
                && let Err(error) = running.park(&x11)
            {
                tracing::warn!(%error, "could not keep web chat running");
                stop(browser.take());
            }
        }
        close_ui
            .upgrade()
            .map_or(CloseRequestResponse::HideWindow, |ui| {
                crate::settings::close_window(&ui)
            })
    });
    timers
}

fn bind_chat(
    ui: &MainWindow,
    chat: &'static Chat,
    browser: Rc<RefCell<Option<Browser>>>,
    x11: Rc<X11>,
    publish: super::NotificationSink,
) -> Timer {
    let weak = ui.as_weak();
    let timer = Timer::default();
    let started = Instant::now();
    let preloaded = Rc::new(Cell::new(false));
    let closing = Rc::new(RefCell::new(None::<std::thread::JoinHandle<()>>));
    let close_browser = browser.clone();
    let close_preload = preloaded.clone();
    let close_task = closing.clone();
    ui.on_close_whatsapp(move || {
        close_preload.set(true);
        if let Some(browser) = close_browser.borrow_mut().take() {
            *close_task.borrow_mut() = Some(std::thread::spawn(move || drop(browser)));
        }
    });
    let reset_task = closing.clone();
    let reset_browser = browser.clone();
    let reset_ui = ui.as_weak();
    ui.on_disconnect_whatsapp(move || {
        let Some(ui) = reset_ui.upgrade() else { return };
        if ui.get_whatsapp_disconnecting() { return; }
        ui.set_whatsapp_disconnecting(true);
        let browser = reset_browser.borrow_mut().take();
        let closing = reset_task.borrow_mut().take();
        let reset_ui = reset_ui.clone();
        std::thread::spawn(move || {
            drop(browser);
            if let Some(closing) = closing {
                let _ = closing.join();
            }
            let result = profile_path(chat.site).and_then(|path| clear_profile(&path));
            let _ = reset_ui.upgrade_in_event_loop(move |ui| {
                ui.set_whatsapp_disconnecting(false);
                ui.set_web_download_status("".into());
                ui.set_web_download_ready(false);
                match result {
                    Ok(()) => ui.set_whatsapp_error("".into()),
                    Err(error) => {
                        tracing::warn!(%error, "could not clear web chat profile");
                        ui.set_whatsapp_error("Could not clear the local session. Close any other Lasso window and try Disconnect again.".into());
                    }
                }
            });
        });
    });
    timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.get_whatsapp_disconnecting() {
            return;
        }
        // The old worker must release its profile lock before a new one can start.
        if closing
            .borrow()
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        if let Some(task) = closing.borrow_mut().take() {
            let _ = task.join();
        }
        let mut panel = (chat.panel)(&ui);
        if browser
            .borrow()
            .as_ref()
            .is_some_and(|b| b.load_failed.load(Ordering::Acquire))
        {
            stop(browser.borrow_mut().take());
            (chat.set_error)(
                &ui,
                format!(
                    "Could not load {}. Check your internet connection and try again.",
                    chat.site.page_name
                )
                .into(),
            );
            return;
        }
        let result = (|| -> anyhow::Result<()> {
            let mut browser = browser.borrow_mut();
            // Start once on its own after launch, so web chat is loaded before the first click.
            let preload =
                !preloaded.get() && started.elapsed() >= PRELOAD_DELAY && ui.get_whatsapp_setting();
            if browser.is_none() && (panel.visible || preload) {
                preloaded.set(true);
                *browser = Some(spawn(&ui, chat.site, publish.clone())?);
            }
            let Some(browser) = browser.as_mut() else {
                return Ok(());
            };
            ensure!(
                browser.child.try_wait()?.is_none(),
                "web chat worker exited"
            );
            if panel.visible {
                // A reopened window is a new X11 window; show the worker only once it is inside.
                let parent = parent_window(&ui)?;
                let window = browser.window.load(Ordering::Acquire);
                if window != 0 && browser.parent != Some(parent) {
                    x11.reparent(window, parent)?;
                    browser.parent = Some(parent);
                    browser.sent = None;
                }
                panel.visible = browser.parent == Some(parent);
            }
            if browser.sent != Some(panel) {
                match browser
                    .layout
                    .as_ref()
                    .context("web chat worker stopped")?
                    .try_send(ToWorker::Layout(panel))
                {
                    Ok(()) => browser.sent = Some(panel),
                    Err(TrySendError::Full(_)) => (), // retry only the latest layout
                    Err(TrySendError::Disconnected(_)) => {
                        anyhow::bail!("web chat worker disconnected")
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            stop(browser.borrow_mut().take());
            tracing::warn!(%error, chat = chat.site.page_name, "web chat unavailable");
            (chat.set_error)(&ui, "Could not run the embedded browser.".into());
        }
    });
    timer
}

fn stop(browser: Option<Browser>) {
    if let Some(browser) = browser {
        // Wait for process cleanup off the Slint thread.
        let _ = std::thread::spawn(move || drop(browser));
    }
}

fn parent_window(ui: &MainWindow) -> anyhow::Result<u32> {
    let window = ui
        .window()
        .with_winit_window(|window| match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(handle) => Some(handle.window),
            _ => None,
        })
        .flatten()
        .context("embedded web chat needs X11 or XWayland")?;
    Ok(u32::try_from(window)?)
}

fn spawn(ui: &MainWindow, site: Site, publish: super::NotificationSink) -> anyhow::Result<Browser> {
    let (layout, commands) = sync_channel(4);
    let mut child = Command::new(std::env::current_exe()?)
        .arg(site.worker_arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .context("missing web chat worker stdin")?;
    let output = child
        .stdout
        .take()
        .context("missing web chat worker stdout")?;
    // WebKit's notification ids restart with each worker.
    let session = child.id();
    let browser = Browser {
        child,
        layout: Some(layout),
        sent: None,
        window: Arc::default(),
        load_failed: Arc::default(),
        parent: None,
    };
    std::thread::Builder::new()
        .name("web-chat-layout".into())
        .spawn(move || {
            for panel in commands {
                if write_frame(&mut input, &panel).is_err() {
                    break;
                }
            }
        })?;
    let reported = browser.window.clone();
    let load_failed = browser.load_failed.clone();
    let ui = ui.as_weak();
    std::thread::Builder::new()
        .name("web-chat-events".into())
        .spawn(move || {
            let mut output = BufReader::new(output);
            let mut downloads = HashMap::new();
            loop {
                match read_frame(&mut output) {
                    Ok(Some(WorkerEvent::Window(id))) => reported.store(id, Ordering::Release),
                    Ok(Some(WorkerEvent::LoadFailed)) => load_failed.store(true, Ordering::Release),
                    Ok(Some(WorkerEvent::Notice { id, title, text })) => {
                        if !publish(Notification {
                            id: Some(format!("{}{session}-{id}", site.notice_prefix)),
                            app_name: Some(site.app_name.into()),
                            title: Some(title),
                            text: Some(text),
                            time: Some(now_ms().to_string()),
                            is_clearable: Some(true),
                            ..Default::default()
                        }) {
                            break;
                        }
                    }
                    Ok(Some(WorkerEvent::AttachmentStarted { id, filename })) => {
                        downloads.insert(id, filename);
                        let status = active_download_status(&downloads).unwrap_or_default();
                        if ui
                            .upgrade_in_event_loop(move |ui| {
                                ui.set_web_download_status(status.into());
                                ui.set_web_download_ready(false);
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(Some(WorkerEvent::Attachment {
                        id,
                        filename,
                        bytes,
                        result,
                    })) => {
                        use crate::state::{TransferEntry, TransferSource};
                        use kdeconnect_core::filetransfer::TransferState;
                        let (state, path) = match result {
                            Ok(path) => (TransferState::Completed, Some(path)),
                            Err(error) => (TransferState::Failed(error), None),
                        };
                        downloads.remove(&id);
                        let active = active_download_status(&downloads);
                        let info = TransferEntry {
                            transfer_id: format!("{}attachment-{session}-{id}", site.notice_prefix),
                            source: TransferSource::LocalDownload,
                            filename,
                            bytes_transferred: bytes,
                            total_bytes: bytes,
                            path,
                            state,
                        };
                        if ui
                            .upgrade_in_event_loop(move |ui| {
                                super::show_local_transfer(&ui, info, active)
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(%error, "stopped reading web chat worker events");
                        break;
                    }
                }
            }
            if !downloads.is_empty() {
                let _ = ui.upgrade_in_event_loop(|ui| {
                    ui.set_web_download_status("Downloads interrupted".into());
                    ui.set_web_download_ready(false);
                });
            }
        })?;
    Ok(browser)
}

fn active_download_status(downloads: &HashMap<u64, String>) -> Option<String> {
    match downloads.len() {
        0 => None,
        1 => downloads
            .values()
            .next()
            .map(|name| format!("Downloading {name}…")),
        count => Some(format!("Downloading {count} files…")),
    }
}

fn profile_path(site: Site) -> anyhow::Result<PathBuf> {
    Ok(dirs::data_local_dir()
        .context("no local application data directory")?
        .join("lasso")
        .join(site.profile))
}

// The lock lives beside the profile so clearing the profile never removes a held lock.
fn lock_profile(profile: &Path) -> anyhow::Result<File> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(profile.parent().context("missing profile parent")?)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(profile.with_extension("lock"))?;
    lock.try_lock()
        .context("Web chat profile is already in use")?;
    Ok(lock)
}

fn clear_profile(profile: &Path) -> anyhow::Result<()> {
    let _lock = lock_profile(profile)?;
    match std::fs::remove_dir_all(profile) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("could not remove the web chat profile"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_web_chat_removes_only_the_unlocked_profile() -> anyhow::Result<()> {
        let data = tempfile::tempdir()?;
        let profile = data.path().join("whatsapp");
        let storage = profile.join("LocalStorage");
        std::fs::create_dir_all(&storage)?;
        std::fs::write(profile.join("cookies"), "test cookie")?;
        std::fs::write(storage.join("session"), "test session")?;
        let sibling = data.path().join("keep");
        std::fs::write(&sibling, "untouched")?;
        let lock = lock_profile(&profile)?;
        assert!(clear_profile(&profile).is_err());
        assert!(profile.join("cookies").exists());
        drop(lock);
        clear_profile(&profile)?;
        clear_profile(&profile)?;
        assert!(!profile.exists());
        assert_eq!(std::fs::read_to_string(sibling)?, "untouched");
        Ok(())
    }

    #[test]
    fn overlapping_downloads_keep_the_active_status() {
        let mut downloads = HashMap::from([(1, "photo.jpg".into()), (2, "photo.jpg".into())]);
        assert_eq!(
            active_download_status(&downloads).as_deref(),
            Some("Downloading 2 files…")
        );
        downloads.remove(&3); // A failed download may never have started.
        assert_eq!(
            active_download_status(&downloads).as_deref(),
            Some("Downloading 2 files…")
        );
        downloads.remove(&2);
        assert_eq!(
            active_download_status(&downloads).as_deref(),
            Some("Downloading photo.jpg…")
        );
        downloads.remove(&1);
        assert_eq!(active_download_status(&downloads), None);
    }

    #[test]
    #[ignore = "requires Xvfb and xdotool; run by scripts/check.sh"]
    fn native_child_passes_toast_clicks_to_slint() -> anyhow::Result<()> {
        use slint::winit_030::winit::{
            event_loop::EventLoop, platform::x11::EventLoopBuilderExtX11,
        };
        use x11rb::protocol::xproto::{CreateWindowAux, EventMask, WindowClass};

        ensure!(
            std::env::var_os("LASSO_TEST_XVFB").is_some(),
            "run under scripts/check.sh"
        );
        let mut builder = EventLoop::with_user_event();
        builder.with_any_thread(true).with_x11();
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .renderer_name("software".into())
            .with_winit_event_loop_builder(builder)
            .select()?;
        let ui = MainWindow::new()?;
        ui.set_whatsapp_enabled(true);
        ui.set_device_transfers(slint::ModelRc::new(slint::VecModel::from(vec![
            crate::ui::Transfer::default(),
        ])));
        ui.invoke_open_whatsapp();
        ui.set_web_download_ready(true);
        ui.set_web_download_status("Saved to Downloads: photo.jpg".into());
        ui.show()?;
        let pump = || -> anyhow::Result<()> {
            Timer::single_shot(Duration::from_millis(50), || {
                slint::quit_event_loop().unwrap()
            });
            slint::run_event_loop_until_quit()?;
            Ok(())
        };
        pump()?;

        let panel = (super::super::whatsapp::CHAT.panel)(&ui);
        let parent = parent_window(&ui)?;
        let (x11, screen) = x11rb::connect(None)?;
        let root = x11.setup().roots[screen].root;
        let child = x11.generate_id()?;
        x11.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            child,
            parent,
            panel.x,
            panel.y,
            panel.width,
            panel.height,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::BUTTON_PRESS),
        )?
        .check()?;
        x11.map_window(child)?.check()?;
        worker::set_toast_cutout(&x11, child, panel.width, panel.height, panel.toast)?;
        let [x, y, w, h] = panel.toast;
        assert!(w > 140 && h > 0);
        let click = |x: u16, y: u16| -> anyhow::Result<()> {
            let point = x11
                .translate_coordinates(child, root, i16::try_from(x)?, i16::try_from(y)?)?
                .reply()?;
            let output = Command::new("xdotool")
                .args([
                    "mousemove",
                    &point.dst_x.to_string(),
                    &point.dst_y.to_string(),
                    "click",
                    "1",
                ])
                .output()?;
            ensure!(
                output.status.success(),
                "xdotool: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        };
        click(x + w / 2, y + h + 10)?;
        assert!(
            matches!(x11.poll_for_event()?, Some(x11rb::protocol::Event::ButtonPress(event)) if event.event == child)
        );
        click(x + w - 26, y + h / 2)?;
        pump()?;
        assert!(ui.get_web_download_status().is_empty());

        worker::set_toast_cutout(&x11, child, panel.width, panel.height, [0; 4])?;
        click(x + w / 2, y + h / 2)?;
        assert!(
            matches!(x11.poll_for_event()?, Some(x11rb::protocol::Event::ButtonPress(event)) if event.event == child)
        );

        ui.set_web_download_status("Saved to Downloads: photo.jpg".into());
        worker::set_toast_cutout(&x11, child, panel.width, panel.height, panel.toast)?;
        click(x + w - 100, y + h / 2)?;
        pump()?;
        assert_eq!(ui.get_selected_section(), 2);
        assert!(ui.get_web_download_status().is_empty());
        Ok(())
    }

    #[test]
    fn only_the_configured_chat_origin_can_navigate_inside_lasso() {
        let site = super::super::whatsapp::SITE;
        site.validate_origin().unwrap();
        for url in [
            "https://chat.example",
            "https://chat.example/app/",
            "https://chat.example/?x=/",
            "https://user@chat.example/",
            "http://chat.example/",
        ] {
            assert!(Site { url, ..site }.validate_origin().is_err());
        }
        let other = Site {
            url: "https://chat.example/",
            ..site
        };
        other.validate_origin().unwrap();
        assert!(other.allows("https://chat.example/rooms"));
        assert!(!other.allows(site.url));
        assert!(site.allows("https://web.whatsapp.com/"));
        assert!(site.allows("https://web.whatsapp.com/?test"));
        for url in [
            "http://web.whatsapp.com/",
            "https://web.whatsapp.com.evil.test/",
            "https://web.whatsapp.com@evil.test/",
            "file:///etc/passwd",
        ] {
            assert!(!site.allows(url));
        }
    }

    #[test]
    fn worker_frames_are_bounded_and_keep_multiline_notifications() {
        let mut wire = Vec::new();
        let notice = WorkerEvent::Notice {
            id: 7,
            title: "Alex".into(),
            text: "Hi\nsecond line".into(),
        };
        write_frame(&mut wire, &notice).unwrap();
        write_frame(&mut wire, &WorkerEvent::Window(42)).unwrap();
        write_frame(&mut wire, &WorkerEvent::LoadFailed).unwrap();
        let started = WorkerEvent::AttachmentStarted {
            id: 1,
            filename: "photo.jpg".into(),
        };
        write_frame(&mut wire, &started).unwrap();
        let attachment = WorkerEvent::Attachment {
            id: 1,
            filename: "photo.jpg".into(),
            bytes: 4,
            result: Ok("/tmp/photo.jpg".into()),
        };
        write_frame(&mut wire, &attachment).unwrap();
        let mut wire = wire.as_slice();
        assert_eq!(read_frame(&mut wire).unwrap(), Some(notice));
        assert_eq!(
            read_frame(&mut wire).unwrap(),
            Some(WorkerEvent::Window(42))
        );
        assert_eq!(
            read_frame(&mut wire).unwrap(),
            Some(WorkerEvent::LoadFailed)
        );
        assert_eq!(read_frame(&mut wire).unwrap(), Some(started));
        assert_eq!(read_frame(&mut wire).unwrap(), Some(attachment));
        assert_eq!(read_frame::<WorkerEvent>(&mut wire).unwrap(), None);
        assert!(read_frame::<Panel>(&mut b"{}".as_slice()).is_err());
        assert!(read_frame::<Panel>(&mut vec![b' '; MAX_FRAME as usize].as_slice()).is_err());
    }
}
