use std::collections::HashMap;
use tokio::io::AsyncRead;

use crate::{
    device::{Device, DeviceId, DeviceState, PairState},
    plugins::mpris::{Mpris, MprisRequest},
    plugins::sms::SmsMessages,
    protocol::ProtocolPacket,
};

/// A single command offered by a remote device via the RunCommand plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCommand {
    pub key: String,
    pub name: String,
    pub command: String,
}

pub enum CoreEvent {
    DeviceDiscovered(Device),
    DevicePaired((DeviceId, Device)),
    DevicePairCancelled(DeviceId),
    DevicePairStateChanged((DeviceId, PairState)),
    PacketReceived {
        device: DeviceId,
        packet: ProtocolPacket,
    },
    SendPacket {
        device: DeviceId,
        packet: ProtocolPacket,
    },
    SendPaylod {
        device: DeviceId,
        packet: ProtocolPacket,
        payload: Box<dyn AsyncRead + Sync + Send + Unpin>,
        payload_size: u64,
    },
    Error(String),
}

#[derive(Debug)]
pub enum AppEvent {
    /// Announce ourselves once on the LAN, so paired devices reconnect.
    Broadcasting,
    /// Start (true) or stop looking for devices to pair. Starting announces
    /// us too, so phones answer at once instead of on their next broadcast.
    Scan(bool),
    /// Send our identity to one address (devices broadcasts cannot reach).
    ConnectTo(std::net::SocketAddr),
    Disconnect(DeviceId),
    Pair(DeviceId),
    AcceptPairing(DeviceId),
    RejectPairing(DeviceId),
    Ping((DeviceId, String)),
    Unpair(DeviceId),
    SendFiles((DeviceId, Vec<std::path::PathBuf>)),
    /// Text copied on this computer: sent to every connected device that is paired and has
    /// the clipboard plugin on.
    ShareClipboard(String),
    /// Stop a running upload or download, by `TransferInfo::transfer_id`.
    CancelTransfer(String),
    SendMprisRequest((DeviceId, MprisRequest)),
    SendSms {
        device: DeviceId,
        number: String,
        message: String,
    },
    RequestSmsHistory {
        device: DeviceId,
        thread: i64,
        before: Option<i64>,
        count: u32,
        /// Reports acceptance by the local writer, not a response from the phone.
        queued: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    DismissNotification(DeviceId, String),
    ReplyToNotification {
        device: DeviceId,
        reply_id: String,
        message: String,
    },
    ActivateNotification {
        device: DeviceId,
        id: String,
        action: String,
    },
    FindMyPhone(DeviceId),
    SendPacket(DeviceId, ProtocolPacket),
    BroadcastPacket(ProtocolPacket),
    /// Queue a packet and report whether a live transport writer accepted it.
    SendPacketWithReply(
        DeviceId,
        ProtocolPacket,
        tokio::sync::oneshot::Sender<Result<(), String>>,
    ),
    PushLocalCommands(DeviceId),
    SetPluginEnabled {
        device_id: DeviceId,
        plugin_id: crate::plugin_config::PluginId,
        enabled: bool,
    },
    /// The cover chosen for a player on this computer (by MPRIS identity), or
    /// `None` for no cover. The phone is offered exactly this file.
    LocalArt {
        player: String,
        cover: Option<crate::plugins::local_art::ArtOffer>,
    },
    /// List a folder on the phone; an empty path lists its storage roots. The
    /// answer comes back as `ConnectionEvent::PhoneFolder`.
    ListPhoneFolder {
        device: DeviceId,
        path: String,
        request_id: u64,
    },
    /// Copy a phone file to Downloads; progress arrives as file transfer events.
    DownloadPhoneFile {
        device: DeviceId,
        path: String,
    },
}

#[derive(Debug, Clone)]
pub enum ConnectionEvent {
    ClipboardReceived(String),
    ClipboardConnectReceived {
        content: String,
        timestamp: Option<u64>,
    },
    Connected((DeviceId, Device)),
    DevicePaired((DeviceId, Device)),
    Disconnected(DeviceId),
    StateUpdated((DeviceId, DeviceState)),
    PairStateChanged((DeviceId, PairState)),
    Mpris((DeviceId, Mpris)),
    /// Whether the initial SMS list request was sent, and when its wait ends.
    SmsConversationsRequested(DeviceId, Result<std::time::Instant, String>),
    SmsMessages((DeviceId, SmsMessages)),
    /// Phone number (as written in the vcard) -> contact name.
    ContactsReceived((DeviceId, HashMap<String, String>)),
    /// A shared file was fully saved. Payload is (device_id, local path).
    FileReceived((DeviceId, std::path::PathBuf)),
    SharedTextReceived(DeviceId, String),
    SharedUrlReceived(DeviceId, String),
    PingReceived(DeviceId, crate::plugins::ping::Ping),
    TelephonyReceived(DeviceId, String, crate::plugins::telephony::TelephonyPacket),
    SystemVolumeAvailable(DeviceId),
    SystemVolumeRequested(DeviceId, crate::plugins::systemvolume::SystemVolumeRequest),
    MprisRequested(DeviceId, MprisRequest),
    LocalArtChanged(String, String),
    FileTransferProgress(crate::filetransfer::TransferInfo),
    UpdateTransferProgress(u8),
    /// Phone sent pair:true and is waiting for user decision.
    /// Payload is (device_id, device_name).
    PairingRequested((DeviceId, String)),
    /// Phone sent its command list via kdeconnect.runcommand.
    RunCommandListReceived((DeviceId, Vec<RemoteCommand>)),
    /// A paired device requested a command that this computer already offered.
    LocalCommandRequested(crate::plugins::run_command::LocalCommand),
    /// A phone folder's entries, or the error that stopped the listing.
    PhoneFolder {
        request_id: u64,
        entries: Result<Vec<crate::plugins::sftp::Entry>, String>,
    },
    /// A full-resolution MMS attachment finished downloading to local
    /// cache. Payload is (device_id, filename/unique_identifier, saved
    /// path) — filename doubles as the correlation key since upstream
    /// KDE Connect's `attachment_file` response carries no part_id.
    SmsAttachmentReceived((DeviceId, String, std::path::PathBuf)),
    /// Phone -> base64-encoded photo, extracted from the PHOTO property of
    /// vcards already being parsed for `ContactsReceived`. Kept as base64
    /// the whole way to the UI (same as SMS thumbnails) rather than
    /// decoding here only to re-encode for the D-Bus signal/cache.
    ContactPhotosReceived(HashMap<String, String>),
    /// A phone notification was posted, updated, or removed (`is_cancel`).
    Notification((DeviceId, crate::plugins::notification::Notification)),
    /// A notification icon finished downloading: (device, notification id, local path).
    NotificationIcon((DeviceId, String, String)),
}
