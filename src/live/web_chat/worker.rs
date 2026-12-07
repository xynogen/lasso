//! GTK/WebKit child process and its native window.

use std::{
    cell::{Cell, RefCell},
    fs::File,
    io,
    os::{fd::AsFd, unix::fs::DirBuilderExt},
    rc::Rc,
};

use anyhow::{Context, ensure};
use gtk::prelude::{Cast, ContainerExt, GtkSettingsExt, WidgetExt};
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
};
use x11rb::{
    connection::Connection,
    protocol::{
        shape::{ConnectionExt as ShapeExt, SK, SO},
        xproto::{ClipOrdering, ConfigureWindowAux, ConnectionExt, InputFocus, Rectangle as XRect},
    },
    rust_connection::RustConnection,
};

use super::{
    CHATS, Site, ToWorker, WorkerEvent, downloads, lock_profile, profile_path, read_frame,
    write_frame,
};

pub fn run_web_chat_worker(arg: &std::ffi::OsStr) -> anyhow::Result<bool> {
    let Some(chat) = CHATS.iter().find(|chat| arg == chat.site.worker_arg) else {
        return Ok(false);
    };
    worker(chat.site)?;
    Ok(true)
}

/// Page size, in pixels, until the chat panel has been laid out once.
const PRELOAD_SIZE: (u16, u16) = (1000, 700);
#[cfg(test)]
use super::super::whatsapp::MAX_NOTICE_CHARS;
use super::super::whatsapp::page_notice;

fn worker(site: Site) -> anyhow::Result<()> {
    site.validate_origin()?;
    let _profile_lock = lock_profile(&profile_path(site)?)?;
    // Keep the protocol on a private copy of stdout; stray library output goes to stderr.
    let events = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    rustix::stdio::dup2_stdout(io::stderr())?;
    let events = Rc::new(RefCell::new(events));
    gtk::gdk::set_allowed_backends("x11");
    gtk::init().context("could not initialize GTK for web chat")?;
    let (x11, _) = x11rb::connect(None)?;
    let x11 = Rc::new(x11);
    let window = gtk::Window::new(gtk::WindowType::Popup);
    let fixed = gtk::Fixed::new();
    window.add(&fixed);
    WidgetExt::realize(&window);
    let native = window
        .window()
        .and_then(|window| window.downcast::<gdkx11::X11Window>().ok())
        .context("could not find the web chat X11 window")?;
    let id = u32::try_from(native.xid())?;
    write_frame(&mut *events.borrow_mut(), &WorkerEvent::Window(id))?;
    let (send, mut layouts) = tokio::sync::watch::channel(None);
    let (attach, mut attachments) = tokio::sync::mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("web-chat-parent".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            while let Ok(Some(message)) = read_frame::<ToWorker>(&mut input) {
                let sent = match message {
                    ToWorker::Layout(panel) => send.send(Some(panel)).is_ok(),
                    ToWorker::Attach(files) => attach.send(files).is_ok(),
                };
                if !sent {
                    break;
                }
            }
        })?;
    gtk::glib::MainContext::default().block_on(async move {
        let mut web: Option<WebView> = None;
        let mut size = PRELOAD_SIZE;
        let mut placed = None;
        let mut reloads = 0;
        loop {
            tokio::select! {
                changed = layouts.changed() => if changed.is_err() { break },
                Some(files) = attachments.recv() => {
                    if let Some(web) = &web {
                        attach_files(&web.webview(), &files);
                    }
                    continue;
                }
            }
            let Some(panel) = *layouts.borrow_and_update() else {
                continue;
            };
            sync_theme(panel.dark);
            if panel.reloads != reloads {
                reloads = panel.reloads;
                if let Some(web) = &web {
                    web.reload()?;
                }
            }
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

pub(super) fn set_toast_cutout(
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
    bind_attachment_preview(&widget, site);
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
            let from_chat = view
                .uri()
                .is_some_and(|current| site.allows(&current) || site.own_blob(&current));
            let clicked = from_chat
                && action.is_user_gesture()
                && (action.navigation_type() == NavigationType::LinkClicked
                    || kind == PolicyDecisionType::NewWindowAction);
            if clicked && site.external_link(&uri) {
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
            } else if clicked && site.own_blob(&uri) {
                decision.download();
                return true;
            } else if kind == PolicyDecisionType::NavigationAction
                && from_chat
                && (site.allows(&uri) || site.own_blob(&uri))
            {
                // The page's own viewer loads its blob in a frame; the blob stays on this origin.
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
            tracing::warn!(%error, "could not load the web chat page");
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
            tracing::debug!(%error, "could not focus the web chat view");
        }
        gtk::glib::Propagation::Proceed
    });
    widget.connect_key_press_event(|view, event| {
        if is_paste_key(event) && paste_image(view) {
            gtk::glib::Propagation::Stop
        } else {
            gtk::glib::Propagation::Proceed
        }
    });
    web.load_url(site.url)?;
    Ok(web)
}

/// WhatsApp opens an attachment in a window of its own, which Lasso keeps closed. A blob from
/// the page's own origin (a PDF, for one) is shown in the tab instead, so it can be read there.
fn bind_attachment_preview(view: &webkit2gtk::WebView, site: Site) {
    use gtk::glib::variant::ToVariant;
    view.connect_create(move |view, action| {
        let uri = action
            .request()
            .and_then(|request| request.uri())
            .unwrap_or_default();
        if site.own_blob(&uri) {
            // The blob is only valid in the page that made it, so the page opens it.
            let source = format!("blob:{}", site.url);
            view.call_async_javascript_function(
                "function (url) { window.open(url, \"_self\"); }",
                Some(&(source, uri.to_string()).to_variant()),
                None,
                None,
                None::<&gtk::gio::Cancellable>,
                |result| {
                    if let Err(error) = result {
                        tracing::warn!(%error, "could not preview the attachment");
                    }
                },
            );
        }
        None
    });
}

fn is_paste_key(event: &gtk::gdk::EventKey) -> bool {
    use gtk::gdk::{ModifierType, keys::constants as key};
    let mods = event.state()
        & (ModifierType::CONTROL_MASK | ModifierType::SHIFT_MASK | ModifierType::MOD1_MASK);
    let ctrl = mods.contains(ModifierType::CONTROL_MASK) && !mods.contains(ModifierType::MOD1_MASK);
    let keyval = event.keyval().to_lower();
    (ctrl && keyval == key::v) || (mods == ModifierType::SHIFT_MASK && keyval == key::Insert)
}

/// WebKitGTK pastes a clipboard image as an inline `<img>` and leaves `clipboardData.files`
/// empty, which WhatsApp ignores. A synthetic paste event is ignored too. Hand the image to
/// the page's own file input, which starts WhatsApp's upload. Text keeps WebKit's paste.
/// WebKit's own image paste does nothing in WhatsApp, so it is stopped either way; a page
/// with no image input (no chat open) is logged instead of failing silently.
fn paste_image(view: &webkit2gtk::WebView) -> bool {
    let Some(image) = crate::platform::clipboard_image() else {
        return false;
    };
    let png = match image.to_png() {
        Ok(png) => png,
        Err(error) => {
            tracing::warn!(%error, "could not encode the pasted image");
            return false;
        }
    };
    view.evaluate_javascript(
        &paste_script(&gtk::glib::base64_encode(&png)),
        None,
        None,
        None::<&gtk::gio::Cancellable>,
        |result| {
            if let Err(error) = result {
                tracing::warn!(%error, "could not paste the image into the web chat");
            }
        },
    );
    true
}

fn paste_script(png_base64: &str) -> String {
    let file =
        serde_json::json!([{ "name": "image.png", "type": "image/png", "data": png_base64 }]);
    attach_script(&file.to_string())
}

// ponytail: files travel to the page as base64 in one script; past this size use a custom URI scheme.
const MAX_DROP_BYTES: u64 = 64 * 1024 * 1024;

/// Files dropped on the tab go to the page's file input, the way paste sends an image.
fn attach_files(view: &webkit2gtk::WebView, paths: &[std::path::PathBuf]) {
    let files = match drop_payload(paths) {
        Ok(files) => files,
        Err(error) => {
            tracing::warn!(%error, "could not attach the dropped files");
            return;
        }
    };
    view.evaluate_javascript(
        &attach_script(&files),
        None,
        None,
        None::<&gtk::gio::Cancellable>,
        |result| {
            if let Err(error) = result {
                tracing::warn!(%error, "could not attach the dropped files to the web chat");
            }
        },
    );
}

/// A JSON array of `{name, type, data}` with base64 contents, within `MAX_DROP_BYTES`.
fn drop_payload(paths: &[std::path::PathBuf]) -> anyhow::Result<String> {
    let mut total = 0;
    let mut files = Vec::new();
    for path in paths {
        let meta =
            std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
        ensure!(meta.is_file(), "{} is not a file", path.display());
        total += meta.len();
        ensure!(
            total <= MAX_DROP_BYTES,
            "dropped files are larger than 64 MB"
        );
        let (content_type, _) = gtk::gio::content_type_guess(Some(path), None);
        let mime = gtk::gio::content_type_get_mime_type(&content_type).map_or_else(
            || "application/octet-stream".to_owned(),
            |mime| mime.to_string(),
        );
        files.push(serde_json::json!({
            "name": path.file_name().map_or_else(|| "file".into(), |name| name.to_string_lossy()),
            "type": mime,
            "data": gtk::glib::base64_encode(&std::fs::read(path)?).as_str(),
        }));
    }
    ensure!(!files.is_empty(), "no files were dropped");
    Ok(serde_json::Value::from(files).to_string())
}

/// Hand files to the page's own file input: photos and videos to the media input, the
/// rest to the document input. WhatsApp builds the document input only when its attach menu
/// opens, so without one the files are dropped on the open chat instead.
fn attach_script(files_json: &str) -> String {
    format!(
        r##"(() => {{
  const files = {files_json}.map((f) => new File([Uint8Array.from(atob(f.data), (c) => c.charCodeAt(0))], f.name, {{ type: f.type }}));
  const media = files.every((f) => f.type.startsWith("image/") || f.type.startsWith("video/"));
  const inputs = [...document.querySelectorAll("input[type=file]")];
  const input = media
    ? inputs.find((i) => !i.accept || i.accept.includes("image"))
    : inputs.find((i) => !i.accept || i.accept === "*");
  const data = new DataTransfer();
  files.forEach((f) => data.items.add(f));
  if (input) {{
    input.files = data.files;
    input.dispatchEvent(new Event("change", {{ bubbles: true }}));
    return "input";
  }}
  const chat = document.querySelector("#main");
  if (!chat) {{
    const found = inputs.map((i) => i.accept || "any").join(", ") || "none";
    throw new Error(`no chat is open (file inputs: ${{found}})`);
  }}
  for (const type of ["dragenter", "dragover", "drop"]) {{
    chat.dispatchEvent(new DragEvent(type, {{ bubbles: true, cancelable: true, dataTransfer: data }}));
  }}
  return "drop";
}})();"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Xvfb; run by scripts/check.sh"]
    fn pasted_and_dropped_files_reach_the_right_file_input() -> anyhow::Result<()> {
        use webkit2gtk::LoadEvent;

        ensure!(
            std::env::var_os("LASSO_TEST_XVFB").is_some(),
            "run under scripts/check.sh"
        );
        gtk::init()?;
        let context = gtk::glib::MainContext::default();
        let view = webkit2gtk::WebView::new();
        let load = |html: &str| {
            let loaded = Rc::new(Cell::new(false));
            let ready = loaded.clone();
            let handler =
                view.connect_load_changed(move |_, event| ready.set(event == LoadEvent::Finished));
            view.load_html(html, Some(super::super::super::whatsapp::SITE.url));
            while !loaded.get() {
                context.iteration(true);
            }
            gtk::glib::signal::signal_handler_disconnect(&view, handler);
        };
        let paste = || {
            context.block_on(view.evaluate_javascript_future(
                &paste_script("iVBORw0KGgo="),
                None,
                None,
            ))
        };

        load(
            r#"<input type="file" accept="image/*" onchange="window.pasted = this.files[0].type">"#,
        );
        paste()?;
        context.block_on(view.evaluate_javascript_future(
            "if (window.pasted !== 'image/png') throw new Error('no PNG attached'); true",
            None,
            None,
        ))?;

        let dir = tempfile::tempdir()?;
        let pdf = dir.path().join("report.pdf");
        std::fs::write(&pdf, b"%PDF-1.4")?;
        load(
            r#"<input type="file" accept="image/*" onchange="window.media = 1">
            <input type="file" accept="*" onchange="window.doc = this.files[0].name + ' ' + this.files[0].type">"#,
        );
        let attach = |payload: &str| {
            context.block_on(view.evaluate_javascript_future(&attach_script(payload), None, None))
        };
        let check =
            |script: &str| context.block_on(view.evaluate_javascript_future(script, None, None));
        attach(&drop_payload(std::slice::from_ref(&pdf))?)?;
        check(
            "if (window.media || window.doc !== 'report.pdf application/pdf') throw new Error(String(window.doc)); true",
        )?;

        // WhatsApp has no document input until its attach menu opens: drop on the chat.
        load(
            r#"<input type="file" accept="image/*" onchange="window.media = 1">
            <div id="main" ondrop="window.dropped = event.dataTransfer.files[0].name"></div>"#,
        );
        attach(&drop_payload(&[pdf])?)?;
        check(
            "if (window.media || window.dropped !== 'report.pdf') throw new Error(String(window.dropped)); true",
        )?;
        ensure!(
            drop_payload(&[dir.path().to_owned()]).is_err(),
            "a folder is not a file"
        );

        load(r#"<input type="file" accept="*" hidden><p>No chat is open.</p>"#);
        let error = paste()
            .err()
            .context("a page with no image input must report it")?;
        ensure!(
            error
                .to_string()
                .contains("no chat is open (file inputs: *)"),
            "{error}"
        );
        drop(view);
        while context.iteration(false) {}
        Ok(())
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
}
