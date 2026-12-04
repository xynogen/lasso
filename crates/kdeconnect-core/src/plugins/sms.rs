use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::event::ConnectionEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmsMessages {
    pub messages: Vec<SmsMessage>,
    pub version: Option<i32>,
}

fn read_flag<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Flag {
        Boolean(bool),
        Number(i32),
    }
    Ok(match Option::<Flag>::deserialize(deserializer)? {
        Some(Flag::Boolean(value)) => i32::from(value),
        Some(Flag::Number(value)) => value,
        None => 0,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmsMessage {
    #[serde(rename = "_id")]
    pub id: i64,
    #[serde(default)]
    pub addresses: Vec<SmsAddress>,
    #[serde(default)]
    pub attachments: Vec<SmsAttachment>,
    #[serde(default)]
    pub body: String,
    pub date: i64,
    #[serde(rename = "type", default)]
    pub message_type: i32,
    #[serde(default, deserialize_with = "read_flag")]
    pub read: i32,
    pub thread_id: i64,
    #[serde(default)]
    pub sub_id: Option<i32>,
    #[serde(default)]
    pub event: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmsAddress {
    pub address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmsAttachment {
    pub part_id: i64,
    #[serde(default)]
    pub mime_type: String,
    pub encoded_thumbnail: Option<String>,
    pub unique_identifier: Option<String>,
}

impl SmsAttachment {
    /// Decodes the base64 thumbnail preview, if one was sent. Only a
    /// preview — full-resolution attachments need a separate
    /// `request_attachment`/`attachment_file` round trip, not yet
    /// implemented.
    pub fn decode_thumbnail(&self) -> Option<Vec<u8>> {
        use base64::{Engine as _, engine::general_purpose};
        general_purpose::STANDARD
            .decode(self.encoded_thumbnail.as_ref()?)
            .ok()
    }
}

impl SmsMessages {
    pub async fn received_packet(
        &self,
        device_id: crate::device::DeviceId,
        tx: mpsc::UnboundedSender<ConnectionEvent>,
    ) {
        let _ = tx.send(ConnectionEvent::SmsMessages((device_id, self.clone())));
    }
}

/// Outgoing request for the full-resolution file behind one MMS
/// attachment thumbnail. `unique_identifier` doubles as the filename the
/// phone will use in its `attachment_file` response — confirmed against
/// upstream kdeconnect-kde, whose response carries no part_id at all, so
/// that's the only way to correlate the two.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmsRequestAttachment {
    pub part_id: i64,
    pub unique_identifier: String,
}

impl SmsRequestAttachment {
    pub fn into_packet(self) -> crate::protocol::ProtocolPacket {
        crate::protocol::ProtocolPacket::from_body(
            crate::protocol::PacketType::SmsRequestAttachment,
            &self,
        )
    }
}

/// Incoming notice that a full-resolution attachment is ready. The actual
/// bytes arrive over the separate payload-transfer socket described by
/// `PacketPayloadTransferInfo`, not in this packet's body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmsAttachmentFile {
    pub filename: String,
}

impl SmsAttachmentFile {
    /// Downloads the payload into this device's attachment cache
    /// directory and returns the saved path, keyed by filename — same
    /// convention upstream uses.
    pub async fn receive(
        &self,
        device: &crate::device::Device,
        info: &crate::protocol::PacketPayloadTransferInfo,
        data: &std::path::Path,
        client_config: std::sync::Arc<rustls::ClientConfig>,
    ) -> anyhow::Result<std::path::PathBuf> {
        crate::plugins::share::validate_filename(&self.filename)?;
        let cache_dir = data.join(&device.device_id.0).join("attachments");
        tokio::fs::create_dir_all(&cache_dir).await?;
        let dest = cache_dir.join(&self.filename);

        let mut remote_addr = device.address;
        remote_addr.set_port(info.port);

        crate::transport::receive_payload(
            client_config,
            &device.device_id,
            &remote_addr,
            &dest,
            None,
            None,
        )
        .await?;
        Ok(dest)
    }
}

/// Outgoing `kdeconnect.sms.request`: send one text message.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmsSend {
    pub send_sms: bool,
    pub addresses: Vec<SmsAddress>,
    pub message_body: String,
    pub version: u32,
}

impl SmsSend {
    pub fn new(number: &str, text: &str) -> Self {
        Self {
            send_sms: true,
            addresses: vec![SmsAddress {
                address: number.to_owned(),
            }],
            message_body: text.to_owned(),
            version: 2,
        }
    }
}

/// Outgoing `kdeconnect.sms.request_conversation`: one page of a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SmsConversationRequest {
    #[serde(rename = "threadID")]
    pub thread_id: i64,
    /// Only messages dated at or before this, newest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range_start_timestamp: Option<i64>,
    pub number_to_request: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_attachment_path_is_rejected_before_creating_directories() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("untouched");
        let device = crate::device::Device::default();
        let info = crate::protocol::PacketPayloadTransferInfo { port: 1 };
        let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
        let attachment = SmsAttachmentFile {
            filename: "../../outside".into(),
        };
        let result = attachment
            .receive(&device, &info, &data, std::sync::Arc::new(config))
            .await;
        assert_eq!(result.unwrap_err().to_string(), "Invalid shared filename");
        assert!(!data.exists());
    }

    #[test]
    fn sms_batch_accepts_android_read_flags() {
        let body = serde_json::json!({
            "version": 2,
            "messages": [
                { "_id": 1, "date": 1720000000000_i64, "thread_id": 7, "type": 1, "read": true },
                { "_id": 2, "date": 1720000000001_i64, "thread_id": 7, "type": 1, "read": false },
                { "_id": 3, "date": 1720000000002_i64, "thread_id": 8, "type": 1, "read": 1 },
                { "_id": 4, "date": 1720000000003_i64, "thread_id": 8, "type": 1, "read": 0 }
            ]
        });
        let batch: SmsMessages = serde_json::from_value(body).expect("Android SMS packet");
        assert_eq!(
            batch.messages.iter().map(|m| m.read).collect::<Vec<_>>(),
            [1, 0, 1, 0]
        );
        assert_eq!(batch.messages[0].thread_id, 7);
    }
}
