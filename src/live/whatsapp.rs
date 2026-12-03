//! GTK/WebKit runs in a child process and embeds its X11 window in Slint's panel.

use std::{
    cell::{Cell, RefCell},
    fs::File,
    io::{self, BufRead, BufReader, Write},
    os::{fd::AsFd, unix::fs::DirBuilderExt},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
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
    CacheModel, CookieManagerExt, CookiePersistentStorage, DownloadExt, SecurityOrigin,
    WebContextExt, WebsiteDataManager, WebsiteDataManagerExt,
};
use wry::{
    NewWindowResponse, PermissionKind, PermissionResponse, Rect, WebView, WebViewBuilder,
    WebViewBuilderExtUnix, WebViewExtUnix,
    dpi::{PhysicalPosition, PhysicalSize},
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
};
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConfigureWindowAux, ConnectionExt, InputFocus},
    rust_connection::RustConnection,
};

use crate::{
    state::{WHATSAPP_WEB_NOTICE, now_ms},
    ui::MainWindow,
};

const URL: &str = "https://web.whatsapp.com/";
const MAX_FRAME: u64 = 64 * 1024;
/// Lasso starts WhatsApp Web on its own this long after launch, once the window has settled.
const PRELOAD_DELAY: Duration = Duration::from_secs(1);
/// Page size, in pixels, until the WhatsApp tab has been laid out once.
const PRELOAD_SIZE: (u16, u16) = (1000, 700);
/// Longest title or text kept from one web notification.
const MAX_NOTICE_CHARS: usize = 4000;
/// WebKitGTK does not reliably raise `show-notification` for WhatsApp, so the page reports its
/// own notifications. Granted permission stops WhatsApp from waiting for a browser prompt.
const NOTIFICATION_BRIDGE: &str = r#"(() => {
  const send = (title, options) => {
    try {
      window.ipc.postMessage(JSON.stringify({
        title: String(title ?? ""),
        text: String(options?.body ?? ""),
      }));
    } catch (_) {}
  };
  class LassoNotification extends EventTarget {
    constructor(title, options = {}) {
      super();
      Object.assign(this, { title: String(title ?? ""), body: options.body ?? "", tag: options.tag ?? "", data: options.data, onclick: null, onclose: null, onerror: null, onshow: null });
      send(title, options);
    }
    close() {}
    static get permission() { return "granted"; }
    static requestPermission(done) { done?.("granted"); return Promise.resolve("granted"); }
  }
  window.Notification = LassoNotification;
  if (window.ServiceWorkerRegistration) {
    ServiceWorkerRegistration.prototype.showNotification = (title, options) => {
      send(title, options);
      return Promise.resolve();
    };
  }
  const query = navigator.permissions?.query?.bind(navigator.permissions);
  if (query) {
    navigator.permissions.query = (descriptor) => descriptor?.name === "notifications"
      ? Promise.resolve({ state: "granted", onchange: null })
      : query(descriptor);
  }
})();"#;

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
struct Panel {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    visible: bool,
    dark: bool,
}

/// What the worker tells Lasso.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum WorkerEvent {
    /// The worker's top-level X11 window; Lasso places it in its own window.
    Window(u32),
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
            "incomplete or oversized WhatsApp frame",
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
            "oversized WhatsApp frame",
        ));
    }
    frame.push(b'\n');
    output.write_all(&frame)?;
    output.flush()
}

fn allowed(url: &str) -> bool {
    url.starts_with(URL)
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

pub fn bind(ui: &MainWindow) -> Timer {
    ui.set_whatsapp_enabled(true);
    let x11 = match X11::connect() {
        Ok(x11) => Rc::new(x11),
        Err(error) => {
            tracing::warn!(%error, "WhatsApp Web unavailable");
            ui.set_whatsapp_error("Could not run the embedded browser.".into());
            return Timer::default();
        }
    };
    let browser = Rc::new(RefCell::new(None::<Browser>));
    let (closing, park) = (browser.clone(), x11.clone());
    ui.window().on_close_requested(move || {
        // The worker keeps running in the tray, so WhatsApp notifications still reach Home.
        let mut browser = closing.borrow_mut();
        if let Some(running) = browser.as_mut()
            && let Err(error) = running.park(&park)
        {
            tracing::warn!(%error, "could not keep WhatsApp running");
            stop(browser.take());
        }
        CloseRequestResponse::HideWindow
    });

    let weak = ui.as_weak();
    let timer = Timer::default();
    let started = Instant::now();
    let preloaded = Cell::new(false);
    timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(ui) = weak.upgrade() else { return };
        let scale = ui.window().scale_factor();
        let mut panel = Panel {
            x: (ui.get_whatsapp_x() * scale).round() as i16,
            y: (ui.get_whatsapp_y() * scale).round() as i16,
            width: (ui.get_whatsapp_width() * scale).round().max(1.0) as u16,
            height: (ui.get_whatsapp_height() * scale).round().max(1.0) as u16,
            visible: ui.window().is_visible()
                && ui.get_whatsapp_visible()
                && ui.get_whatsapp_width() > 0.0
                && ui.get_whatsapp_height() > 0.0,
            dark: ui.get_whatsapp_dark(),
        };
        let result = (|| -> anyhow::Result<()> {
            let mut browser = browser.borrow_mut();
            // Start once on its own after launch, so WhatsApp is loaded before the first click.
            let preload = !preloaded.get() && started.elapsed() >= PRELOAD_DELAY;
            if browser.is_none() && (panel.visible || preload) {
                preloaded.set(true);
                *browser = Some(spawn(&ui)?);
            }
            let Some(browser) = browser.as_mut() else {
                return Ok(());
            };
            ensure!(
                browser.child.try_wait()?.is_none(),
                "WhatsApp worker exited"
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
                    .context("WhatsApp worker stopped")?
                    .try_send(panel)
                {
                    Ok(()) => browser.sent = Some(panel),
                    Err(TrySendError::Full(_)) => (), // retry only the latest layout
                    Err(TrySendError::Disconnected(_)) => {
                        anyhow::bail!("WhatsApp worker disconnected")
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            stop(browser.borrow_mut().take());
            tracing::warn!(%error, "WhatsApp Web unavailable");
            ui.set_whatsapp_error("Could not run the embedded browser.".into());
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
        .context("WhatsApp Web needs X11 or XWayland")?;
    Ok(u32::try_from(window)?)
}

fn spawn(ui: &MainWindow) -> anyhow::Result<Browser> {
    let (layout, commands) = sync_channel(1);
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--whatsapp-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .context("missing WhatsApp worker stdin")?;
    let output = child
        .stdout
        .take()
        .context("missing WhatsApp worker stdout")?;
    // WebKit's notification ids restart with each worker.
    let session = child.id();
    let browser = Browser {
        child,
        layout: Some(layout),
        sent: None,
        window: Arc::default(),
        parent: None,
    };
    std::thread::Builder::new()
        .name("whatsapp-layout".into())
        .spawn(move || {
            for panel in commands {
                if write_frame(&mut input, &panel).is_err() {
                    break;
                }
            }
        })?;
    let weak = ui.as_weak();
    let reported = browser.window.clone();
    std::thread::Builder::new()
        .name("whatsapp-events".into())
        .spawn(move || {
            let mut output = BufReader::new(output);
            loop {
                match read_frame(&mut output) {
                    Ok(Some(WorkerEvent::Window(id))) => reported.store(id, Ordering::Release),
                    Ok(Some(WorkerEvent::Notice { id, title, text })) => {
                        let shown = weak.upgrade_in_event_loop(move |ui| {
                            super::show_pc_notification(
                                &ui,
                                Notification {
                                    id: Some(format!("{WHATSAPP_WEB_NOTICE}{session}-{id}")),
                                    app_name: Some("WhatsApp".into()),
                                    title: Some(title),
                                    text: Some(text),
                                    time: Some(now_ms().to_string()),
                                    is_clearable: Some(true),
                                    ..Default::default()
                                },
                            )
                        });
                        if shown.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(%error, "stopped reading WhatsApp worker events");
                        break;
                    }
                }
            }
        })?;
    Ok(browser)
}

pub fn worker() -> anyhow::Result<()> {
    // Keep the protocol on a private copy of stdout; stray library output goes to stderr.
    let events = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    rustix::stdio::dup2_stdout(io::stderr())?;
    let events = Rc::new(RefCell::new(events));
    gtk::gdk::set_allowed_backends("x11");
    gtk::init().context("initialize WhatsApp GTK worker")?;
    let (x11, _) = x11rb::connect(None)?;
    let x11 = Rc::new(x11);
    let window = gtk::Window::new(gtk::WindowType::Popup);
    let fixed = gtk::Fixed::new();
    window.add(&fixed);
    WidgetExt::realize(&window);
    let native = window
        .window()
        .and_then(|window| window.downcast::<gdkx11::X11Window>().ok())
        .context("missing WhatsApp X11 window")?;
    let id = u32::try_from(native.xid())?;
    write_frame(&mut *events.borrow_mut(), &WorkerEvent::Window(id))?;
    let (send, mut layouts) = tokio::sync::watch::channel(None);
    std::thread::Builder::new()
        .name("whatsapp-parent".into())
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
                    "invalid WhatsApp panel size"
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
            if placed == Some((x, y, width, height)) {
                continue;
            }
            let bounds = Rect {
                position: PhysicalPosition::new(0, 0).into(),
                size: PhysicalSize::new(u32::from(width), u32::from(height)).into(),
            };
            match &web {
                None => web = Some(create(&fixed, bounds, x11.clone(), id, events.clone())?),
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
            x11.flush()?;
            placed = Some((x, y, width, height));
        }
        Ok::<_, anyhow::Error>(())
    })
}

fn sync_theme(dark: bool) {
    if let Some(settings) = gtk::Settings::default()
        && settings.is_gtk_application_prefer_dark_theme() != dark
    {
        settings.set_gtk_application_prefer_dark_theme(dark);
    }
}

fn create(
    fixed: &gtk::Fixed,
    bounds: Rect,
    x11: Rc<RustConnection>,
    id: u32,
    events: Rc<RefCell<File>>,
) -> anyhow::Result<WebView> {
    let profile = dirs::data_local_dir()
        .context("no local application data directory")?
        .join("lasso/whatsapp");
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
    context.connect_initialize_notification_permissions(|context| {
        // WebKit forgets notification permission across launches; the page needs it to notify.
        let whatsapp = SecurityOrigin::for_uri(URL);
        context.initialize_notification_permissions(&[&whatsapp], &[]);
    });
    context.connect_download_started(|_, download| download.cancel());
    let related = webkit2gtk::WebView::builder().web_context(&context).build();
    let next_notice = Cell::new(0_u64);
    let web = WebViewBuilder::new()
        .with_related_view(related)
        .with_bounds(bounds)
        .with_initialization_script(NOTIFICATION_BRIDGE)
        .with_ipc_handler(move |request| {
            if !allowed(&request.uri().to_string()) {
                return;
            }
            let Some((title, text)) = page_notice(request.body()) else {
                return;
            };
            let id = next_notice.get();
            next_notice.set(id.wrapping_add(1));
            if let Err(error) = write_frame(
                &mut *events.borrow_mut(),
                &WorkerEvent::Notice { id, title, text },
            ) {
                tracing::warn!(%error, "could not forward WhatsApp notification");
            }
        })
        .with_navigation_handler(|url| allowed(&url))
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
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
    widget.connect_button_press_event(move |widget, event| {
        widget.grab_focus();
        if let Err(error) = x11
            .set_input_focus(InputFocus::PARENT, id, event.time())
            .map_err(anyhow::Error::from)
            .and_then(|cookie| cookie.check().map_err(Into::into))
        {
            tracing::debug!(%error, "could not focus WhatsApp webview");
        }
        gtk::glib::Propagation::Proceed
    });
    web.load_url(URL)?;
    Ok(web)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whatsapp_web_can_navigate_inside_lasso() {
        assert!(allowed("https://web.whatsapp.com/"));
        assert!(allowed("https://web.whatsapp.com/?test"));
        for url in [
            "http://web.whatsapp.com/",
            "https://web.whatsapp.com.evil.test/",
            "https://web.whatsapp.com@evil.test/",
            "file:///etc/passwd",
        ] {
            assert!(!allowed(url));
        }
    }

    #[test]
    fn whatsapp_page_notices_are_validated_and_bounded() {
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
        let mut wire = wire.as_slice();
        assert_eq!(read_frame(&mut wire).unwrap(), Some(notice));
        assert_eq!(
            read_frame(&mut wire).unwrap(),
            Some(WorkerEvent::Window(42))
        );
        assert_eq!(read_frame::<WorkerEvent>(&mut wire).unwrap(), None);
        assert!(read_frame::<Panel>(&mut b"{}".as_slice()).is_err());
        assert!(read_frame::<Panel>(&mut vec![b' '; MAX_FRAME as usize].as_slice()).is_err());
    }
}
