use base64::{Engine as _, engine::general_purpose};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{device::Device, plugins::mpris::CallSignal};

// Pause/resume runs in the MPRIS thread, which owns the player handles; this
// plugin only signals call start and end.

// ---------------------------------------------------------------------------
// Packet types
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TelephonyPacket {
    pub event: Option<String>,
    #[serde(rename = "contactName")]
    pub contact_name: Option<String>,
    #[serde(rename = "phoneNumber")]
    pub phone_number: Option<String>,
    #[serde(rename = "phoneThumbnail")]
    pub phone_thumbnail: Option<String>,
    /// Deprecated — present in old packets only; use the SMS plugin for messages.
    #[serde(rename = "messageBody")]
    pub message_body: Option<String>,
    /// Android sends the string `"true"` (`TelephonyPlugin.java`); a real bool is
    /// accepted too.
    #[serde(rename = "isCancel", default, deserialize_with = "bool_or_string")]
    pub is_cancel: Option<bool>,
}

fn bool_or_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Flag {
        Bool(bool),
        Text(String),
    }
    Ok(match Option::<Flag>::deserialize(d)? {
        None => None,
        Some(Flag::Bool(b)) => Some(b),
        Some(Flag::Text(s)) => Some(s.eq_ignore_ascii_case("true")),
    })
}

impl TelephonyPacket {
    /// Handle an incoming kdeconnect.telephony packet.
    pub async fn received_packet(&self, device: &Device, call: Option<&CallSignal>) {
        let signal = |active: bool| {
            if let Some(call) = call {
                let _ = call.send(active);
            }
        };
        // isCancel=true signals the event is over — resume any paused players.
        if self.is_cancel.unwrap_or(false) {
            info!("[telephony] isCancel received — call ended, resuming players");
            signal(false);
            return;
        }

        let event = match self.event.as_deref() {
            Some(e) => e,
            None => {
                info!("[telephony] packet missing event field, ignoring");
                return;
            }
        };

        // "sms" is deprecated in favour of the SMS plugin.
        if event == "sms" {
            info!("[telephony] sms event (deprecated), ignoring");
            return;
        }

        let caller = self
            .contact_name
            .clone()
            .or_else(|| self.phone_number.clone())
            .unwrap_or_else(|| device.name.clone());

        let (summary, body) = match event {
            "ringing" => (
                format!("📞 Incoming call from {}", caller),
                format!("Device: {}", device.name),
            ),
            "talking" => (
                format!("📞 Call in progress with {}", caller),
                format!("Device: {}", device.name),
            ),
            "missedCall" => (
                format!("📵 Missed call from {}", caller),
                format!("Device: {}", device.name),
            ),
            other => {
                info!("[telephony] unknown event type '{}', ignoring", other);
                return;
            }
        };

        // Pause desktop players before showing the notification.
        // missedCall arrives after the fact so we skip pausing for that.
        if event != "missedCall" {
            signal(true);
        }

        let thumbnail_path = self.phone_thumbnail.as_deref().and_then(|b64| {
            use std::io::Write;
            let bytes = general_purpose::STANDARD.decode(b64).ok()?;
            let mut tmp = tempfile::Builder::new()
                .prefix("kdeconnect-thumb-")
                .suffix(".jpg")
                .tempfile()
                .ok()?;
            tmp.write_all(&bytes).ok()?;
            // Keep the file alive by converting to a path-only handle
            let (_, path) = tmp.keep().ok()?;
            Some(path)
        });

        let _ = tokio::task::spawn_blocking(move || {
            let mut notif = crate::toast();
            notif
                .appname("KDE Connect")
                .summary(&summary)
                .body(&body)
                .timeout(notify_rust::Timeout::Milliseconds(10_000));
            if let Some(path) = thumbnail_path {
                notif.icon(&path.to_string_lossy());
            } else {
                notif.icon("call-start-symbolic");
            }
            notif.show().ok();
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Android's `TelephonyPlugin` re-sends the last event with
    /// `lastPacket.set("isCancel", "true")`: a JSON string, not a bool.
    #[test]
    fn android_call_end_decodes() {
        let end = serde_json::json!({
            "event": "talking",
            "contactName": "Ada",
            "phoneNumber": "+62811",
            "isCancel": "true"
        });
        let packet: TelephonyPacket = serde_json::from_value(end).unwrap();
        assert_eq!(packet.is_cancel, Some(true));

        let cases = [
            (serde_json::json!({ "event": "ringing" }), None),
            (
                serde_json::json!({ "event": "ringing", "isCancel": true }),
                Some(true),
            ),
            (
                serde_json::json!({ "event": "ringing", "isCancel": "false" }),
                Some(false),
            ),
        ];
        for (body, want) in cases {
            let packet: TelephonyPacket = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(packet.is_cancel, want, "{body}");
        }
    }
}
