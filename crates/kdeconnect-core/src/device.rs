use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt::Display,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{event::CoreEvent, transport::DEFAULT_LISTEN_PORT, trust::TrustStore};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(pub String);

impl std::borrow::Borrow<str> for DeviceId {
    fn borrow(&self) -> &str {
        self.0.as_str()
    }
}

impl Display for DeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryStatus {
    pub level: crate::percent::Percent,
    pub charging: bool,
}

#[derive(Debug, Clone)]
pub enum DeviceState {
    Battery(BatteryStatus),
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
    pub device_type: crate::protocol::DeviceType,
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
            device_type: Default::default(),
            protocol_version: 0,
            certificate: Vec::new(),
        }
    }
}

impl Device {
    /// A device seen on the network. Paired if `trusted_devices` lists it;
    /// the caller has already checked that the certificate matches.
    pub fn new(id: String, name: String, address: SocketAddr, trusted: bool) -> Self {
        Self {
            name,
            device_id: DeviceId(id),
            address,
            pair_state: if trusted {
                PairState::Paired
            } else {
                PairState::NotPaired
            },
            ..Default::default()
        }
    }

    /// Mirror the pair state into `trusted_devices`, the way KDE Connect does.
    fn store_pair_state(&self, trust: &TrustStore, state: PairState) {
        let result = match state {
            PairState::Paired => trust.trust(
                &self.device_id,
                &self.name,
                self.device_type,
                self.protocol_version,
                &self.certificate,
            ),
            PairState::NotPaired => trust.untrust(&self.device_id),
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

/// Devices seen on the network. Owned by the event loop; pair-state changes
/// go through here so the event and the `trusted_devices` write always match.
pub struct DeviceManager {
    devices: HashMap<DeviceId, Device>,
    event_tx: mpsc::UnboundedSender<CoreEvent>,
    trust: TrustStore,
}

impl DeviceManager {
    pub fn new(event_tx: mpsc::UnboundedSender<CoreEvent>, trust: TrustStore) -> Self {
        Self {
            devices: HashMap::new(),
            event_tx,
            trust,
        }
    }

    pub fn add_or_update_device(&mut self, device: Device) {
        info!("updating: {}", device.device_id);
        self.devices.insert(device.device_id.clone(), device);
    }

    pub fn get_device(&self, id: &DeviceId) -> Option<&Device> {
        self.devices.get(id)
    }

    pub fn is_paired(&self, id: &DeviceId) -> bool {
        self.get_device(id)
            .is_some_and(|d| d.pair_state == PairState::Paired)
    }

    pub fn set_paired(&mut self, id: &DeviceId, flag: bool) {
        let Some(device) = self.devices.get_mut(id) else {
            return;
        };
        if flag {
            device.pair_state = PairState::Paired;
            let _ = self
                .event_tx
                .send(CoreEvent::DevicePaired((id.clone(), device.clone())));
        } else {
            device.pair_state = PairState::NotPaired;
            let _ = self
                .event_tx
                .send(CoreEvent::DevicePairCancelled(id.clone()));
        }
        device.store_pair_state(&self.trust, device.pair_state);
    }

    pub fn update_pair_state(&mut self, id: &DeviceId, state: PairState) {
        let Some(device) = self.devices.get_mut(id) else {
            return;
        };
        device.pair_state = state;
        let _ = self
            .event_tx
            .send(CoreEvent::DevicePairStateChanged((id.clone(), state)));
        device.store_pair_state(&self.trust, state);
    }
}
