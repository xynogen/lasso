use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::sync::mpsc;

use crate::{device::DeviceState, event::ConnectionEvent};

fn serialize_threshold<S>(x: &bool, s: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    s.serialize_i32(if *x { 1 } else { 0 })
}

fn deserialize_threshold<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    let buf = i32::deserialize(deserializer)?;

    match buf {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(serde::de::Error::invalid_value(
            serde::de::Unexpected::Signed(buf.into()),
            &"0 or 1",
        )),
    }
}

fn deserialize_charge<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u8, D::Error> {
    let charge = u8::deserialize(deserializer)?;
    if charge <= 100 {
        Ok(charge)
    } else {
        Err(serde::de::Error::invalid_value(
            serde::de::Unexpected::Unsigned(charge.into()),
            &"a battery percentage in 0..=100",
        ))
    }
}

#[derive(Serialize, Deserialize, Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Battery {
    #[serde(rename = "currentCharge", deserialize_with = "deserialize_charge")]
    pub charge: u8,
    #[serde(rename = "isCharging")]
    pub is_charging: bool,
    #[serde(
        rename = "thresholdEvent",
        serialize_with = "serialize_threshold",
        deserialize_with = "deserialize_threshold"
    )]
    pub under_threshold: bool,
}

impl Battery {
    pub async fn received_packet(
        &self,
        device: crate::device::DeviceId,
        event: mpsc::UnboundedSender<ConnectionEvent>,
    ) {
        let _ = event.send(ConnectionEvent::StateUpdated((
            device,
            DeviceState::Battery {
                level: self.charge,
                charging: self.is_charging,
            },
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_battery_packet_round_trips() {
        let body =
            serde_json::json!({ "currentCharge": 15, "isCharging": false, "thresholdEvent": 1 });
        let battery: Battery = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(
            battery,
            Battery {
                charge: 15,
                is_charging: false,
                under_threshold: true
            }
        );
        assert_eq!(serde_json::to_value(battery).unwrap(), body);
    }

    #[test]
    fn out_of_range_values_are_rejected() {
        let threshold =
            serde_json::json!({ "currentCharge": 50, "isCharging": true, "thresholdEvent": 2 });
        assert!(serde_json::from_value::<Battery>(threshold).is_err());
        for (charge, valid) in [
            (-1, false),
            (0, true),
            (100, true),
            (101, false),
            (300, false),
        ] {
            let body = serde_json::json!({ "currentCharge": charge, "isCharging": true, "thresholdEvent": 0 });
            assert_eq!(
                serde_json::from_value::<Battery>(body).is_ok(),
                valid,
                "{charge}"
            );
        }
    }
}
