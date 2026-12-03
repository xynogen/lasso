//! WhatsApp Web configuration and its Slint tab adapter.

use crate::{state::WHATSAPP_WEB_NOTICE, ui::MainWindow};

use super::web_chat::{Chat, Panel, Site};

pub(super) const SITE: Site = Site {
    app_name: "WhatsApp",
    page_name: "WhatsApp Web",
    url: "https://web.whatsapp.com/",
    profile: "whatsapp",
    worker_arg: "--whatsapp-worker",
    notice_prefix: WHATSAPP_WEB_NOTICE,
    notification_script: NOTIFICATION_BRIDGE,
    attachments: true,
};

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
