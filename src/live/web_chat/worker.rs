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
use serde::Deserialize;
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
    CHATS, Panel, Site, WorkerEvent, downloads, lock_profile, profile_path, read_frame, write_frame,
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
        let mut web: Option<WebView> = None;
        let mut size = PRELOAD_SIZE;
        let mut placed = None;
        let mut reloads = 0;
        while layouts.changed().await.is_ok() {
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
                .is_some_and(|current| site.allows(&current) || attachment_blob(site, &current));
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
            } else if clicked && attachment_blob(site, &uri) {
                decision.download();
                return true;
            } else if kind == PolicyDecisionType::NavigationAction
                && from_chat
                && (site.allows(&uri) || attachment_blob(site, &uri))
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
        if attachment_blob(site, &uri) {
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

/// A blob the page made itself. It keeps the page's origin and never leaves it.
fn attachment_blob(site: Site, uri: &str) -> bool {
    site.attachments
        && uri
            .strip_prefix("blob:")
            .is_some_and(|origin| site.allows(origin))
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
fn paste_image(view: &webkit2gtk::WebView) -> bool {
    let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
    if clipboard.wait_is_text_available() || !clipboard.wait_is_image_available() {
        return false;
    }
    let png = match clipboard
        .wait_for_image()
        .map(|image| image.save_to_bufferv("png", &[]))
    {
        Some(Ok(png)) => png,
        Some(Err(error)) => {
            tracing::warn!(%error, "could not encode the pasted image");
            return false;
        }
        None => return false,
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
    format!(
        r#"(() => {{
  const bytes = Uint8Array.from(atob("{png_base64}"), (c) => c.charCodeAt(0));
  const input = [...document.querySelectorAll("input[type=file]")].find((input) => !input.accept || input.accept.includes("image"));
  if (!input) return;
  const data = new DataTransfer();
  data.items.add(new File([bytes], "image.png", {{ type: "image/png" }}));
  input.files = data.files;
  input.dispatchEvent(new Event("change", {{ bubbles: true }}));
}})();"#
    )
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
        let site = super::super::super::whatsapp::SITE;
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
    fn only_whatsapp_attachment_blobs_preview_in_the_tab() {
        let site = super::super::super::whatsapp::SITE;
        let preview = |uri: &str| attachment_blob(site, uri);
        assert!(preview("blob:https://web.whatsapp.com/2f9c-4b1e"));
        for uri in [
            "blob:https://evil.test/2f9c-4b1e",
            "https://web.whatsapp.com/report.pdf",
            "blob:https://web.whatsapp.com.evil.test/x",
            "data:application/pdf;base64,AAAA",
        ] {
            assert!(!preview(uri), "{uri}");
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
