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
    /// Chat apps: each message with its sender (Android MessagingStyle).
    pub conversation: Option<Vec<ConversationMessage>>,
    #[serde(rename = "groupName")]
    pub group_name: Option<String>,
    #[serde(rename = "payloadHash")]
    pub payload_hash: Option<String>,
    /// Local cache file for the phone's notification icon (sender photo or app icon).
    #[serde(skip)]
    pub icon_path: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ConversationMessage {
    pub sender: String,
    pub content: String,
}

/// Cache file for an icon hash, or `None` if the hash is not plain hex (untrusted input).
pub fn icon_cache_path(device: &crate::device::DeviceId, hash: &str) -> Option<std::path::PathBuf> {
    if hash.is_empty() || hash.len() > 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // ponytail: one file per icon hash, never pruned; add an age-based sweep if the cache grows.
    let dir = dirs::cache_dir()?.join("kdeconnect/notification_icons");
    Some(dir.join(format!("{}_{hash}.png", device.0)))
}

/// Receives the icon payload into `dest` (via a temp file, so a cut transfer leaves nothing).
pub async fn download_icon(
    device: &crate::device::Device,
    info: &crate::protocol::PacketPayloadTransferInfo,
    size: u64,
    dest: &std::path::Path,
) -> anyhow::Result<()> {
    // Android sends PNGs of at most a few hundred KB; refuse anything far larger.
    anyhow::ensure!(
        size <= 4 * 1024 * 1024,
        "notification icon too large: {size} bytes"
    );
    if let Some(dir) = dest.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut addr = device.address;
    addr.set_port(info.port);
    let part = dest.with_extension("part");
    crate::transport::receive_payload(&device.device_id, &addr, &part, Some(size), None).await?;
    tokio::fs::rename(&part, dest).await?;
    Ok(())
}

impl Notification {
    /// `payload`: transfer info and size when the phone sent the icon with this packet.
    pub async fn received_packet(
        &self,
        device: &crate::device::Device,
        payload: Option<(crate::protocol::PacketPayloadTransferInfo, u64)>,
        conn_tx: mpsc::UnboundedSender<ConnectionEvent>,
    ) {
        let icon = self
            .payload_hash
            .as_deref()
            .and_then(|h| icon_cache_path(&device.device_id, h));
        let mut shown = self.clone();
        shown.icon_path = icon
            .as_ref()
            .filter(|p| p.exists())
            .map(|p| p.to_string_lossy().into_owned());
        let _ = conn_tx.send(ConnectionEvent::Notification((
            device.device_id.clone(),
            shown.clone(),
        )));
        // The phone sends each icon once: fetch it and attach it to the row if it still
        // exists. The popup waits for it so it shows the same picture.
        let download = match (icon, payload, shown.icon_path.is_none()) {
            (Some(dest), Some((info, size)), true) => Some((dest, info, size)),
            _ => None,
        };
        let popup = !(self.is_cancel == Some(true) || self.silent == Some(true));
        let device = device.clone();
        tokio::spawn(async move {
            let mut image = shown.icon_path.clone();
            if let Some((dest, info, size)) = download {
                match download_icon(&device, &info, size, &dest).await {
                    Ok(()) => {
                        let path = dest.to_string_lossy().into_owned();
                        let key = shown.id.clone().unwrap_or_default();
                        let _ = conn_tx.send(ConnectionEvent::NotificationIcon((
                            device.device_id.clone(),
                            key,
                            path.clone(),
                        )));
                        image = Some(path);
                    }
                    Err(e) => tracing::warn!("[notification] icon download failed: {e}"),
                }
            }
            if popup {
                shown.popup(image).await;
            }
        });
    }

    /// Desktop popup with the phone's picture; without one the OS shows Lasso's icon.
    async fn popup(&self, image: Option<String>) {
        let app_name = self.app_name.clone().unwrap_or_default();
        let Some(title) = self.title.clone() else {
            return;
        };
        let text = self.text.clone().unwrap_or_default();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(e) = show_popup(&app_name, &title, &text, image.as_deref()) {
                tracing::warn!("[notification] cannot show: {e}");
            }
        })
        .await;
    }
}

/// Windows: the picture replaces the app logo, cropped round like Android.
#[cfg(windows)]
fn show_popup(app: &str, title: &str, text: &str, image: Option<&str>) -> anyhow::Result<()> {
    use tauri_winrt_notification::{IconCrop, Toast};
    let mut toast = Toast::new(crate::windows_app_id())
        .title(title)
        .text1(text)
        .text2(app);
    if let Some(path) = image {
        toast = toast.icon(std::path::Path::new(path), IconCrop::Circular, app);
    }
    toast.show().map_err(|e| anyhow::anyhow!("{e:?}"))
}

#[cfg(not(windows))]
fn show_popup(app: &str, title: &str, text: &str, image: Option<&str>) -> anyhow::Result<()> {
    let mut notify = crate::toast();
    notify.appname(app).summary(title).body(text);
    if let Some(path) = image {
        notify.image_path(path);
    }
    notify.show()?;
    Ok(())
}
