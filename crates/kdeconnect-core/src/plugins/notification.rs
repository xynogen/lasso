use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::event::ConnectionEvent;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Notification {
    pub id: Option<String>,
    pub title: Option<String>,
    pub text: Option<String>,
    pub ticker: Option<String>,
    #[serde(rename = "appName")]
    pub app_name: Option<String>,
    #[serde(rename = "isClearable")]
    pub is_clearable: Option<bool>,
    /// The phone removed this notification.
    #[serde(rename = "isCancel")]
    pub is_cancel: Option<bool>,
    pub silent: Option<bool>,
    #[serde(rename = "requestReplyId")]
    pub request_reply_id: Option<String>,
    /// Milliseconds since the Unix epoch, as a string.
    pub time: Option<String>,
    pub actions: Option<Vec<String>>,
    #[serde(rename = "payloadHash")]
    pub payload_hash: Option<String>,
}

impl Notification {
    pub async fn received_packet(
        &self,
        device: &crate::device::Device,
        conn_tx: mpsc::UnboundedSender<ConnectionEvent>,
    ) {
        let _ = conn_tx.send(ConnectionEvent::Notification((
            device.device_id.clone(),
            self.clone(),
        )));

        // Desktop popup for new, non-silent notifications only.
        if self.is_cancel == Some(true) || self.silent == Some(true) {
            return;
        }
        let app_name = self.app_name.clone().unwrap_or_default();
        let Some(title) = self.title.clone() else {
            return;
        };
        let text = self.text.clone().unwrap_or_default();
        let _ = tokio::task::spawn_blocking(move || {
            let mut notify = notify_rust::Notification::new();
            notify.appname(&app_name);
            notify.summary(&title);
            notify.body(&text);
            if let Err(e) = notify.show() {
                tracing::warn!("[notification] cannot show: {e}");
            }
        })
        .await;
    }
}
