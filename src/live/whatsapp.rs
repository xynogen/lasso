//! WhatsApp Web configuration and its Slint tab adapter.

use crate::{state::WHATSAPP_WEB_NOTICE, ui::MainWindow};

#[cfg(target_os = "linux")]
use super::web_chat::{Chat, Panel, Site};

const URL: &str = "https://web.whatsapp.com/";

#[cfg(target_os = "linux")]
pub(super) const SITE: Site = Site {
    app_name: "WhatsApp",
    page_name: "WhatsApp Web",
    url: URL,
    profile: "whatsapp",
    worker_arg: "--whatsapp-worker",
    notice_prefix: WHATSAPP_WEB_NOTICE,
    notification_script: NOTIFICATION_BRIDGE,
    attachments: true,
};

#[cfg(target_os = "linux")]
pub(super) const CHAT: Chat = Chat {
    site: SITE,
    enable: MainWindow::set_whatsapp_enabled,
    panel: |ui| {
        Panel::new(
            ui,
            [
                ui.get_whatsapp_x(),
                ui.get_whatsapp_y(),
                ui.get_whatsapp_width(),
                ui.get_whatsapp_height(),
            ],
            ui.get_whatsapp_visible(),
            ui.get_whatsapp_dark(),
            [
                ui.get_whatsapp_toast_x(),
                ui.get_whatsapp_toast_y(),
                ui.get_whatsapp_toast_width(),
                ui.get_whatsapp_toast_height(),
            ],
        )
    },
    set_error: MainWindow::set_whatsapp_error,
};

#[cfg(target_os = "linux")]
pub(super) fn prepare() -> anyhow::Result<bool> {
    use slint::winit_030::winit::{event_loop::EventLoop, platform::x11::EventLoopBuilderExtX11};

    if let Some(arg) = std::env::args_os().nth(1)
        && super::web_chat::run_web_chat_worker(&arg)?
    {
        return Ok(true);
    }
    if std::env::var_os("LASSO_SNAPSHOT").is_none() && has_display() {
        let mut builder = EventLoop::with_user_event();
        builder.with_x11();
        // XWayland composites the WebKit child over an opaque Slint window.
        slint::BackendSelector::new()
            .with_winit_event_loop_builder(builder)
            .with_winit_window_attributes_hook(|attrs| attrs.with_transparent(false))
            .select()?;
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
fn has_display() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty())
}

#[cfg(target_os = "linux")]
pub(super) fn bind(ui: &MainWindow) -> Vec<slint::Timer> {
    if !has_display() {
        return Vec::new();
    }
    super::web_chat::bind_web_chats(ui, super::panel_notification_sink(ui))
}

/// Longest title or text kept from one web notification.
pub(super) const MAX_NOTICE_CHARS: usize = 4000;

pub(super) fn page_notice(message: &str) -> Option<(String, String)> {
    #[derive(serde::Deserialize)]
    struct PageNotice {
        title: String,
        text: String,
    }
    if message.len() > 64 * 1024 {
        return None;
    }
    let notice: PageNotice = serde_json::from_str(message).ok()?;
    let trim = |value: String| value.chars().take(MAX_NOTICE_CHARS).collect::<String>();
    let (title, text) = (trim(notice.title), trim(notice.text));
    (!(title.is_empty() && text.is_empty())).then_some((title, text))
}

// Navigation rules for an embedded chat page, shared by the Linux and Windows hosts.
// `origin` is an HTTPS origin ending in '/', so a lookalike host or userinfo cannot match.

pub(super) fn in_origin(origin: &str, url: &str) -> bool {
    url.starts_with(origin)
}

/// A blob the page made itself (PDF preview, attachment). It keeps the page's origin.
pub(super) fn own_blob(origin: &str, url: &str) -> bool {
    url.strip_prefix("blob:")
        .is_some_and(|url| in_origin(origin, url))
}

/// A plain http(s) link to another site, which opens in the default browser.
pub(super) fn external_link(origin: &str, url: &str) -> bool {
    !in_origin(origin, url)
        && url.parse::<wry::http::Uri>().is_ok_and(|uri| {
            matches!(uri.scheme_str(), Some("http" | "https"))
                && uri
                    .authority()
                    .is_some_and(|a| !a.host().is_empty() && !a.as_str().contains('@'))
        })
}

#[cfg(windows)]
#[path = "whatsapp/windows.rs"]
mod windows;
#[cfg(windows)]
pub(super) use windows::bind;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_rules_keep_the_page_on_its_origin() {
        let origin = URL;
        assert!(in_origin(origin, URL));
        assert!(in_origin(origin, "https://web.whatsapp.com/?test"));
        assert!(own_blob(origin, "blob:https://web.whatsapp.com/2f9c-4b1e"));
        assert!(external_link(origin, "https://nlnet.nl/project/"));
        assert!(external_link(origin, "http://example.org/"));
        for url in [
            "http://web.whatsapp.com/",
            "https://web.whatsapp.com.evil.test/",
            "https://web.whatsapp.com@evil.test/",
        ] {
            assert!(!in_origin(origin, url), "{url}");
        }
        for url in [
            "blob:https://evil.test/x",
            "blob:https://web.whatsapp.com.evil.test/x",
            "https://web.whatsapp.com/report.pdf",
            "data:application/pdf;base64,AAAA",
        ] {
            assert!(!own_blob(origin, url), "{url}");
        }
        for url in [
            URL,
            "file:///tmp/test",
            "javascript:alert(1)",
            "blob:https://web.whatsapp.com/id",
            "https://user@host.test/",
            "https://web.whatsapp.com@evil.test/",
            "https:///missing",
            "about:blank",
        ] {
            assert!(!external_link(origin, url), "{url}");
        }
    }
}
