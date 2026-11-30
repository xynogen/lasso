use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt::Display,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
};
use tokio::sync::{
    RwLock,
    mpsc::{self},
};
use tracing::{info, warn};

use crate::{event::CoreEvent, transport::DEFAULT_LISTEN_PORT, trust};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct DeviceId(pub String);

impl Display for DeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone)]
pub enum DeviceState {
    Battery { level: u8, charging: bool },
    Connectivity((String, i32)),
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum PairState {
    #[default]
    NotPaired,
    Requesting,
    Requested,
    Paired,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Device {
    pub name: String,
    pub device_id: DeviceId,
    pub address: SocketAddr,
    pub pair_state: PairState,
    /// From the peer's identity packet, e.g. "phone".
    pub device_type: String,
    pub protocol_version: usize,
    /// Peer certificate (DER) from the current TLS connection.
    #[serde(skip)]
    pub certificate: Vec<u8>,
}

impl Default for Device {
    fn default() -> Self {
        Self {
            name: String::new(),
            device_id: DeviceId(String::new()),
            address: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, DEFAULT_LISTEN_PORT)),
            pair_state: PairState::default(),
            device_type: "unknown".to_owned(),
            protocol_version: 0,
            certificate: Vec::new(),
        }
    }
}

impl Device {
    /// A device seen on the network. Paired if `trusted_devices` lists it;
    /// the caller has already checked that the certificate matches.
    pub fn new(id: String, name: String, address: SocketAddr) -> Self {
        let pair_state = if trust::is_trusted(&id) {
            PairState::Paired
        } else {
            PairState::NotPaired
        };
        Self {
            name,
            device_id: DeviceId(id),
            address,
            pair_state,
            ..Default::default()
        }
    }

    /// Mirror the pair state into `trusted_devices`, the way KDE Connect does.
    pub async fn update_pair_state(&self, state: PairState) {
        let result = match state {
            PairState::Paired => trust::add(
                &self.device_id.0,
                &self.name,
                &self.device_type,
                self.protocol_version,
                &self.certificate,
            ),
            PairState::NotPaired => trust::remove(&self.device_id.0),
            PairState::Requesting | PairState::Requested => Ok(()),
        };
        if let Err(e) = result {
            warn!(
                "[device] cannot update trusted_devices for {}: {e:#}",
                self.device_id
            );
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeviceManager {
    devices: Arc<RwLock<HashMap<DeviceId, Device>>>,
    event_tx: mpsc::UnboundedSender<CoreEvent>,
}

impl DeviceManager {
    pub fn new(event_tx: mpsc::UnboundedSender<CoreEvent>) -> Self {
        Self {
            devices: Default::default(),
            event_tx,
        }
    }

    pub async fn add_or_update_device(&self, device_id: DeviceId, device: Device) {
        info!("updating: {}", device_id);
        let mut guard = self.devices.write().await;
        guard.entry(device_id).insert_entry(device.clone());
    }

    pub async fn get_device(&self, id: &DeviceId) -> Option<Device> {
        let guard = self.devices.read().await;
        guard.get(id).cloned()
    }

    pub async fn get_devices(&self) -> Vec<Device> {
        let guard = self.devices.read().await;
        guard.values().cloned().collect()
    }

    pub async fn set_paired(&self, id: &DeviceId, flag: bool) {
        let mut guard = self.devices.write().await;

        if let Some(device) = guard.get_mut(id) {
            if flag {
                device.pair_state = PairState::Paired;
                let _ = self.event_tx.send(CoreEvent::DevicePaired((
                    device.device_id.clone(),
                    device.clone(),
                )));
                let _ = device.update_pair_state(PairState::Paired).await;
            } else {
                device.pair_state = PairState::NotPaired;
                let _ = self
                    .event_tx
                    .send(CoreEvent::DevicePairCancelled(device.device_id.clone()));
                let _ = device.update_pair_state(PairState::NotPaired).await;
            }
        }
    }

    pub async fn update_pair_state(&self, id: &DeviceId, state: PairState) {
        let mut guard = self.devices.write().await;

        if let Some(device) = guard.get_mut(id) {
            device.pair_state = state;
            let _ = self
                .event_tx
                .send(CoreEvent::DevicePairStateChanged((id.clone(), state)));
            let _ = device.update_pair_state(state).await;
        }
    }
}
