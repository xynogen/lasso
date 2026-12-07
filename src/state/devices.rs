use kdeconnect_core::{
    device::{BatteryStatus, DeviceId},
    event::RemoteCommand,
    trust::TrustedDevice,
};

use super::AppState;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhoneStatus {
    pub battery: Option<BatteryStatus>,
    pub network: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceView {
    pub name: String,
    pub device_type: kdeconnect_core::DeviceType,
    pub paired: bool,
    pub connected: bool,
    pub status: PhoneStatus,
    pub commands: Vec<RemoteCommand>,
}

impl AppState {
    /// Seed with paired devices from `trusted_devices`, shown offline until they connect.
    pub fn with_trusted(trusted: Vec<TrustedDevice>) -> Self {
        let mut state = Self::default();
        for t in trusted {
            state.devices.insert(
                DeviceId(t.id),
                DeviceView {
                    name: t.name,
                    device_type: t.device_type,
                    paired: true,
                    ..Default::default()
                },
            );
        }
        state
    }

    pub fn paired(&self) -> impl Iterator<Item = (&DeviceId, &DeviceView)> {
        let mut list: Vec<_> = self.devices.iter().filter(|(_, d)| d.paired).collect();
        list.sort_by(|(_, a), (_, b)| {
            b.connected
                .cmp(&a.connected)
                .then_with(|| a.name.cmp(&b.name))
        });
        list.into_iter()
    }

    pub fn nearby(&self) -> impl Iterator<Item = (&DeviceId, &DeviceView)> {
        let mut list: Vec<_> = self
            .devices
            .iter()
            .filter(|(_, d)| !d.paired && d.connected)
            .collect();
        list.sort_by(|(_, a), (_, b)| a.name.cmp(&b.name));
        list.into_iter()
    }

    pub fn device_id(&self, id: &str) -> Option<DeviceId> {
        self.devices.get_key_value(id).map(|(id, _)| id.clone())
    }
}
