//! `~/.config/kdeconnect/trusted_devices`, KDE Connect's list of paired
//! devices. Same groups and keys as KDE Connect: `[<device id>]` with
//! `certificate`, `name`, `type`, `protocolVersion`.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock, RwLockReadGuard},
};

use rustls::pki_types::{CertificateDer, pem::PemObject};

use crate::{config, crypto, device::DeviceId, protocol::DeviceType, qsettings::Ini};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedDevice {
    pub id: String,
    pub name: String,
    pub device_type: DeviceType,
}

/// `trusted_devices`, kept in memory so the handshake and discovery never read
/// the file. Every change goes to the file first (read-modify-write, so groups
/// written by KDE Connect stay as they are), then the cache reloads from it.
/// Clones share one cache.
#[derive(Clone)]
pub struct TrustStore(Arc<RwLock<Cache>>);

struct Cache {
    path: PathBuf,
    devices: Vec<Entry>,
}

struct Entry {
    device: TrustedDevice,
    /// `None` when the group has no certificate or an unreadable one: not trusted.
    certificate: Option<CertificateDer<'static>>,
}

impl TrustStore {
    /// The store in KDE Connect's config directory.
    pub fn open() -> anyhow::Result<Self> {
        Self::load(config::base_dir()?.join("trusted_devices"))
    }

    pub fn load(path: PathBuf) -> anyhow::Result<Self> {
        let devices = read_entries(&path)?;
        Ok(Self(Arc::new(RwLock::new(Cache { path, devices }))))
    }

    /// Every group in the file, in file order, including ones without a usable certificate.
    pub fn list(&self) -> Vec<TrustedDevice> {
        self.cache()
            .devices
            .iter()
            .map(|e| e.device.clone())
            .collect()
    }

    /// The stored certificate of a paired device.
    pub fn certificate(&self, id: &DeviceId) -> Option<CertificateDer<'static>> {
        self.cache()
            .devices
            .iter()
            .find(|e| e.device.id == id.0)
            .and_then(|e| e.certificate.clone())
    }

    pub fn is_trusted(&self, id: &DeviceId) -> bool {
        self.cache()
            .devices
            .iter()
            .any(|e| e.device.id == id.0 && e.certificate.is_some())
    }

    pub fn trust(
        &self,
        id: &DeviceId,
        name: &str,
        device_type: DeviceType,
        protocol_version: usize,
        cert_der: &[u8],
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!cert_der.is_empty(), "no certificate for {id}");
        self.update(|ini| {
            ini.set(&id.0, "certificate", &crypto::to_pem(cert_der));
            ini.set(&id.0, "name", name);
            ini.set(&id.0, "protocolVersion", &protocol_version.to_string());
            ini.set(&id.0, "type", &device_type.to_string());
            true
        })
    }

    /// Refresh name, type and protocol version of a paired device, as KDE Connect
    /// does on reconnect. Writes only when something changed.
    pub fn update_info(
        &self,
        id: &DeviceId,
        name: &str,
        device_type: DeviceType,
        protocol_version: usize,
    ) -> anyhow::Result<()> {
        let version = protocol_version.to_string();
        let kind = device_type.to_string();
        let wanted = [
            ("name", name),
            ("protocolVersion", version.as_str()),
            ("type", kind.as_str()),
        ];
        self.update(|ini| {
            // A peer with an unrecognized type must not erase an existing type string.
            let wanted = if device_type == DeviceType::Unknown {
                &wanted[..2]
            } else {
                &wanted[..]
            };
            let known = ini.groups().contains(&id.0);
            if !known
                || wanted
                    .iter()
                    .all(|(k, v)| ini.get(&id.0, k).as_deref() == Some(*v))
            {
                return false;
            }
            for (k, v) in wanted {
                ini.set(&id.0, k, v);
            }
            true
        })
    }

    pub fn untrust(&self, id: &DeviceId) -> anyhow::Result<()> {
        self.update(|ini| ini.remove_group(&id.0))
    }

    /// Edit the file under the write lock; `edit` returns whether it changed anything.
    fn update(&self, edit: impl FnOnce(&mut Ini) -> bool) -> anyhow::Result<()> {
        let mut cache = self.0.write().unwrap_or_else(PoisonError::into_inner);
        let mut ini = Ini::read(&cache.path)?;
        if edit(&mut ini) {
            ini.write()?;
        }
        cache.devices = read_entries(&cache.path)?;
        Ok(())
    }

    fn cache(&self) -> RwLockReadGuard<'_, Cache> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }
}

fn read_entries(path: &Path) -> anyhow::Result<Vec<Entry>> {
    let ini = Ini::read(path)?;
    Ok(ini
        .groups()
        .into_iter()
        .map(|id| {
            let certificate = ini.get(&id, "certificate").and_then(|pem| {
                CertificateDer::from_pem_slice(pem.as_bytes())
                    .inspect_err(|e| {
                        tracing::warn!("[trust] unreadable certificate for {id}, not trusted: {e}");
                    })
                    .ok()
            });
            Entry {
                device: TrustedDevice {
                    name: ini.get(&id, "name").unwrap_or_else(|| "unnamed".to_owned()),
                    device_type: ini.get(&id, "type").map_or(DeviceType::Unknown, |value| {
                        use serde::{
                            Deserialize,
                            de::value::{Error, StrDeserializer},
                        };
                        DeviceType::deserialize(StrDeserializer::<Error>::new(&value))
                            .unwrap_or_default()
                    }),
                    id,
                },
                certificate,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DER: &[u8] = &[0x30, 0x03, 0x02, 0x01, 0x01];

    fn id(s: &str) -> DeviceId {
        DeviceId(s.into())
    }

    #[test]
    fn pair_update_unpair_round_trip_keeps_other_devices() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_devices");
        std::fs::write(&path, "[keep]\nname=Laptop\ntype=laptop\n").unwrap();
        let store = TrustStore::load(path.clone()).unwrap();

        store
            .trust(&id("abc"), "Pixel 9", DeviceType::Phone, 8, DER)
            .unwrap();
        assert_eq!(store.certificate(&id("abc")).as_deref(), Some(DER));
        assert!(store.is_trusted(&id("abc")));
        assert!(
            !store.is_trusted(&id("keep")),
            "no certificate, not trusted"
        );
        assert_eq!(store.certificate(&id("missing")), None);

        let before = std::fs::read_to_string(&path).unwrap();
        store
            .update_info(&id("abc"), "Pixel 9", DeviceType::Phone, 8)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "no-op update must not rewrite"
        );
        store
            .update_info(&id("abc"), "Pixel 10", DeviceType::Phone, 8)
            .unwrap();
        store
            .update_info(&id("nobody"), "X", DeviceType::Phone, 8)
            .unwrap();

        let devices = store.list();
        assert_eq!(devices.len(), 2);
        assert_eq!(
            devices[1],
            TrustedDevice {
                id: "abc".into(),
                name: "Pixel 10".into(),
                device_type: DeviceType::Phone,
            }
        );

        store.untrust(&id("abc")).unwrap();
        assert!(!store.is_trusted(&id("abc")));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[keep]\nname=Laptop\ntype=laptop\n"
        );
    }

    #[test]
    fn unreadable_certificate_is_listed_but_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_devices");
        std::fs::write(
            &path,
            "[bad]\ncertificate=not a pem\nname=Old\ntype=phone\n",
        )
        .unwrap();
        let store = TrustStore::load(path).unwrap();
        assert!(!store.is_trusted(&id("bad")));
        assert_eq!(store.list().len(), 1);
    }

    #[test]
    fn a_write_keeps_groups_added_by_kde_connect_after_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_devices");
        let store = TrustStore::load(path.clone()).unwrap();
        std::fs::write(&path, "[other]\nname=Tablet\ntype=tablet\n").unwrap();

        store
            .trust(&id("abc"), "Pixel", DeviceType::Phone, 8, DER)
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("[other]\nname=Tablet\n"), "{text}");
        assert_eq!(store.list().len(), 2);
    }

    #[test]
    fn unknown_device_types_do_not_overwrite_the_saved_type() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_devices");
        std::fs::write(&path, "[peer]\nname=Watch\ntype=smartwatch\n").unwrap();
        let store = TrustStore::load(path.clone()).unwrap();
        assert_eq!(store.list()[0].device_type, DeviceType::Unknown);
        let wire: DeviceType = serde_json::from_str(r#""smartwatch""#).unwrap();
        assert_eq!(wire, DeviceType::Unknown);
        store.update_info(&id("peer"), "New name", wire, 8).unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("type=smartwatch")
        );
    }
}
