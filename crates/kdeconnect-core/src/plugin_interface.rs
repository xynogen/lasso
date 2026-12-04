use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tokio::{
    io::{AsyncRead, AsyncWriteExt},
    sync::mpsc,
};
use tracing::{debug, info, warn};

use crate::{
    device::{Device, DeviceId},
    event::{ConnectionEvent, CoreEvent},
    filetransfer::{FileTransfer, copy_payload, until_cancelled},
    plugin_config::PluginId,
    plugins::{
        self,
        battery::Battery,
        clipboard::Clipboard,
        connectivity_report::ConnectivityReport,
        mpris::{Mpris, MprisRequest},
        ping::Ping,
        sftp::SftpReply,
        telephony::TelephonyPacket,
    },
    protocol::{PacketPayloadTransferInfo, PacketType, ProtocolPacket},
    transport::prepare_listener_for_payload,
};

/// A packet body decoded into its plugin's type. Decoding happens once, in
/// [`Incoming::decode`]; handlers never see raw JSON.
#[derive(Debug)]
enum Incoming {
    Battery(Battery),
    Clipboard(Clipboard),
    ClipboardConnect(Clipboard),
    ConnectivityReport(ConnectivityReport),
    ContactsUids(ContactsUids),
    ContactsVcards(ContactsVcards),
    Mpris(Mpris),
    MprisRequest(MprisRequest),
    Notification(plugins::notification::Notification),
    Ping(Ping),
    RunCommand(plugins::run_command::RunCommand),
    RunCommandRequest(plugins::run_command::RunCommandRequest),
    Share(plugins::share::ShareRequest),
    Sftp(SftpReply),
    SmsAttachmentFile(plugins::sms::SmsAttachmentFile),
    SmsMessages(plugins::sms::SmsMessages),
    #[cfg(target_os = "linux")]
    SystemVolumeRequest(plugins::systemvolume::SystemVolumeRequest),
    Telephony(TelephonyPacket),
    /// A type this computer does not act on (identity, pair, requests it never
    /// receives, unknown types). Not an error.
    Ignored,
}

impl Incoming {
    fn decode(packet_type: &PacketType, body: serde_json::Value) -> serde_json::Result<Self> {
        use serde_json::from_value as body_of;
        Ok(match packet_type {
            PacketType::Battery => Self::Battery(body_of(body)?),
            PacketType::Clipboard => Self::Clipboard(body_of(body)?),
            PacketType::ClipboardConnect => Self::ClipboardConnect(body_of(body)?),
            PacketType::ConnectivityReport => Self::ConnectivityReport(body_of(body)?),
            PacketType::ContactsResponseUidsTimestamps => Self::ContactsUids(body_of(body)?),
            PacketType::ContactsResponseVcards => Self::ContactsVcards(body_of(body)?),
            PacketType::Mpris => Self::Mpris(body_of(body)?),
            PacketType::MprisRequest => Self::MprisRequest(body_of(body)?),
            PacketType::Notification => Self::Notification(body_of(body)?),
            PacketType::Ping => Self::Ping(body_of(body)?),
            PacketType::RunCommand => Self::RunCommand(body_of(body)?),
            PacketType::RunCommandRequest => Self::RunCommandRequest(body_of(body)?),
            PacketType::ShareRequest => Self::Share(body_of(body)?),
            PacketType::Sftp => Self::Sftp(body_of(body)?),
            PacketType::SmsAttachmentFile => Self::SmsAttachmentFile(body_of(body)?),
            PacketType::SmsMessages => Self::SmsMessages(body_of(body)?),
            #[cfg(target_os = "linux")]
            PacketType::SystemVolumeRequest => Self::SystemVolumeRequest(body_of(body)?),
            PacketType::Telephony => Self::Telephony(body_of(body)?),
            _ => Self::Ignored,
        })
    }
}

/// `kdeconnect.contacts.response_uids_timestamps` (other keys are timestamps per UID)
/// and the body of `kdeconnect.contacts.request_vcards_by_uid`.
#[derive(Debug, Serialize, Deserialize)]
struct ContactsUids {
    #[serde(default)]
    uids: Vec<String>,
}

/// `kdeconnect.contacts.response_vcards`: `uids` plus one vCard string per UID key.
#[derive(Debug, Deserialize)]
struct ContactsVcards {
    #[serde(default)]
    uids: Vec<String>,
    #[serde(flatten)]
    vcards: HashMap<String, serde_json::Value>,
}

impl ContactsVcards {
    /// Phone number → name, and phone number → base64 photo.
    fn contacts(&self) -> (HashMap<String, String>, HashMap<String, String>) {
        let mut contacts = HashMap::new();
        let mut photos = HashMap::new();
        let mut remote_photos = 0usize;
        let cards = self
            .uids
            .iter()
            .filter_map(|uid| self.vcards.get(uid)?.as_str());
        for card in cards {
            let (name, phones, photo) = parse_vcard(card);
            if let Some(name) = name {
                for phone in &phones {
                    contacts.insert(phone.clone(), name.clone());
                }
            }
            match photo {
                VcardPhoto::Inline(b64) => {
                    for phone in &phones {
                        photos.insert(phone.clone(), b64.clone());
                    }
                }
                // Never fetched: no lookup goes online.
                VcardPhoto::Remote => remote_photos += 1,
                VcardPhoto::Unrecognized | VcardPhoto::None => {}
            }
        }
        debug!(
            "[contacts] {} numbers, {} photos inline, {remote_photos} remote photos skipped",
            contacts.len(),
            photos.len()
        );
        (contacts, photos)
    }
}

/// Per-device plugin state. Owned by the event loop.
pub struct PluginRegistry {
    keys: crate::crypto::KeyStore,
    disabled: HashMap<DeviceId, HashSet<PluginId>>,
    /// PulseAudio worker per connected device; removing it ends the worker.
    #[cfg(target_os = "linux")]
    volume: HashMap<DeviceId, plugins::systemvolume::PaConnection>,
    /// Pauses local players during a call; `None` until the MPRIS thread runs.
    pub call: Option<plugins::mpris::CallSignal>,
    /// Phone storage sessions, opened on first use.
    pub storage: plugins::sftp::Storage,
    /// Covers offered to the phone for players on this computer.
    pub art: plugins::local_art::LocalArt,
    /// Running file transfers, so the user can cancel one.
    pub transfers: crate::filetransfer::Transfers,
}

impl PluginRegistry {
    pub fn new(keys: crate::crypto::KeyStore) -> Self {
        Self {
            keys,
            disabled: HashMap::new(),
            #[cfg(target_os = "linux")]
            volume: HashMap::new(),
            call: None,
            storage: Default::default(),
            art: Default::default(),
            transfers: Default::default(),
        }
    }

    /// Replace the disabled set for a device (called on connect and on toggle).
    pub fn set_device_disabled(&mut self, device: &DeviceId, disabled: HashSet<PluginId>) {
        self.disabled.insert(device.clone(), disabled);
    }

    /// Start (or restart) the volume worker; a replaced worker exits on its own.
    #[cfg(target_os = "linux")]
    pub fn start_volume(&mut self, device: &DeviceId, core_tx: mpsc::UnboundedSender<CoreEvent>) {
        let conn = plugins::systemvolume::PaConnection::start(device.clone(), core_tx);
        self.volume.insert(device.clone(), conn);
    }

    /// The device is gone or unpaired: stop its per-connection workers.
    pub fn device_gone(&mut self, device: &DeviceId) {
        self.storage.forget(device);
        #[cfg(target_os = "linux")]
        self.volume.remove(device);
    }

    /// Returns true if the plugin is currently enabled for this device.
    pub fn is_plugin_enabled(&self, device: &DeviceId, plugin: PluginId) -> bool {
        self.disabled
            .get(device)
            .is_none_or(|set| !set.contains(&plugin))
    }

    pub async fn dispatch(
        &self,
        device: Device,
        packet: ProtocolPacket,
        core_tx: mpsc::UnboundedSender<CoreEvent>,
        connection_tx: mpsc::UnboundedSender<ConnectionEvent>,
        mpris_connection_tx: mpsc::UnboundedSender<ConnectionEvent>,
    ) {
        // Gate on plugin enabled state before doing any work.
        if let Some(plugin_id) = PluginId::of(&packet.packet_type)
            && !self.is_plugin_enabled(&device.device_id, plugin_id)
        {
            debug!(
                "[plugin_registry] packet {:?} skipped — plugin '{}' disabled for {}",
                packet.packet_type, plugin_id, device.device_id
            );
            return;
        }

        info!("[dispatch] packet type: {:?}", packet.packet_type);
        let ProtocolPacket {
            packet_type,
            body,
            payload_size,
            payload_transfer_info: payload_info,
            ..
        } = packet;
        // No body in the log: notifications and SMS carry message text.
        let incoming = match Incoming::decode(&packet_type, body) {
            Ok(incoming) => incoming,
            Err(e) => {
                warn!(
                    "[dispatch] malformed {packet_type:?} from {}: {e}",
                    device.device_id
                );
                return;
            }
        };

        match incoming {
            Incoming::Battery(battery) => {
                battery
                    .received_packet(device.device_id.clone(), connection_tx)
                    .await;
            }
            Incoming::SmsAttachmentFile(attachment_file) => {
                let Some(payload_info) = payload_info else {
                    return;
                };
                // Spawn so the event loop is not blocked while the
                // payload (a photo or video) downloads.
                let client_config = self.keys.client_config.clone();
                tokio::spawn(async move {
                    let filename = attachment_file.filename.clone();
                    match attachment_file
                        .receive(&device, &payload_info, client_config)
                        .await
                    {
                        Ok(path) => {
                            let _ = connection_tx.send(ConnectionEvent::SmsAttachmentReceived((
                                device.device_id.clone(),
                                filename,
                                path,
                            )));
                        }
                        Err(e) => warn!("[sms] could not download the attachment: {e}"),
                    }
                });
            }
            Incoming::SmsMessages(sms_messages) => {
                info!(
                    "Received SMS messages packet with {} messages",
                    sms_messages.messages.len()
                );
                sms_messages
                    .received_packet(device.device_id.clone(), connection_tx)
                    .await;
            }
            Incoming::ContactsUids(ContactsUids { uids }) => {
                if !uids.is_empty() {
                    debug!("Requesting vcards for {} UIDs", uids.len());
                    let packet = ProtocolPacket::from_body(
                        PacketType::ContactsRequestVcardsByUid,
                        &ContactsUids { uids },
                    );
                    let _ = core_tx.send(CoreEvent::SendPacket {
                        device: device.device_id.clone(),
                        packet,
                    });
                }
            }
            Incoming::ContactsVcards(vcards) => {
                let (contacts, photos) = vcards.contacts();
                if !contacts.is_empty() {
                    let _ = connection_tx.send(ConnectionEvent::ContactsReceived((
                        device.device_id.clone(),
                        contacts,
                    )));
                }
                if !photos.is_empty() {
                    let _ = connection_tx.send(ConnectionEvent::ContactPhotosReceived(photos));
                }
            }
            Incoming::Clipboard(clipboard) => clipboard.received_packet(connection_tx).await,
            Incoming::ClipboardConnect(clipboard) => {
                // The service owns the local clipboard timestamp and makes
                // the same new-enough decision as upstream KDE Connect.
                clipboard.received_connect_packet(connection_tx).await;
            }
            Incoming::ConnectivityReport(report) => {
                report
                    .received_packet(device.device_id.clone(), connection_tx)
                    .await;
            }
            Incoming::Mpris(mpris_packet) => {
                debug!("Received MPRIS packet: {:?}", mpris_packet);
                if let Mpris::TransferringArt {
                    ref player,
                    ref album_art_url,
                    transferring_album_art: true,
                } = mpris_packet
                    && let Some(info) = payload_info
                {
                    let device = device.clone();
                    let player = player.clone();
                    let album_art_url = album_art_url.clone();
                    let art_tx = mpris_connection_tx.clone();
                    let app_tx = connection_tx.clone();
                    let client_config = self.keys.client_config.clone();
                    tokio::spawn(async move {
                        match plugins::mpris::download_album_art(
                            &device,
                            &player,
                            &album_art_url,
                            &info,
                            client_config,
                        )
                        .await
                        {
                            Ok(local_path) => {
                                let ready = Mpris::TransferringArt {
                                    player,
                                    album_art_url: local_path,
                                    transferring_album_art: false,
                                };
                                let ready =
                                    ConnectionEvent::Mpris((device.device_id.clone(), ready));
                                let _ = app_tx.send(ready.clone());
                                let _ = art_tx.send(ready);
                            }
                            Err(e) => warn!("[mpris] album art download failed: {}", e),
                        }
                    });
                }

                let mpris_event = ConnectionEvent::Mpris((device.device_id.clone(), mpris_packet));
                let _ = connection_tx.send(mpris_event.clone());
                let _ = mpris_connection_tx.send(mpris_event);
            }
            Incoming::MprisRequest(request) => {
                request.received_packet(&device, core_tx, &self.art).await;
            }
            Incoming::Notification(notification) => {
                let payload = payload_info.zip(payload_size);
                notification
                    .received_packet(
                        &device,
                        payload,
                        connection_tx,
                        self.keys.client_config.clone(),
                    )
                    .await;
            }
            Incoming::Ping(ping) => ping.received_packet(&device, core_tx).await,
            Incoming::RunCommand(run_command) => {
                run_command.received_packet(&device, connection_tx).await;
            }
            Incoming::RunCommandRequest(request) => request.received_packet(&device, core_tx).await,
            Incoming::Share(share_request) => {
                // Spawn so the event loop is not blocked during the
                // notification dialog wait + network payload download.
                let transfers = self.transfers.clone();
                let client_config = self.keys.client_config.clone();
                tokio::spawn(async move {
                    if let Err(e) = share_request
                        .receive_share(
                            &device,
                            payload_info.as_ref(),
                            payload_size,
                            connection_tx,
                            &transfers,
                            client_config,
                        )
                        .await
                    {
                        warn!("[share] could not receive shared content: {e}");
                    }
                });
            }
            #[cfg(target_os = "linux")]
            Incoming::SystemVolumeRequest(request) => {
                request.handle(&device, self.volume.get(&device.device_id));
            }
            Incoming::Sftp(reply) => self.storage.deliver(&device.device_id, reply),
            Incoming::Telephony(pkt) => pkt.received_packet(&device, self.call.as_ref()).await,
            Incoming::Ignored => debug!("[dispatch] no handler for {packet_type:?}"),
        }
    }

    /// Send a packet that carries a binary payload (file / album art).
    ///
    /// The packet is enqueued immediately so the phone knows which port to
    /// connect to. The actual TLS accept + byte copy is spawned as a
    /// background task so the event loop is never blocked.
    pub async fn send_payload(
        &self,
        mut packet: crate::Sendable,
        device_writer: &mpsc::UnboundedSender<crate::Sendable>,
        mut payload: impl AsyncRead + Sync + Send + Unpin + 'static,
        payload_size: u64,
        mut progress: Option<FileTransfer>,
    ) {
        let prepared: anyhow::Result<_> = async {
            let server_config = self.keys.server_config.clone();
            let listener = prepare_listener_for_payload()
                .await
                .map_err(anyhow::Error::msg)?;
            let port = listener.local_addr()?.port();
            // The gate checked the packet type; the transfer fields are filled in here.
            packet.set_payload(PacketPayloadTransferInfo { port }, payload_size);
            device_writer.send(packet)?;
            Ok((listener, server_config))
        }
        .await;
        let (listener, server_config) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                warn!("[payload] could not prepare transfer: {error}");
                let result: anyhow::Result<()> = Err(error);
                if let Some(progress) = &mut progress {
                    progress.finish(&result);
                }
                return;
            }
        };

        tokio::spawn(async move {
            let cancel = progress.as_ref().map(FileTransfer::cancel_signal);
            let work = async {
                let (incoming, _) =
                    tokio::time::timeout(std::time::Duration::from_secs(30), listener.accept())
                        .await??;
                let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
                let mut stream = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    acceptor.accept(incoming),
                )
                .await??;
                let expected_size = progress.as_ref().map(|_| payload_size);
                copy_payload(&mut payload, &mut stream, expected_size, progress.as_mut()).await?;
                // A receiver may close immediately after consuming the declared payload.
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), stream.shutdown())
                    .await;
                Ok(())
            };
            let result: anyhow::Result<()> = match cancel {
                Some(cancel) => until_cancelled(cancel, work).await,
                None => work.await,
            };
            if let Some(progress) = &mut progress {
                progress.finish(&result);
            }
            if let Err(error) = result {
                warn!("[payload] transfer failed: {error}");
            }
        });
    }
}

fn decode_quoted_printable(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'='
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
            && let Ok(s) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(byte) = u8::from_str_radix(s, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn unfold_vcard_lines(content: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for line in content.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            // vCard 3.0/4.0 folded line
            current.push_str(line.trim_start());
        } else if current.ends_with('=') {
            // vCard 2.1 QP soft line break
            current.pop();
            current.push_str(line.trim_start());
        } else {
            if !current.is_empty() {
                lines.push(current.clone());
            }
            current = line.to_string();
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Extracts a base64 photo payload from a vCard `PHOTO` property,
/// handling the formats real-world exports actually use:
/// - vCard 2.1/3.0: `PHOTO;ENCODING=BASE64;TYPE=JPEG:<data>`, or the
///   bare-token shorthand `PHOTO;BASE64;JPEG:<data>` some exporters
///   write instead of the full `ENCODING=` form
/// - vCard 4.0: `PHOTO:data:image/jpeg;base64,<data>` — the encoding
///   moved into the value itself as a data URI, no `ENCODING` param at
///   all, which the original implementation didn't account for
///
/// Remote `PHOTO;VALUE=uri:http://...` photos are detected but
/// deliberately not fetched. This is how Google-synced contacts
/// reference their profile photo — confirmed this isn't something
/// official KDE Connect resolves either: its contact sync writes plain
/// vcards consumed by KPeople, with no KAddressBook/Akonadi involved.
/// Richer Google photos on a real Plasma desktop come from a separate,
/// unrelated integration (`kaccounts-mobile`'s direct Google People API
/// sync) that fills the same KPeople merge point — not from anything
/// KDE Connect's vcard transfer does differently. Building an equivalent
/// would mean a full Google OAuth/People-API integration, well beyond
/// this feature; until then, `VcardPhoto::Remote` exists so the caller
/// can log a clear signal distinguishing "phone never sent a photo" from
/// "phone sent a link we don't follow".
fn extract_vcard_photo(prop_upper: &str, value: &str) -> VcardPhoto {
    if let Some(idx) = value.to_uppercase().find("BASE64,") {
        let data = &value[idx + "BASE64,".len()..];
        let stripped: String = data.chars().filter(|c| !c.is_whitespace()).collect();
        if !stripped.is_empty() {
            return VcardPhoto::Inline(stripped);
        }
    }

    let has_base64_param = prop_upper
        .split(';')
        .skip(1)
        .any(|param| matches!(param, "BASE64" | "B" | "ENCODING=BASE64" | "ENCODING=B"));

    if has_base64_param {
        let stripped: String = value.chars().filter(|c| !c.is_whitespace()).collect();
        if !stripped.is_empty() {
            return VcardPhoto::Inline(stripped);
        }
    }

    let value_trim = value.trim();
    if value_trim.starts_with("http://") || value_trim.starts_with("https://") {
        return VcardPhoto::Remote;
    }

    if !value_trim.is_empty() {
        debug!(
            "[contacts] PHOTO present but in an unrecognized format (params: {}, value starts: {:.30})",
            prop_upper, value_trim
        );
        return VcardPhoto::Unrecognized;
    }

    VcardPhoto::None
}

enum VcardPhoto {
    Inline(String),
    Remote,
    Unrecognized,
    None,
}

fn parse_vcard(content: &str) -> (Option<String>, Vec<String>, VcardPhoto) {
    let mut name: Option<String> = None;
    let mut phones: Vec<String> = Vec::new();
    let mut photo = VcardPhoto::None;

    for line in unfold_vcard_lines(content) {
        let line = line.trim().to_string();
        let (prop_part, value_raw) = match line.find(':') {
            Some(pos) => (&line[..pos], &line[pos + 1..]),
            None => continue,
        };
        let prop_upper = prop_part.to_uppercase();
        let is_qp = prop_upper.contains("ENCODING=QUOTED-PRINTABLE");
        let value = if is_qp {
            decode_quoted_printable(value_raw)
        } else {
            value_raw.trim().to_string()
        };
        let prop_name = prop_upper.split(';').next().unwrap_or("").trim();

        if prop_name == "FN" {
            name = Some(value.trim().to_string());
        } else if name.is_none() && prop_name == "N" {
            let parts: Vec<&str> = value.split(';').collect();
            if parts.len() >= 2 {
                let full = format!("{} {}", parts[1].trim(), parts[0].trim())
                    .trim()
                    .to_string();
                if !full.is_empty() {
                    name = Some(full);
                }
            }
        } else if prop_name == "TEL" {
            let phone = value.trim().to_string();
            if !phone.is_empty() {
                phones.push(phone);
            }
        } else if prop_name == "PHOTO" && matches!(photo, VcardPhoto::None) {
            // Keep the first PHOTO line's result — a vcard with multiple
            // PHOTO entries (e.g. a remote ref alongside a cached inline
            // copy) shouldn't let a later, worse one overwrite a usable
            // earlier one, or vice versa silently.
            photo = extract_vcard_photo(&prop_upper, &value);
        }
    }

    (name, phones, photo)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn bodies_decode_into_their_plugin_type() {
        let battery = json!({ "currentCharge": 42, "isCharging": true, "thresholdEvent": 0 });
        assert!(matches!(
            Incoming::decode(&PacketType::Battery, battery),
            Ok(Incoming::Battery(Battery {
                charge: 42,
                is_charging: true,
                ..
            }))
        ));
        assert!(matches!(
            Incoming::decode(&PacketType::Ping, json!({})),
            Ok(Incoming::Ping(Ping { message: None }))
        ));
        assert!(matches!(
            Incoming::decode(&PacketType::Pair, json!({ "pair": true })),
            Ok(Incoming::Ignored)
        ));
        assert!(matches!(
            Incoming::decode(&PacketType::Unknown("kdeconnect.x".into()), json!(1)),
            Ok(Incoming::Ignored)
        ));
    }

    #[test]
    fn a_malformed_body_is_an_error_not_a_silent_drop() {
        let wrong = json!({ "currentCharge": "full", "isCharging": true, "thresholdEvent": 0 });
        assert!(Incoming::decode(&PacketType::Battery, wrong).is_err());
    }

    #[test]
    fn contacts_bodies_keep_android_shape() {
        let uids = json!({ "uids": ["1", "2"], "1": 1700000000, "2": 1700000001 });
        let Ok(Incoming::ContactsUids(ContactsUids { uids })) =
            Incoming::decode(&PacketType::ContactsResponseUidsTimestamps, uids)
        else {
            panic!("uids did not decode");
        };
        assert_eq!(uids, ["1", "2"]);
        assert_eq!(
            serde_json::to_value(ContactsUids { uids }).unwrap(),
            json!({ "uids": ["1", "2"] })
        );

        let card = "BEGIN:VCARD\nFN:Ada\nTEL:+62 811\nEND:VCARD";
        let vcards = json!({ "uids": ["1", "9"], "1": card });
        let Ok(Incoming::ContactsVcards(vcards)) =
            Incoming::decode(&PacketType::ContactsResponseVcards, vcards)
        else {
            panic!("vcards did not decode");
        };
        let (contacts, photos) = vcards.contacts();
        assert_eq!(contacts.len(), 1, "{contacts:?}");
        assert_eq!(contacts.values().next().map(String::as_str), Some("Ada"));
        assert!(photos.is_empty());
    }

    /// Each outgoing body serializes to the JSON the old `json!` code sent.
    #[test]
    fn outgoing_bodies_keep_the_wire_shape() {
        use plugins::{
            notification::{NotificationAction, NotificationReply, NotificationRequest},
            run_command::RunCommandRequest,
            sftp::SftpRequest,
            sms::SmsSend,
        };
        fn wire(body: impl Serialize) -> serde_json::Value {
            serde_json::to_value(body).unwrap()
        }
        assert_eq!(
            wire(NotificationRequest::All(true)),
            json!({ "request": true })
        );
        assert_eq!(
            wire(NotificationRequest::Dismiss("n1".into())),
            json!({ "cancel": "n1" })
        );
        assert_eq!(
            wire(NotificationReply {
                request_reply_id: "r".into(),
                message: "hi".into()
            }),
            json!({ "requestReplyId": "r", "message": "hi" })
        );
        assert_eq!(
            wire(NotificationAction {
                key: "k".into(),
                action: "Reply".into()
            }),
            json!({ "key": "k", "action": "Reply" })
        );
        assert_eq!(
            wire(SmsSend::new("+62", "hi")),
            json!({ "sendSms": true, "addresses": [{ "address": "+62" }], "messageBody": "hi", "version": 2 })
        );
        assert_eq!(
            wire(SftpRequest {
                start_browsing: true
            }),
            json!({ "startBrowsing": true })
        );
        assert_eq!(
            wire(RunCommandRequest {
                key: Some("k".into()),
                ..Default::default()
            }),
            json!({ "key": "k" })
        );
        assert_eq!(
            wire(Clipboard {
                content: "c".into(),
                timestamp: None
            }),
            json!({ "content": "c" })
        );
        assert_eq!(ProtocolPacket::empty(PacketType::Ping).body, json!({}));
    }
}
