//! Per-device plugin on/off state, in KDE Connect's own file:
//! `~/.config/kdeconnect/<device>/config`, group `[Plugins]`,
//! keys `kdeconnect_<plugin>Enabled=true|false`.

use std::collections::HashSet;

use crate::{config, protocol::PacketType, qsettings::Ini};

/// A plugin that can be turned off per device. The compiler checks every use;
/// the strings exist only at the edges ([`PluginId::config_key`], logs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PluginId {
    Battery,
    Clipboard,
    ConnectivityReport,
    Contacts,
    FindMyPhone,
    MousePad,
    Mpris,
    Notification,
    Ping,
    Presenter,
    RunCommand,
    Sftp,
    Share,
    Sms,
    SystemVolume,
    Telephony,
}

impl PluginId {
    pub const ALL: [Self; 16] = [
        Self::Battery,
        Self::Clipboard,
        Self::ConnectivityReport,
        Self::Contacts,
        Self::FindMyPhone,
        Self::MousePad,
        Self::Mpris,
        Self::Notification,
        Self::Ping,
        Self::Presenter,
        Self::RunCommand,
        Self::Sftp,
        Self::Share,
        Self::Sms,
        Self::SystemVolume,
        Self::Telephony,
    ];

    /// Off unless the user turns them on: there is no implementation.
    fn disabled_by_default(self) -> bool {
        matches!(self, Self::MousePad | Self::Presenter)
    }

    /// KDE Connect's plugin name, as in `kdeconnect_<name>Enabled`.
    fn kde_name(self) -> &'static str {
        match self {
            Self::Battery => "battery",
            Self::Clipboard => "clipboard",
            Self::ConnectivityReport => "connectivity_report",
            Self::Contacts => "contacts",
            Self::FindMyPhone => "findmyphone",
            Self::MousePad => "remotecontrol",
            Self::Mpris => "mpris",
            Self::Notification => "notifications",
            Self::Ping => "ping",
            Self::Presenter => "presenter",
            Self::RunCommand => "runcommand",
            Self::Sftp => "sftp",
            Self::Share => "share",
            Self::Sms => "sms",
            Self::SystemVolume => "systemvolume",
            Self::Telephony => "telephony",
        }
    }

    fn config_key(self) -> String {
        format!("kdeconnect_{}Enabled", self.kde_name())
    }

    /// The plugin a packet belongs to; `None` for core packets that are never gated.
    pub fn of(packet: &PacketType) -> Option<Self> {
        Some(match packet {
            PacketType::Battery | PacketType::BatteryRequest => Self::Battery,
            PacketType::Clipboard | PacketType::ClipboardConnect => Self::Clipboard,
            PacketType::ConnectivityReport | PacketType::ConnectivityReportRequest => {
                Self::ConnectivityReport
            }
            PacketType::ContactsResponseUidsTimestamps
            | PacketType::ContactsResponseVcards
            | PacketType::ContactsRequestAllUidsTimestamps
            | PacketType::ContactsRequestVcardsByUid => Self::Contacts,
            PacketType::FindMyPhoneRequest => Self::FindMyPhone,
            PacketType::Mpris | PacketType::MprisRequest => Self::Mpris,
            PacketType::Notification
            | PacketType::NotificationAction
            | PacketType::NotificationReply
            | PacketType::NotificationRequest => Self::Notification,
            PacketType::Ping => Self::Ping,
            PacketType::RunCommand | PacketType::RunCommandRequest => Self::RunCommand,
            PacketType::ShareRequest | PacketType::ShareRequestUpdate => Self::Share,
            PacketType::SmsMessages
            | PacketType::SmsRequest
            | PacketType::SmsRequestConversations
            | PacketType::SmsRequestConversation
            | PacketType::SmsAttachmentFile
            | PacketType::SmsRequestAttachment => Self::Sms,
            PacketType::SystemVolume | PacketType::SystemVolumeRequest => Self::SystemVolume,
            PacketType::Telephony | PacketType::TelephonyRequestMute => Self::Telephony,
            PacketType::Sftp | PacketType::SftpRequest => Self::Sftp,
            // Core and unimplemented packets are never gated.
            PacketType::Identity
            | PacketType::Pair
            | PacketType::Lock
            | PacketType::LockRequest
            | PacketType::MousePadEcho
            | PacketType::MousePadKeyboardState
            | PacketType::MousePadRequest
            | PacketType::Presenter
            | PacketType::Unknown(_) => return None,
        })
    }
}

impl std::fmt::Display for PluginId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.kde_name())
    }
}

fn file(device_id: &str) -> anyhow::Result<std::path::PathBuf> {
    Ok(config::base_dir()?.join(device_id).join("config"))
}

/// Plugins that are off for this device.
pub async fn load_disabled_plugins(device_id: &str) -> HashSet<PluginId> {
    let ini = match file(device_id).and_then(|f| Ini::read(&f)) {
        Ok(ini) => ini,
        Err(e) => {
            tracing::warn!("[plugin_config] cannot read settings for {device_id}: {e:#}");
            Ini::default()
        }
    };
    disabled_in(&ini)
}

fn disabled_in(ini: &Ini) -> HashSet<PluginId> {
    PluginId::ALL
        .into_iter()
        .filter(
            |plugin| match ini.get("Plugins", &plugin.config_key()).as_deref() {
                Some(value) => value != "true",
                None => plugin.disabled_by_default(),
            },
        )
        .collect()
}

/// Write the on/off state of every known plugin for this device.
pub async fn save_disabled_plugins(device_id: &str, disabled: &HashSet<PluginId>) {
    let result = file(device_id).and_then(|path| {
        let mut ini = Ini::read(&path)?;
        for plugin in PluginId::ALL {
            let enabled = !disabled.contains(&plugin);
            ini.set(
                "Plugins",
                &plugin.config_key(),
                if enabled { "true" } else { "false" },
            );
        }
        ini.write()
    });
    if let Err(e) = result {
        tracing::warn!("[plugin_config] could not save settings for {device_id}: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kde_plugin_names() {
        assert_eq!(PluginId::Battery.config_key(), "kdeconnect_batteryEnabled");
        assert_eq!(
            PluginId::Notification.config_key(),
            "kdeconnect_notificationsEnabled"
        );
        assert_eq!(
            PluginId::MousePad.config_key(),
            "kdeconnect_remotecontrolEnabled"
        );
    }

    #[test]
    fn unset_plugins_follow_their_default_and_false_disables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(
            &path,
            "[Plugins]\nkdeconnect_smsEnabled=false\nkdeconnect_presenterEnabled=true\n",
        )
        .unwrap();
        let disabled = disabled_in(&Ini::read(&path).unwrap());
        assert_eq!(
            disabled,
            HashSet::from([PluginId::Sms, PluginId::MousePad]),
            "presenter on by the file, mousepad off by default"
        );
    }

    #[test]
    fn every_plugin_has_a_distinct_config_key() {
        let keys: HashSet<String> = PluginId::ALL.iter().map(|p| p.config_key()).collect();
        assert_eq!(keys.len(), PluginId::ALL.len());
    }
}
