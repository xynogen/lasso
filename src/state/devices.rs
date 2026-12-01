use kdeconnect_core::{device::DeviceId, event::RemoteCommand, trust::TrustedDevice};

use super::AppState;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub device_type: String,
    pub paired: bool,
    pub connected: bool,
    /// Percent, `None` until the phone reports it.
    pub battery: Option<u8>,
    pub charging: bool,
    pub network: String,
    pub commands: Vec<RemoteCommand>,
}

impl AppState {
    /// Seed with paired devices from `trusted_devices`, shown offline until they connect.
    pub fn with_trusted(trusted: Vec<TrustedDevice>) -> Self {
        let mut state = Self::default();
        for t in trusted {
            state.devices.insert(
                t.id.clone(),
                DeviceView {
                    id: t.id,
                    name: t.name,
                    device_type: t.device_type,
                    paired: true,
                    ..Default::default()
                },
            );
        }
        state
    }

    pub fn paired(&self) -> impl Iterator<Item = &DeviceView> {
        let mut list: Vec<_> = self.devices.values().filter(|d| d.paired).collect();
        list.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then_with(|| a.name.cmp(&b.name))
        });
        list.into_iter()
    }

    pub fn nearby(&self) -> impl Iterator<Item = &DeviceView> {
        let mut list: Vec<_> = self
            .devices
            .values()
            .filter(|d| !d.paired && d.connected)
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list.into_iter()
    }

    pub fn device_id(&self, id: &str) -> Option<DeviceId> {
        self.devices
            .contains_key(id)
            .then(|| DeviceId(id.to_owned()))
    }
}
