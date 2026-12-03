//! GTK/WebKit runs in a child process and embeds its X11 window in Slint's panel.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    os::{fd::AsFd, unix::fs::DirBuilderExt},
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
use gtk::prelude::{Cast, ContainerExt, GtkSettingsExt, WidgetExt};
use kdeconnect_core::plugins::notification::Notification;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use slint::{
    CloseRequestResponse, ComponentHandle, Timer, TimerMode, winit_030::WinitWindowAccessor,
};
use webkit2gtk::{
    CacheModel, CookieManagerExt, CookiePersistentStorage, NavigationPolicyDecision,
    NavigationPolicyDecisionExt, NavigationType, NetworkError, PolicyDecisionExt,
    PolicyDecisionType, PolicyError, SecurityOrigin, URIRequestExt, WebContextExt, WebViewExt,
    WebsiteDataManager, WebsiteDataManagerExt,
};
use wry::{
    PermissionKind, PermissionResponse, Rect, WebView, WebViewBuilder, WebViewBuilderExtUnix,
    WebViewExtUnix,
    dpi::{PhysicalPosition, PhysicalSize},
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
};
use x11rb::{
    connection::Connection,
    protocol::{
        shape::{ConnectionExt as ShapeExt, SK, SO},
        xproto::{ClipOrdering, ConfigureWindowAux, ConnectionExt, InputFocus, Rectangle as XRect},
    },
    rust_connection::RustConnection,
};

use crate::{state::now_ms, ui::MainWindow};

mod downloads;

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

pub fn run_web_chat_worker(arg: &std::ffi::OsStr) -> anyhow::Result<bool> {
    let Some(chat) = CHATS.iter().find(|chat| arg == chat.site.worker_arg) else {
        return Ok(false);
    };
    worker(chat.site)?;
    Ok(true)
}

const MAX_FRAME: u64 = 64 * 1024;
/// Delay preloading until the main window has settled.
const PRELOAD_DELAY: Duration = Duration::from_secs(1);
/// Page size, in pixels, until the chat panel has been laid out once.
const PRELOAD_SIZE: (u16, u16) = (1000, 700);
/// Longest title or text kept from one web notification.
const MAX_NOTICE_CHARS: usize = 4000;

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct PageNotice {
    title: String,
    text: String,
}

fn page_notice(message: &str) -> Option<(String, String)> {
    let notice: PageNotice = serde_json::from_str(message).ok()?;
    let trim = |value: String| value.chars().take(MAX_NOTICE_CHARS).collect::<String>();
    let (title, text) = (trim(notice.title), trim(notice.text));
    (!(title.is_empty() && text.is_empty())).then_some((title, text))
}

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
        }
    }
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
        // The validated origin ends in '/', so lookalike hosts and userinfo cannot match.
        url.starts_with(self.url)
    }
}

/// Lasso's own X11 connection, used to move the worker's window between parents.
struct X11 {
    conn: RustConnection,
    root: u32,
}

impl X11 {
    fn connect() -> anyhow::Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("connect to X11")?;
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
    layout: Option<SyncSender<Panel>>,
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

pub(super) fn bind_web_chats(ui: &MainWindow, publish: super::NotificationSink) -> Vec<Timer> {
    let chats = CHATS;
    for chat in chats {
        (chat.enable)(ui, true);
    }
    let x11 = match X11::connect() {
        Ok(x11) => Rc::new(x11),
        Err(error) => {
            tracing::warn!(%error, "embedded web chats unavailable");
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
        CloseRequestResponse::HideWindow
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
    let preloaded = Cell::new(false);
    let reset_browser = browser.clone();
    let reset_ui = ui.as_weak();
    ui.on_disconnect_whatsapp(move || {
        let Some(ui) = reset_ui.upgrade() else { return };
        if ui.get_whatsapp_disconnecting() { return; }
        ui.set_whatsapp_disconnecting(true);
        let browser = reset_browser.borrow_mut().take();
        let reset_ui = reset_ui.clone();
        std::thread::spawn(move || {
            drop(browser);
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
            let preload = !preloaded.get() && started.elapsed() >= PRELOAD_DELAY;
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
                    .try_send(panel)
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
    let (layout, commands) = sync_channel(1);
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
                        use kdeconnect_core::filetransfer::{
                            TransferDirection, TransferInfo, TransferState,
                        };
                        let (state, path) = match result {
                            Ok(path) => (
                                TransferState::Completed,
                                path.to_string_lossy().into_owned(),
                            ),
                            Err(error) => (TransferState::Failed(error), String::new()),
                        };
                        downloads.remove(&id);
                        let active = active_download_status(&downloads);
                        let info = TransferInfo {
                            transfer_id: format!("{}attachment-{session}-{id}", site.notice_prefix),
                            device_id: String::new(),
                            filename,
                            direction: TransferDirection::Download,
                            bytes_transferred: bytes,
                            total_bytes: bytes,
                            path,
                            phone_source_path: None,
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

fn worker(site: Site) -> anyhow::Result<()> {
    site.validate_origin()?;
    let _profile_lock = lock_profile(&profile_path(site)?)?;
    // Keep the protocol on a private copy of stdout; stray library output goes to stderr.
    let events = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    rustix::stdio::dup2_stdout(io::stderr())?;
    let events = Rc::new(RefCell::new(events));
    gtk::gdk::set_allowed_backends("x11");
    gtk::init().context("initialize web chat GTK worker")?;
    let (x11, _) = x11rb::connect(None)?;
    let x11 = Rc::new(x11);
    let window = gtk::Window::new(gtk::WindowType::Popup);
    let fixed = gtk::Fixed::new();
    window.add(&fixed);
    WidgetExt::realize(&window);
    let native = window
        .window()
        .and_then(|window| window.downcast::<gdkx11::X11Window>().ok())
        .context("missing web chat X11 window")?;
    let id = u32::try_from(native.xid())?;
    write_frame(&mut *events.borrow_mut(), &WorkerEvent::Window(id))?;
    let (send, mut layouts) = tokio::sync::watch::channel(None);
    std::thread::Builder::new()
        .name("web-chat-parent".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            while let Ok(Some(panel)) = read_frame::<Panel>(&mut input) {
                if send.send(Some(panel)).is_err() {
                    break;
                }
            }
        })?;
    gtk::glib::MainContext::default().block_on(async move {
        let mut web = None;
        let mut size = PRELOAD_SIZE;
        let mut placed = None;
        while layouts.changed().await.is_ok() {
            let Some(panel) = *layouts.borrow_and_update() else {
                continue;
            };
            sync_theme(panel.dark);
            if panel.visible {
                ensure!(
                    panel.width > 0 && panel.height > 0,
                    "invalid web chat panel size"
                );
                size = (panel.width, panel.height);
            }
            let (width, height) = size;
            // The page never hides: off-screen it keeps loading and stays laid out at the panel's
            // last size, so opening the tab shows it at once.
            let (x, y) = if panel.visible {
                (i32::from(panel.x), i32::from(panel.y))
            } else {
                (-i32::from(width) - 100, -i32::from(height) - 100)
            };
            let toast = if panel.visible { panel.toast } else { [0; 4] };
            if placed == Some((x, y, width, height, toast)) {
                continue;
            }
            let bounds = Rect {
                position: PhysicalPosition::new(0, 0).into(),
                size: PhysicalSize::new(u32::from(width), u32::from(height)).into(),
            };
            match &web {
                None => {
                    web = Some(create(
                        site,
                        &fixed,
                        bounds,
                        x11.clone(),
                        id,
                        events.clone(),
                    )?)
                }
                Some(web) => web.set_bounds(bounds)?,
            }
            if placed.is_none() {
                window.show_all();
            }
            x11.configure_window(
                id,
                &ConfigureWindowAux::new()
                    .x(x)
                    .y(y)
                    .width(u32::from(width))
                    .height(u32::from(height)),
            )?;
            // The native X11 child would otherwise paint and take clicks over the Slint toast.
            if toast[2] != 0 && toast[3] != 0 {
                set_toast_cutout(&x11, id, width, height, toast)?;
            } else if placed
                .is_some_and(|(_, _, _, _, previous)| previous[2] != 0 && previous[3] != 0)
            {
                set_toast_cutout(&x11, id, width, height, [0; 4])?;
            }
            x11.flush()?;
            placed = Some((x, y, width, height, toast));
        }
        Ok::<_, anyhow::Error>(())
    })
}

fn set_toast_cutout(
    x11: &RustConnection,
    id: u32,
    width: u16,
    height: u16,
    toast: [u16; 4],
) -> anyhow::Result<()> {
    if toast[2] == 0 || toast[3] == 0 {
        x11.shape_mask(SO::SET, SK::BOUNDING, id, 0, 0, x11rb::NONE)?
            .check()?;
    } else {
        x11.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::UNSORTED,
            id,
            0,
            0,
            &around_toast(width, height, toast),
        )?
        .check()?;
    }
    Ok(())
}

fn around_toast(width: u16, height: u16, [x, y, w, h]: [u16; 4]) -> [XRect; 4] {
    let x = x.min(width);
    let y = y.min(height);
    let right = x.saturating_add(w).min(width);
    let bottom = y.saturating_add(h).min(height);
    let rect = |x: u16, y: u16, width, height| XRect {
        x: i16::try_from(x).unwrap_or(i16::MAX),
        y: i16::try_from(y).unwrap_or(i16::MAX),
        width,
        height,
    };
    [
        rect(0, 0, width, y),
        rect(0, y, x, bottom - y),
        rect(right, y, width - right, bottom - y),
        rect(0, bottom, width, height - bottom),
    ]
}

fn sync_theme(dark: bool) {
    if let Some(settings) = gtk::Settings::default()
        && settings.is_gtk_application_prefer_dark_theme() != dark
    {
        settings.set_gtk_application_prefer_dark_theme(dark);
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
        Err(error) => Err(error).context("remove web chat profile"),
    }
}

fn create(
    site: Site,
    fixed: &gtk::Fixed,
    bounds: Rect,
    x11: Rc<RustConnection>,
    id: u32,
    events: Rc<RefCell<File>>,
) -> anyhow::Result<WebView> {
    let profile = profile_path(site)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&profile)?;
    let profile_path = profile
        .to_str()
        .context("WebKit profile path is not UTF-8")?;
    let data = WebsiteDataManager::builder()
        .base_cache_directory(profile_path)
        .base_data_directory(profile_path)
        .build();
    let cookies = data.cookie_manager().context("no WebKit cookie manager")?;
    let cookie_path = profile.join("cookies");
    cookies.set_persistent_storage(
        cookie_path
            .to_str()
            .context("WebKit cookie path is not UTF-8")?,
        CookiePersistentStorage::Text,
    );
    let context = webkit2gtk::WebContext::builder()
        .website_data_manager(&data)
        .build();
    if !context.is_sandbox_enabled() {
        context.set_sandbox_enabled(true);
    }
    ensure!(context.is_sandbox_enabled(), "WebKit sandbox unavailable");
    context.set_cache_model(CacheModel::WebBrowser);
    context.connect_initialize_notification_permissions(move |context| {
        // WebKit forgets notification permission across launches; the page needs it to notify.
        let origin = SecurityOrigin::for_uri(site.url);
        context.initialize_notification_permissions(&[&origin], &[]);
    });
    downloads::bind(&context, site, events.clone());
    let related = webkit2gtk::WebView::builder().web_context(&context).build();
    let next_notice = Cell::new(0_u64);
    let notice_events = events.clone();
    let web = WebViewBuilder::new()
        .with_related_view(related)
        .with_bounds(bounds)
        .with_initialization_script(site.notification_script)
        .with_ipc_handler(move |request| {
            if !site.allows(&request.uri().to_string()) {
                return;
            }
            let Some((title, text)) = page_notice(request.body()) else {
                return;
            };
            let id = next_notice.get();
            next_notice.set(id.wrapping_add(1));
            if let Err(error) = write_frame(
                &mut *notice_events.borrow_mut(),
                &WorkerEvent::Notice { id, title, text },
            ) {
                tracing::warn!(%error, "could not forward web chat notification");
            }
        })
        .with_permission_handler(|kind| {
            if kind == PermissionKind::Notifications {
                PermissionResponse::Allow
            } else {
                PermissionResponse::Deny
            }
        })
        .with_focused(false)
        .build_gtk(fixed)?;
    let widget = web.webview();
    downloads::hide_menu_items(&widget);
    widget.connect_decide_policy(move |view, decision, kind| {
        if !matches!(
            kind,
            PolicyDecisionType::NavigationAction | PolicyDecisionType::NewWindowAction
        ) {
            return false;
        }
        let action = decision
            .downcast_ref::<NavigationPolicyDecision>()
            .and_then(|d| d.navigation_action());
        if let Some(action) = action
            && let Some(uri) = action.request().and_then(|request| request.uri())
        {
            let from_chat = view.uri().is_some_and(|current| site.allows(&current));
            let clicked = from_chat
                && action.is_user_gesture()
                && (action.navigation_type() == NavigationType::LinkClicked
                    || kind == PolicyDecisionType::NewWindowAction);
            if clicked && external_link(site, &uri) {
                gtk::gio::AppInfo::launch_default_for_uri_async(
                    &uri,
                    None::<&gtk::gio::AppLaunchContext>,
                    None::<&gtk::gio::Cancellable>,
                    |result| {
                        if let Err(error) = result {
                            tracing::warn!(%error, "could not open the default browser");
                        }
                    },
                );
            } else if from_chat
                && action.is_user_gesture()
                && site.attachments
                && uri
                    .strip_prefix("blob:")
                    .is_some_and(|origin| site.allows(origin))
            {
                decision.download();
                return true;
            } else if kind == PolicyDecisionType::NavigationAction && site.allows(&uri) {
                decision.use_();
                return true;
            }
        }
        decision.ignore();
        true
    });
    widget.connect_load_failed(move |_, _, _, error| {
        if !error.matches(NetworkError::Cancelled)
            && !error.matches(PolicyError::FrameLoadInterruptedByPolicyChange)
        {
            tracing::warn!(%error, "web chat Web load failed");
            if let Err(error) = write_frame(&mut *events.borrow_mut(), &WorkerEvent::LoadFailed) {
                tracing::warn!(%error, "could not report web chat load failure");
            }
        }
        true // Suppress WebKit's built-in error page.
    });
    widget.connect_button_press_event(move |widget, event| {
        widget.grab_focus();
        if let Err(error) = x11
            .set_input_focus(InputFocus::PARENT, id, event.time())
            .map_err(anyhow::Error::from)
            .and_then(|cookie| cookie.check().map_err(Into::into))
        {
            tracing::debug!(%error, "could not focus web chat webview");
        }
        gtk::glib::Propagation::Proceed
    });
    web.load_url(site.url)?;
    Ok(web)
}

fn external_link(site: Site, url: &str) -> bool {
    !site.allows(url)
        && url.parse::<wry::http::Uri>().is_ok_and(|uri| {
            matches!(uri.scheme_str(), Some("http" | "https"))
                && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
        })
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
        set_toast_cutout(&x11, child, panel.width, panel.height, panel.toast)?;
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

        set_toast_cutout(&x11, child, panel.width, panel.height, [0; 4])?;
        click(x + w / 2, y + h / 2)?;
        assert!(
            matches!(x11.poll_for_event()?, Some(x11rb::protocol::Event::ButtonPress(event)) if event.event == child)
        );

        ui.set_web_download_status("Saved to Downloads: photo.jpg".into());
        set_toast_cutout(&x11, child, panel.width, panel.height, panel.toast)?;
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
    fn the_toast_cutout_preserves_the_rest_of_the_webview() {
        let region = around_toast(80, 40, [10, 5, 20, 15]);
        for y in 0..40_i16 {
            for x in 0..80_i16 {
                let covered = region.iter().any(|r| {
                    x >= r.x && y >= r.y && x < r.x + r.width as i16 && y < r.y + r.height as i16
                });
                assert_eq!(covered, !((10..30).contains(&x) && (5..20).contains(&y)));
            }
        }
    }

    #[test]
    fn browser_handoff_is_only_for_external_http_links() {
        let site = super::super::whatsapp::SITE;
        assert!(external_link(site, "https://nlnet.nl/project/"));
        assert!(external_link(site, "http://example.org/"));
        for url in [
            site.url,
            "file:///tmp/test",
            "javascript:alert(1)",
            "blob:https://web.whatsapp.com/id",
            "https://user@host.test/",
            "https:///missing",
        ] {
            assert!(!external_link(site, url), "{url}");
        }
    }

    #[test]
    fn web_chat_notices_are_validated_and_bounded() {
        assert_eq!(
            page_notice(r#"{"title":"Alex","text":"Hi"}"#),
            Some(("Alex".into(), "Hi".into()))
        );
        assert_eq!(page_notice(r#"{"title":"","text":""}"#), None);
        assert_eq!(page_notice("not json"), None);
        let long = format!(
            r#"{{"title":"{}","text":""}}"#,
            "a".repeat(MAX_NOTICE_CHARS + 1)
        );
        assert_eq!(
            page_notice(&long).unwrap().0.chars().count(),
            MAX_NOTICE_CHARS
        );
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
