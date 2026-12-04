use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SinkInfo {
    pub name: String,
    pub description: String,
    pub muted: bool,
    pub volume: u32,
    #[serde(rename = "maxVolume")]
    pub max_volume: u32,
    pub enabled: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SystemVolume {
    #[serde(rename = "sinkList")]
    pub sink_list: Vec<SinkInfo>,
}

/// Outgoing per-sink change, the short form of a `kdeconnect.systemvolume` packet.
#[derive(Debug, Clone, Serialize)]
pub struct SinkUpdate<'a> {
    pub name: &'a str,
    pub volume: u32,
    pub muted: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemVolumeRequest {
    #[serde(rename = "requestSinks")]
    pub request_sinks: Option<bool>,
    pub name: Option<String>,
    pub volume: Option<u32>,
    pub muted: Option<bool>,
    pub enabled: Option<bool>,
}
