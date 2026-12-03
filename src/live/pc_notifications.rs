//! Notifications from this computer's own apps, shown in the Notifications panel next to the
//! phone's. The OS side is `platform::Notices`; this file has no OS code.
//!
//! Lasso's own toasts, including the phone's notifications it shows, are skipped.

use crate::platform::{Notices, Notify};
use kdeconnect_core::plugins::notification::Notification;

use super::NotificationSink;

/// Name shown for these in the panel, so they group apart from the phone's apps.
const SOURCE: &str = "This computer";

/// True for Lasso's own toasts.
fn is_lasso(app_name: &str) -> bool {
    app_name.eq_ignore_ascii_case("lasso")
}

/// The panel row for a call, or `None` when it is Lasso's own or has nothing to show.
pub(super) fn to_notification(n: &Notify, now_ms: i64) -> Option<Notification> {
    if is_lasso(&n.app_name) || (n.summary.is_empty() && n.body.is_empty()) {
        return None;
    }
    let app = if n.app_name.is_empty() {
        SOURCE
    } else {
        n.app_name.as_str()
    };
    // An app that updates a toast keeps its id, so the row is replaced instead of added.
    let id = if n.replaces_id == 0 {
        format!("pc-{}", n.serial)
    } else {
        format!("pc-{}", n.replaces_id)
    };
    Some(Notification {
        id: Some(id),
        title: Some(if n.summary.is_empty() {
            app.to_owned()
        } else {
            n.summary.clone()
        }),
        text: Some(n.body.clone()),
        app_name: Some(app.to_owned()),
        is_clearable: Some(true),
        time: Some(now_ms.to_string()),
        ..Notification::default()
    })
}

/// Forward desktop notifications to the consumer, except Lasso's own.
pub(super) fn start(notices: &dyn Notices, publish: NotificationSink) {
    notices.watch(Box::new(move |notify| {
        let Some(notification) = to_notification(&notify, crate::state::now_ms()) else {
            return true;
        };
        publish(notification)
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(app: &str, replaces: u32, summary: &str, body: &str) -> Notify {
        Notify {
            app_name: app.into(),
            replaces_id: replaces,
            serial: 7,
            summary: summary.into(),
            body: body.into(),
        }
    }

    #[test]
    fn the_desktop_producer_uses_the_supplied_consumer() {
        struct Desktop;
        impl Notices for Desktop {
            fn watch(&self, receive: Box<dyn Fn(Notify) -> bool + Send>) {
                assert!(receive(call("Lasso", 0, "Skip this toast", "")));
                assert!(!receive(call("Firefox", 0, "Download done", "a.zip")));
            }
        }

        let (send, received) = std::sync::mpsc::channel();
        start(
            &Desktop,
            std::sync::Arc::new(move |notice| {
                send.send(notice).unwrap();
                false
            }),
        );
        let notice = received.try_recv().unwrap();
        assert_eq!(notice.app_name.as_deref(), Some("Firefox"));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn lasso_is_filtered_out_whatever_its_case() {
        for app in ["Lasso", "lasso", "LASSO"] {
            assert_eq!(to_notification(&call(app, 0, "Hi", "x"), 0), None);
        }
        assert!(to_notification(&call("Firefox", 0, "Hi", "x"), 0).is_some());
        // Only the exact name: an app that merely contains it is kept.
        assert!(to_notification(&call("lasso-tool", 0, "Hi", "x"), 0).is_some());
    }

    #[test]
    fn a_call_becomes_a_clearable_row() {
        let n = to_notification(&call("Firefox", 0, "Download done", "a.zip"), 1000);
        let n = n.unwrap_or_default();
        assert_eq!(n.id.as_deref(), Some("pc-7"));
        assert_eq!(n.title.as_deref(), Some("Download done"));
        assert_eq!(n.text.as_deref(), Some("a.zip"));
        assert_eq!(n.app_name.as_deref(), Some("Firefox"));
        assert_eq!(n.is_clearable, Some(true));
        assert_eq!(n.time.as_deref(), Some("1000"));
    }

    #[test]
    fn an_updated_toast_keeps_its_id_and_an_empty_one_is_skipped() {
        let a = to_notification(&call("Spotify", 42, "Song", ""), 0).unwrap_or_default();
        let b = to_notification(&call("Spotify", 42, "Next song", ""), 0).unwrap_or_default();
        assert_eq!(a.id, b.id);
        assert_eq!(to_notification(&call("Spotify", 0, "", ""), 0), None);
        let no_app = to_notification(&call("", 0, "Hello", ""), 0).unwrap_or_default();
        assert_eq!(no_app.app_name.as_deref(), Some("This computer"));
    }
}
