use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use anyhow::Context;
use kdeconnect_core::{
    filetransfer::{TransferDirection, TransferInfo, TransferState},
    plugins::notification::Notification,
};
use slint::{CloseRequestResponse, ComponentHandle, Timer, TimerMode};

use crate::{
    platform::webview::{Browser, Navigation, Viewport},
    state::now_ms,
};

use super::{
    MainWindow, NOTIFICATION_BRIDGE, URL, WHATSAPP_WEB_NOTICE, external_link, in_origin, own_blob,
    page_notice,
};

/// Same rules as the Linux worker (`Site` in `web_chat.rs`): the origin and its own blobs
/// embed, a user click on an http(s) link opens the browser, and pop-ups stay closed.
fn navigation(url: &str, clicked: bool, popup: bool) -> Navigation {
    if own_blob(URL, url) || (in_origin(URL, url) && !popup) {
        Navigation::Embed
    } else if clicked && external_link(URL, url) {
        Navigation::External
    } else {
        Navigation::Block
    }
}

pub(in crate::live) fn bind(ui: &MainWindow) -> Vec<Timer> {
    let browser = Rc::new(RefCell::new(None::<Browser>));
    let loaded = Rc::new(Cell::new(None));
    ui.set_whatsapp_enabled(true);

    let clear_browser = browser.clone();
    let weak = ui.as_weak();
    ui.on_disconnect_whatsapp(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(browser) = clear_browser.try_borrow() else {
            return;
        };
        let Some(browser) = browser.as_ref() else {
            return;
        };
        if ui.get_whatsapp_disconnecting() {
            return;
        }
        ui.set_whatsapp_disconnecting(true);
        let weak = weak.clone();
        if let Err(error) = browser.clear_session(move |ok| {
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if ok {
                    ui.set_whatsapp_reloads(ui.get_whatsapp_reloads().wrapping_add(1));
                } else {
                    ui.set_whatsapp_error("Could not clear the local WhatsApp session.".into());
                }
                ui.set_whatsapp_disconnecting(false);
            });
        }) {
            tracing::warn!(%error, "could not clear WhatsApp session");
            ui.set_whatsapp_error("Could not clear the local WhatsApp session.".into());
            ui.set_whatsapp_disconnecting(false);
        }
    });

    let close_browser = browser.clone();
    let close_loaded = loaded.clone();
    ui.on_close_whatsapp(move || {
        if let Ok(mut browser) = close_browser.try_borrow_mut() {
            browser.take();
            close_loaded.set(None);
        }
    });
    let hide_ui = ui.as_weak();
    ui.window().on_close_requested(move || {
        let Some(ui) = hide_ui.upgrade() else {
            return CloseRequestResponse::HideWindow;
        };
        if ui.get_whatsapp_disconnecting() {
            return CloseRequestResponse::KeepWindowShown;
        }
        // The browser stays loaded in the tray, so WhatsApp notifications keep arriving.
        crate::settings::close_window(&ui)
    });

    let publish = super::super::panel_notification_sink(ui);
    let notices = Rc::new(Cell::new(0_u64));
    let weak = ui.as_weak();
    let load_failed = Rc::new(Cell::new(false));
    let downloads = Rc::new(Cell::new(0_u64));
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut browser) = browser.try_borrow_mut() else { return };
        if load_failed.replace(false) && !ui.get_whatsapp_disconnecting() {
            browser.take();
            loaded.set(None);
            ui.set_whatsapp_error("Could not load WhatsApp Web. Check your connection and try again.".into());
        }
        let bounds = [ui.get_whatsapp_x(), ui.get_whatsapp_y(), ui.get_whatsapp_width(), ui.get_whatsapp_height()];
        let viewport = Viewport {
            bounds: bounds.map(|value| value * ui.window().scale_factor()),
            visible: ui.window().is_visible() && ui.get_whatsapp_visible() && bounds[2] > 0.0 && bounds[3] > 0.0,
            dark: ui.get_whatsapp_dark(),
        };
        let reload = ui.get_whatsapp_reloads();
        let result = (|| -> anyhow::Result<()> {
            if browser.is_none() && viewport.visible {
                let profile = dirs::data_local_dir().context("Missing Local AppData directory")?
                    .join("lasso").join("whatsapp");
                let publish = publish.clone();
                let notices = notices.clone();
                let failed = load_failed.clone();
                let view = Browser::open(ui.window(), profile, NOTIFICATION_BRIDGE, navigation, move |url, message| {
                    if url.starts_with(URL) && let Some((title, text)) = page_notice(message) {
                        let id = notices.get();
                        notices.set(id.wrapping_add(1));
                        publish(Notification {
                            id: Some(format!("{WHATSAPP_WEB_NOTICE}{id}")),
                            app_name: Some("WhatsApp".into()),
                            title: Some(title),
                            text: Some(text),
                            time: Some(now_ms().to_string()),
                            is_clearable: Some(true),
                            ..Default::default()
                        });
                    }
                }, move || {
                    failed.set(true);
                }, {
                    let weak = weak.clone();
                    let downloads = downloads.clone();
                    move |path, ok| {
                        let id = downloads.get();
                        downloads.set(id.wrapping_add(1));
                        let Some(ui) = weak.upgrade() else { return };
                        super::super::show_local_transfer(&ui, attachment(id, path, ok), None);
                    }
                })?;
                view.load(URL)?;
                *browser = Some(view);
            }
            let Some(view) = browser.as_ref() else { return Ok(()) };
            if loaded.get().is_some_and(|previous| previous != reload) {
                view.load(URL)?;
            }
            view.show(viewport)?;
            loaded.set(Some(reload));
            Ok(())
        })();
        if let Err(error) = result {
            browser.take();
            loaded.set(None);
            tracing::warn!(%error, "could not open WhatsApp Web");
            ui.set_whatsapp_error("Could not start WhatsApp Web. Check that Microsoft Edge WebView2 Runtime is installed.".into());
        }
        ui.set_whatsapp_disconnect_available(browser.is_some());
    });
    vec![timer]
}

fn attachment(id: u64, path: Option<std::path::PathBuf>, ok: bool) -> TransferInfo {
    let filename = path
        .as_deref()
        .and_then(|path| path.file_name())
        .map_or_else(
            || "WhatsApp attachment".into(),
            |name| name.to_string_lossy().into_owned(),
        );
    let bytes = path
        .as_deref()
        .and_then(|path| path.metadata().ok())
        .map_or(0, |meta| meta.len());
    TransferInfo {
        transfer_id: format!("{WHATSAPP_WEB_NOTICE}attachment-{}-{id}", now_ms()),
        device_id: String::new(),
        filename,
        direction: TransferDirection::Download,
        bytes_transferred: bytes,
        total_bytes: bytes,
        path: path
            .filter(|_| ok)
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
        phone_source_path: None,
        state: if ok {
            TransferState::Completed
        } else {
            TransferState::Failed("The download did not finish".into())
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_whatsapp_origin_embeds_and_only_clicks_leave() {
        for (url, clicked, popup, expected) in [
            (URL, false, false, Navigation::Embed),
            (URL, true, true, Navigation::Block),
            (
                "https://web.whatsapp.com.evil.test/",
                false,
                false,
                Navigation::Block,
            ),
            (
                "https://web.whatsapp.com@evil.test/",
                true,
                false,
                Navigation::Block,
            ),
            ("https://example.org/", true, true, Navigation::External),
            ("https://example.org/", false, false, Navigation::Block),
            ("file:///C:/secret", true, false, Navigation::Block),
            ("javascript:alert(1)", true, true, Navigation::Block),
            (
                "blob:https://web.whatsapp.com/2f9c",
                true,
                true,
                Navigation::Embed,
            ),
            (
                "blob:https://web.whatsapp.com.evil.test/x",
                true,
                false,
                Navigation::Block,
            ),
            ("blob:https://evil.test/x", false, false, Navigation::Block),
            ("about:blank", false, false, Navigation::Block),
        ] {
            assert!(navigation(url, clicked, popup) == expected, "{url}");
        }
    }
}
