//! Per-device plugin on/off state, in KDE Connect's own file:
//! `~/.config/kdeconnect/<device>/config`, group `[Plugins]`,
//! keys `kdeconnect_<plugin>Enabled=true|false`.
//!
//! Plugin IDs here are the short names used by this crate ("battery");
//! KDE Connect's names are `kdeconnect_` plus the same word, except where
//! `kde_name` maps them.

use std::collections::HashSet;

use crate::{config, qsettings::Ini};

/// Plugins off unless the user turns them on: there is no implementation.
const DISABLED_BY_DEFAULT: &[&str] = &["mousepad", "presenter"];

/// Every plugin ID this crate gates (see `plugin_interface::packet_plugin_id`).
const KNOWN: &[&str] = &[
    "battery",
    "clipboard",
    "connectivity_report",
    "contacts",
    "findmyphone",
    "mousepad",
    "mpris",
    "notification",
    "ping",
    "presenter",
    "runcommand",
    "sftp",
    "share",
    "sms",
    "systemvolume",
    "telephony",
];

fn kde_name(plugin: &str) -> String {
    let name = match plugin {
        "notification" => "notifications",
        "mousepad" => "remotecontrol",
        other => other,
    };
    format!("kdeconnect_{name}Enabled")
}

fn file(device_id: &str) -> anyhow::Result<std::path::PathBuf> {
    Ok(config::base_dir()?.join(device_id).join("config"))
}

/// Plugin IDs that are off for this device.
pub async fn load_disabled_plugins(device_id: &str) -> HashSet<String> {
    let ini = match file(device_id).and_then(|f| Ini::read(&f)) {
        Ok(ini) => ini,
        Err(e) => {
            tracing::warn!("[plugin_config] cannot read settings for {device_id}: {e:#}");
            Ini::default()
        }
    };
    KNOWN
        .iter()
        .filter(
            |plugin| match ini.get("Plugins", &kde_name(plugin)).as_deref() {
                Some(value) => value != "true",
                None => DISABLED_BY_DEFAULT.contains(plugin),
            },
        )
        .map(|plugin| plugin.to_string())
        .collect()
}

/// Write the on/off state of every known plugin for this device.
pub async fn save_disabled_plugins(device_id: &str, disabled: &HashSet<String>) {
    let result = file(device_id).and_then(|path| {
        let mut ini = Ini::read(&path)?;
        for plugin in KNOWN {
            let enabled = !disabled.contains(*plugin);
            ini.set(
                "Plugins",
                &kde_name(plugin),
                if enabled { "true" } else { "false" },
            );
        }
        ini.write()
    });
    if let Err(e) = result {
        tracing::warn!("[plugin_config] failed to save for {device_id}: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kde_plugin_names() {
        assert_eq!(kde_name("battery"), "kdeconnect_batteryEnabled");
        assert_eq!(kde_name("notification"), "kdeconnect_notificationsEnabled");
        assert_eq!(kde_name("mousepad"), "kdeconnect_remotecontrolEnabled");
    }
}
