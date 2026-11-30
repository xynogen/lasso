//! `~/.config/kdeconnect/trusted_devices`, KDE Connect's list of paired
//! devices. Same groups and keys as KDE Connect: `[<device id>]` with
//! `certificate`, `name`, `type`, `protocolVersion`.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use rustls::pki_types::{CertificateDer, pem::PemObject};

use crate::{config, crypto, qsettings::Ini};

/// Serialises read-modify-write within this process.
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedDevice {
    pub id: String,
    pub name: String,
    pub device_type: String,
}

fn file() -> anyhow::Result<PathBuf> {
    Ok(config::base_dir()?.join("trusted_devices"))
}

pub fn list() -> anyhow::Result<Vec<TrustedDevice>> {
    list_in(&file()?)
}

/// The stored certificate (DER) of a paired device.
pub fn certificate(id: &str) -> anyhow::Result<Option<Vec<u8>>> {
    certificate_in(&file()?, id)
}

pub fn is_trusted(id: &str) -> bool {
    match file().and_then(|f| certificate_in(&f, id)) {
        Ok(cert) => cert.is_some(),
        Err(e) => {
            tracing::warn!("[trust] cannot read trusted devices: {e:#}");
            false
        }
    }
}

pub fn add(
    id: &str,
    name: &str,
    device_type: &str,
    protocol_version: usize,
    cert_der: &[u8],
) -> anyhow::Result<()> {
    add_in(&file()?, id, name, device_type, protocol_version, cert_der)
}

/// Refresh name, type and protocol version of a paired device, as KDE Connect
/// does on reconnect. Writes only when something changed.
pub fn update_info(
    id: &str,
    name: &str,
    device_type: &str,
    protocol_version: usize,
) -> anyhow::Result<()> {
    update_info_in(&file()?, id, name, device_type, protocol_version)
}

pub fn remove(id: &str) -> anyhow::Result<()> {
    remove_in(&file()?, id)
}

fn guard() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn list_in(path: &Path) -> anyhow::Result<Vec<TrustedDevice>> {
    let ini = Ini::read(path)?;
    Ok(ini
        .groups()
        .into_iter()
        .map(|id| TrustedDevice {
            name: ini.get(&id, "name").unwrap_or_else(|| "unnamed".to_owned()),
            device_type: ini.get(&id, "type").unwrap_or_else(|| "unknown".to_owned()),
            id,
        })
        .collect())
}

fn certificate_in(path: &Path, id: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let ini = Ini::read(path)?;
    let Some(pem) = ini.get(id, "certificate") else {
        return Ok(None);
    };
    Ok(CertificateDer::from_pem_slice(pem.as_bytes())
        .ok()
        .map(|der| der.to_vec()))
}

fn add_in(
    path: &Path,
    id: &str,
    name: &str,
    device_type: &str,
    protocol_version: usize,
    cert_der: &[u8],
) -> anyhow::Result<()> {
    anyhow::ensure!(!cert_der.is_empty(), "no certificate for {id}");
    let _lock = guard();
    let mut ini = Ini::read(path)?;
    ini.set(id, "certificate", &crypto::to_pem(cert_der));
    ini.set(id, "name", name);
    ini.set(id, "protocolVersion", &protocol_version.to_string());
    ini.set(id, "type", device_type);
    ini.write()
}

fn update_info_in(
    path: &Path,
    id: &str,
    name: &str,
    device_type: &str,
    protocol_version: usize,
) -> anyhow::Result<()> {
    let _lock = guard();
    let mut ini = Ini::read(path)?;
    if !ini.groups().iter().any(|g| g == id) {
        return Ok(());
    }
    let version = protocol_version.to_string();
    let wanted = [
        ("name", name),
        ("protocolVersion", version.as_str()),
        ("type", device_type),
    ];
    if wanted
        .iter()
        .all(|(k, v)| ini.get(id, k).as_deref() == Some(*v))
    {
        return Ok(());
    }
    for (k, v) in wanted {
        ini.set(id, k, v);
    }
    ini.write()
}

fn remove_in(path: &Path, id: &str) -> anyhow::Result<()> {
    let _lock = guard();
    let mut ini = Ini::read(path)?;
    if ini.remove_group(id) {
        ini.write()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DER: &[u8] = &[0x30, 0x03, 0x02, 0x01, 0x01];

    #[test]
    fn pair_update_unpair_round_trip_keeps_other_devices() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trusted_devices");
        std::fs::write(&path, "[keep]\nname=Laptop\ntype=laptop\n").unwrap();

        add_in(&path, "abc", "Pixel 9", "phone", 8, DER).unwrap();
        assert_eq!(certificate_in(&path, "abc").unwrap().as_deref(), Some(DER));
        assert_eq!(certificate_in(&path, "missing").unwrap(), None);

        let before = std::fs::read_to_string(&path).unwrap();
        update_info_in(&path, "abc", "Pixel 9", "phone", 8).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "no-op update must not rewrite"
        );
        update_info_in(&path, "abc", "Pixel 10", "phone", 8).unwrap();
        update_info_in(&path, "nobody", "X", "phone", 8).unwrap();

        let devices = list_in(&path).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(
            devices[1],
            TrustedDevice {
                id: "abc".into(),
                name: "Pixel 10".into(),
                device_type: "phone".into()
            }
        );

        remove_in(&path, "abc").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[keep]\nname=Laptop\ntype=laptop\n"
        );
    }
}
