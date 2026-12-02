use crate::device::DeviceState;
use crate::event::ConnectionEvent;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Display;
use tokio::sync::mpsc;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ConnectivityReport {
    pub signal_strengths: HashMap<String, ConnectivityReportSignal>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ConnectivityReportSignal {
    pub network_type: ConnectivityReportNetworkType,
    pub signal_strength: i32,
}

#[derive(Serialize, Deserialize, Copy, Clone, Debug)]
pub enum ConnectivityReportNetworkType {
    #[serde(rename = "GSM")]
    Gsm,
    #[serde(rename = "CDMA")]
    Cdma,
    #[serde(rename = "iDEN")]
    Iden,
    #[serde(rename = "UMTS")]
    Umts,
    #[serde(rename = "CDMA2000")]
    Cdma2000,
    #[serde(rename = "EDGE")]
    Edge,
    #[serde(rename = "GPRS")]
    Gprs,
    #[serde(rename = "HSPA")]
    Hspa,
    #[serde(rename = "LTE")]
    Lte,
    #[serde(rename = "5G")]
    FiveG,
    #[serde(rename = "Unknown")]
    Unknown,
}

impl Display for ConnectivityReportNetworkType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectivityReportNetworkType::Gsm => write!(f, "GSM"),
            ConnectivityReportNetworkType::Cdma => write!(f, "CDMA"),
            ConnectivityReportNetworkType::Iden => write!(f, "iDEN"),
            ConnectivityReportNetworkType::Umts => write!(f, "UMTS"),
            ConnectivityReportNetworkType::Cdma2000 => write!(f, "CDMA2000"),
            ConnectivityReportNetworkType::Edge => write!(f, "EDGE"),
            ConnectivityReportNetworkType::Gprs => write!(f, "GPRS"),
            ConnectivityReportNetworkType::Hspa => write!(f, "HSPA"),
            ConnectivityReportNetworkType::Lte => write!(f, "LTE"),
            ConnectivityReportNetworkType::FiveG => write!(f, "5G"),
            ConnectivityReportNetworkType::Unknown => write!(f, "Unknown"),
        }
    }
}

impl ConnectivityReport {
    pub async fn received_packet(
        &self,
        device: crate::device::DeviceId,
        event: mpsc::UnboundedSender<ConnectionEvent>,
    ) {
        for v in self.signal_strengths.values() {
            let _ = event.send(ConnectionEvent::StateUpdated((
                device.clone(),
                DeviceState::Connectivity((v.network_type.to_string(), v.signal_strength)),
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn each_sim_reports_its_network() {
        let body = serde_json::json!({ "signalStrengths": {
            "6": { "networkType": "LTE", "signalStrength": 3 },
            "7": { "networkType": "5G", "signalStrength": 4 }
        }});
        let report: ConnectivityReport = serde_json::from_value(body).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        report
            .received_packet(crate::device::DeviceId("p".into()), tx)
            .await;
        let mut seen = Vec::new();
        while let Ok(ConnectionEvent::StateUpdated((_, DeviceState::Connectivity(n)))) =
            rx.try_recv()
        {
            seen.push(n);
        }
        seen.sort();
        assert_eq!(seen, [("5G".to_owned(), 4), ("LTE".to_owned(), 3)]);
    }

    #[test]
    fn display_matches_the_wire_name() {
        for name in [
            "GSM", "CDMA", "iDEN", "UMTS", "CDMA2000", "EDGE", "GPRS", "HSPA", "LTE", "5G",
            "Unknown",
        ] {
            let parsed: ConnectivityReportNetworkType =
                serde_json::from_value(serde_json::json!(name)).unwrap();
            assert_eq!(parsed.to_string(), name);
        }
    }
}
