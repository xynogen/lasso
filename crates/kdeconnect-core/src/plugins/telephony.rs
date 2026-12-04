use serde::{Deserialize, Serialize};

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
