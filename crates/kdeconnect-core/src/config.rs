//! Identity and keys, read from KDE Connect's own files in `~/.config/kdeconnect`:
//! `config` (QSettings, `[General] name`), `privateKey.pem`, `certificate.pem`.
//! The device ID is the certificate's common name, as in KDE Connect.
//! Existing files are never replaced. A fresh key and certificate are made
//! only when both are missing, in the format KDE Connect makes them.

use std::{net::SocketAddr, path::PathBuf};

use anyhow::{Context as _, bail};
use tokio::fs;
use tracing::debug;

use crate::{
    crypto::{self, KeyStore},
    protocol::{DeviceType, Identity, PROTOCOL_VERSION},
    qsettings::Ini,
    transport::{DEFAULT_LISTEN_ADDR, DEFAULT_LISTEN_PORT},
};

/// Same directory as KDE Connect, so pairings carry over in both directions.
pub const CONFIG_DIR: &str = "kdeconnect";

/// `~/.config/kdeconnect`; `%LOCALAPPDATA%\kdeconnect` on Windows, like KDE Connect there.
pub fn base_dir() -> anyhow::Result<PathBuf> {
    let dir = if cfg!(windows) {
        dirs::data_local_dir()
    } else {
        dirs::config_dir()
    };
    Ok(dir.context("no user config directory")?.join(CONFIG_DIR))
}

/// `~/.config/kdeconnect/<device>/<plugin>/config`, KDE Connect's per-plugin file.
pub fn plugin_config_file(device_id: &str, plugin: &str) -> anyhow::Result<PathBuf> {
    Ok(base_dir()?.join(device_id).join(plugin).join("config"))
}

/// Packet types we can RECEIVE from the phone (phone's outgoingCapabilities must overlap these).
/// The phone checks this list before sending unsolicited data (battery, SMS messages, etc.).
///
/// NOTE: mousepad/remote-input is deliberately absent here and from
/// OUTGOING_CAPABILITIES below. There's no implementation behind it.
const INCOMING_CAPABILITIES: &[&str] = &[
    "kdeconnect.battery",
    "kdeconnect.clipboard",
    "kdeconnect.clipboard.connect",
    "kdeconnect.connectivity_report",
    "kdeconnect.contacts.response_uids_timestamps",
    "kdeconnect.contacts.response_vcards",
    "kdeconnect.mpris",
    "kdeconnect.mpris.request",
    "kdeconnect.notification",
    "kdeconnect.ping",
    "kdeconnect.runcommand.request",
    "kdeconnect.share.request",
    "kdeconnect.sftp",
    "kdeconnect.sms.messages",
    "kdeconnect.sms.attachment_file",
    #[cfg(target_os = "linux")]
    "kdeconnect.systemvolume.request",
    "kdeconnect.telephony",
];

const OUTGOING_CAPABILITIES: &[&str] = &[
    "kdeconnect.battery.request",
    "kdeconnect.clipboard",
    "kdeconnect.contacts.request_all_uids_timestamps",
    "kdeconnect.contacts.request_vcards_by_uid",
    "kdeconnect.findmyphone.request",
    "kdeconnect.mpris",
    "kdeconnect.mpris.request",
    "kdeconnect.notification.request",
    "kdeconnect.ping",
    "kdeconnect.runcommand",
    "kdeconnect.sftp.request",
    "kdeconnect.share.request",
    "kdeconnect.share.request.update",
    "kdeconnect.sms.request",
    "kdeconnect.sms.request_conversations",
    "kdeconnect.sms.request_conversation",
    "kdeconnect.sms.request_attachment",
    #[cfg(target_os = "linux")]
    "kdeconnect.systemvolume",
];

#[derive(Debug)]
pub struct Config {
    pub device_name: String,
    pub listen_addr: SocketAddr,
    pub key_store: KeyStore,
    pub identity: Identity,
}

impl Config {
    pub async fn load() -> anyhow::Result<Self> {
        let dir = base_dir()?;
        let key_path = dir.join("privateKey.pem");
        let cert_path = dir.join("certificate.pem");

        match (key_path.exists(), cert_path.exists()) {
            (true, true) => {}
            (false, false) => crypto::generate_identity_files(&dir).await?,
            // Never replace half of an identity: that would break every pairing.
            (true, false) => bail!(
                "{} is missing; refusing to replace the existing key",
                cert_path.display()
            ),
            (false, true) => bail!(
                "{} is missing; refusing to replace the existing certificate",
                key_path.display()
            ),
        }

        let key_pem = fs::read(&key_path)
            .await
            .with_context(|| format!("reading {}", key_path.display()))?;
        let cert_pem = fs::read(&cert_path)
            .await
            .with_context(|| format!("reading {}", cert_path.display()))?;
        let key_store = KeyStore::load(&cert_pem, &key_pem)?;
        let device_id = crypto::common_name(&key_store.certificate)
            .context("certificate.pem has no common name (device ID)")?;

        let config = Ini::read(&dir.join("config"))?;
        let device_name = config
            .get("General", "name")
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(hostname_or_localhost);

        let identity = Identity {
            device_id,
            device_name: device_name.clone(),
            device_type: identify_device_type().await,
            incoming_capabilities: INCOMING_CAPABILITIES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            outgoing_capabilities: OUTGOING_CAPABILITIES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            protocol_version: PROTOCOL_VERSION,
            tcp_port: Some(DEFAULT_LISTEN_PORT),
        };
        debug!("CONFIG initialized.");

        Ok(Self {
            device_name,
            listen_addr: DEFAULT_LISTEN_ADDR,
            key_store,
            identity,
        })
    }
}

fn hostname_or_localhost() -> String {
    hostname::get()
        .unwrap_or_else(|_| "localhost".into())
        .to_string_lossy()
        .to_string()
}

async fn identify_device_type() -> DeviceType {
    if cfg!(target_os = "linux") {
        // DMI chassis types 8, 9, 10 and 14 are portable machines.
        match fs::read_to_string("/sys/class/dmi/id/chassis_type").await {
            Ok(contents) => match contents.trim().parse::<u8>() {
                Ok(8 | 9 | 10 | 14) => DeviceType::Laptop,
                _ => DeviceType::Desktop,
            },
            Err(_) => DeviceType::Desktop,
        }
    } else {
        DeviceType::Desktop
    }
}
