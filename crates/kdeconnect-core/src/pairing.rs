use tracing::{debug, info};

use crate::device::{DeviceId, DeviceManager, PairState};

/// The phone sent `pair: true`. Returns `true` when it is a new request the
/// user must answer (state becomes `Requested`); the caller asks the UI and
/// never blocks here. `pair: false` is handled by the caller.
pub fn handle_pair_request(devices: &mut DeviceManager, id: &DeviceId) -> bool {
    let Some(device) = devices.get_device(id) else {
        return false;
    };
    match device.pair_state {
        // We asked, and the phone accepted.
        PairState::Requesting => {
            info!("Pairing accepted by {}", device.name);
            devices.set_paired(id, true);
            false
        }
        PairState::Paired => {
            debug!("Already paired with {}", device.name);
            false
        }
        PairState::NotPaired | PairState::Requested => {
            info!(
                "Pair request received from {} — awaiting user decision",
                device.name
            );
            devices.update_pair_state(id, PairState::Requested);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{device::Device, event::CoreEvent, trust::TrustStore};

    fn manager(
        state: PairState,
    ) -> (
        DeviceManager,
        DeviceId,
        tokio::sync::mpsc::UnboundedReceiver<CoreEvent>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let trust = TrustStore::load(dir.path().join("trusted_devices")).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut devices = DeviceManager::new(tx, trust);
        let mut device = Device::new(
            "phone".into(),
            "Pixel".into(),
            ([127, 0, 0, 1], 1716).into(),
            false,
        );
        device.pair_state = state;
        devices.add_or_update_device(device);
        (devices, DeviceId("phone".into()), rx, dir)
    }

    #[test]
    fn a_new_request_waits_for_the_user() {
        for start in [PairState::NotPaired, PairState::Requested] {
            let (mut devices, id, mut rx, _dir) = manager(start);
            assert!(handle_pair_request(&mut devices, &id), "{start:?}");
            assert_eq!(
                devices.get_device(&id).unwrap().pair_state,
                PairState::Requested
            );
            assert!(matches!(
                rx.try_recv(),
                Ok(CoreEvent::DevicePairStateChanged((_, PairState::Requested)))
            ));
        }
    }

    #[test]
    fn our_request_accepted_pairs_without_asking() {
        let (mut devices, id, mut rx, _dir) = manager(PairState::Requesting);
        assert!(!handle_pair_request(&mut devices, &id));
        assert!(devices.is_paired(&id));
        assert!(matches!(rx.try_recv(), Ok(CoreEvent::DevicePaired(_))));
    }

    #[test]
    fn already_paired_or_unknown_is_a_no_op() {
        let (mut devices, id, mut rx, _dir) = manager(PairState::Paired);
        assert!(!handle_pair_request(&mut devices, &id));
        assert!(rx.try_recv().is_err(), "no event");
        assert!(!handle_pair_request(
            &mut devices,
            &DeviceId("nobody".into())
        ));
    }
}
