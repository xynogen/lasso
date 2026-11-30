//! RunCommand, using KDE Connect's own per-device command list:
//! `~/.config/kdeconnect/<device>/kdeconnect_runcommand/config`,
//! `[General] commands=@ByteArray({"<key>":{"name":…,"command":…}})`.
//!
//! Commands are added on this computer only. A phone can list and run them,
//! never add or change them.

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{
    config,
    device::DeviceId,
    event::{ConnectionEvent, RemoteCommand},
    protocol::{PacketType, ProtocolPacket},
    qsettings::{self, Ini},
};

/// A command defined on this computer that the phone can trigger.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LocalCommand {
    /// Map key in KDE Connect's command list.
    pub id: String,
    pub name: String,
    pub command: String,
}

fn parse_commands(json: &str) -> Vec<LocalCommand> {
    let map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(json).unwrap_or_default();
    let mut commands: Vec<LocalCommand> = map
        .into_iter()
        .filter_map(|(id, value)| {
            let name = value.get("name")?.as_str()?.to_owned();
            let command = value.get("command")?.as_str()?.to_owned();
            Some(LocalCommand { id, name, command })
        })
        .collect();
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands
}

/// Commands this computer offers to `device_id`.
pub fn load_local_commands(device_id: &str) -> Vec<LocalCommand> {
    let read = config::plugin_config_file(device_id, "kdeconnect_runcommand")
        .and_then(|path| Ini::read(&path));
    match read {
        Ok(ini) => ini
            .get("General", "commands")
            .map(|value| parse_commands(qsettings::byte_array(&value)))
            .unwrap_or_default(),
        Err(e) => {
            warn!("[runcommand] cannot read commands for {device_id}: {e:#}");
            Vec::new()
        }
    }
}

/// Incoming `kdeconnect.runcommand`: the phone's own command list.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RunCommand {
    #[serde(rename = "commandList")]
    pub command_list: String,
    #[serde(rename = "canAddCommand", default)]
    pub can_add_command: bool,
}

/// Incoming `kdeconnect.runcommand.request` from the phone:
///   - `key` -> run the named command on this computer
///   - `requestCommandList` -> send our command list back
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RunCommandRequest {
    pub key: Option<String>,
    #[serde(rename = "requestCommandList")]
    pub request_command_list: Option<bool>,
}

impl RunCommand {
    /// Report the phone's commands to the app. Nothing is stored or run.
    pub async fn received_packet(
        &self,
        device: &crate::device::Device,
        conn_tx: mpsc::UnboundedSender<ConnectionEvent>,
    ) {
        let commands = parse_commands(&self.command_list)
            .into_iter()
            .map(|c| RemoteCommand {
                key: c.id,
                name: c.name,
                command: c.command,
            })
            .collect();
        let _ = conn_tx.send(ConnectionEvent::RunCommandListReceived((
            device.device_id.clone(),
            commands,
        )));
    }
}

impl RunCommandRequest {
    pub async fn received_packet(
        &self,
        device: &crate::device::Device,
        core_tx: mpsc::UnboundedSender<crate::event::CoreEvent>,
    ) {
        if let Some(key) = &self.key {
            // Only keys in this computer's list run; the phone sends a key, never a command.
            let commands = load_local_commands(&device.device_id.0);
            let Some(cmd) = commands.iter().find(|c| c.id == *key) else {
                warn!(
                    "[runcommand] unknown key '{}' from {}",
                    key, device.device_id
                );
                return;
            };
            info!(
                "[runcommand] running '{}' for {}",
                cmd.name, device.device_id
            );
            let result = if std::env::var_os("FLATPAK_ID").is_some() {
                std::process::Command::new("flatpak-spawn")
                    .args(["--host", "sh", "-c", &cmd.command])
                    .spawn()
            } else if cfg!(windows) {
                std::process::Command::new("cmd")
                    .args(["/C", &cmd.command])
                    .spawn()
            } else {
                std::process::Command::new("sh")
                    .args(["-c", &cmd.command])
                    .spawn()
            };
            if let Err(e) = result {
                warn!("[runcommand] failed to start '{}': {}", cmd.name, e);
            }
        } else if self.request_command_list == Some(true) {
            send_command_list(&device.device_id, core_tx).await;
        }
    }
}

/// Send this computer's command list to the phone, as KDE Connect does.
pub async fn send_command_list(
    device_id: &DeviceId,
    core_tx: mpsc::UnboundedSender<crate::event::CoreEvent>,
) {
    let commands = load_local_commands(&device_id.0);
    let map: serde_json::Map<String, serde_json::Value> = commands
        .iter()
        .map(|cmd| {
            (
                cmd.id.clone(),
                serde_json::json!({ "name": cmd.name, "command": cmd.command }),
            )
        })
        .collect();
    // commandList is a JSON-encoded string, not a nested object.
    let command_list = serde_json::Value::Object(map).to_string();
    info!(
        "[runcommand] sending {} command(s) to {}",
        commands.len(),
        device_id
    );

    let packet = ProtocolPacket::new(
        PacketType::RunCommand,
        serde_json::json!({ "commandList": command_list, "canAddCommand": true }),
    );
    let _ = core_tx.send(crate::event::CoreEvent::SendPacket {
        device: device_id.clone(),
        packet,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kde_command_list() {
        let raw = r#"@ByteArray({"b1":{"name":"Suspend","command":"systemctl suspend"},"a2":{"name":"Lock","command":"loginctl lock-session"},"bad":{"name":"x"}})"#;
        let commands = parse_commands(qsettings::byte_array(raw));
        assert_eq!(
            commands,
            [
                LocalCommand {
                    id: "a2".into(),
                    name: "Lock".into(),
                    command: "loginctl lock-session".into()
                },
                LocalCommand {
                    id: "b1".into(),
                    name: "Suspend".into(),
                    command: "systemctl suspend".into()
                },
            ]
        );
        assert!(parse_commands("not json").is_empty());
    }
}
