use crate::{device::Device, event::CoreEvent, protocol::ProtocolPacket};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Ping {
    pub message: Option<String>,
}

impl Ping {
    pub async fn received_packet(
        &self,
        device: &Device,
        core_event: mpsc::UnboundedSender<CoreEvent>,
    ) {
        let device_id = device.device_id.clone();

        let packet = ProtocolPacket::new(
            crate::protocol::PacketType::Ping,
            serde_json::to_value(Self {
                message: Some("Pong!".into()),
            })
            .unwrap_or_default(),
        );

        let summary = self.message.clone().unwrap_or_else(|| "Ping!".into());

        // Linux notification servers report the click; Windows toasts from
        // notify-rust cannot, so there the ping is shown without a reply action.
        #[cfg(target_os = "linux")]
        let _ = tokio::task::spawn_blocking(move || {
            let mut reply = false;

            let shown = crate::toast()
                .summary("KDE Connect")
                .body(&summary)
                .action("clicked", "Click to reply")
                .hint(notify_rust::Hint::Resident(true))
                .show();
            match shown {
                Ok(handle) => handle.wait_for_action(|action| match action {
                    "clicked" => reply = true,
                    "__closed" => tracing::debug!("ping notification closed"),
                    _ => (),
                }),
                Err(e) => tracing::warn!("[ping] cannot show notification: {e}"),
            }

            if reply {
                let _ = core_event.send(CoreEvent::SendPacket {
                    device: device_id,
                    packet,
                });
            }
        })
        .await;
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (core_event, device_id, packet);
            if let Err(e) = crate::toast().summary("KDE Connect").body(&summary).show() {
                tracing::warn!("[ping] cannot show notification: {e}");
            }
        }
    }

    pub async fn send_packet(&self, device: &Device, core_event: mpsc::UnboundedSender<CoreEvent>) {
        let packet = ProtocolPacket::new(
            crate::protocol::PacketType::Ping,
            serde_json::to_value(self).unwrap_or_default(),
        );

        let _ = core_event.send(CoreEvent::SendPacket {
            device: device.device_id.clone(),
            packet,
        });
    }
}
