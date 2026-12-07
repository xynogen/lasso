//! App state fed by engine events, independent of Slint.
//! The UI adapter turns this into models; tests drive it directly.

mod devices;
mod events;
mod format;
mod media;
mod messages;

pub use devices::DeviceView;
pub use format::{file_uri_to_path, human_size, now_ms, parse_address, relative_time};
pub(crate) use media::media_cache_dir;
pub use media::{Media, shows_in_bar};
pub use messages::{History, HistoryAction, HistoryRequest, SMS_INBOX, SMS_PAGE, phone_key};

use std::collections::{BTreeMap, HashMap};

use kdeconnect_core::{
    device::DeviceId,
    filetransfer::{TransferInfo, TransferKind, TransferState},
    plugins::{notification::Notification, sms::SmsMessage},
};

pub(crate) const WHATSAPP_WEB_NOTICE: &str = "lasso-whatsapp-web:";
pub(crate) const DOWNLOAD_NOTICE: &str = "lasso-download:";

pub(crate) fn is_whatsapp_web_notice(id: Option<&str>) -> bool {
    id.is_some_and(|id| id.starts_with(WHATSAPP_WEB_NOTICE))
}

#[derive(Debug, Default)]
pub struct AppState {
    /// Paired devices first, then nearby ones; ordered by name within a group.
    pub devices: BTreeMap<DeviceId, DeviceView>,
    pub pair_requests: BTreeMap<DeviceId, String>,
    pub media: BTreeMap<DeviceId, Media>,
    pub transfers: Vec<TransferEntry>,
    /// Phone notifications per device, newest first.
    pub notifications: BTreeMap<DeviceId, Vec<Notification>>,
    /// Notifications from this computer's apps, newest first. Not tied to a device.
    pub pc_notifications: Vec<Notification>,
    /// SMS/MMS per device, then per thread, oldest first.
    pub messages: BTreeMap<DeviceId, BTreeMap<i64, Vec<SmsMessage>>>,
    pub(crate) sms_requests: HashMap<DeviceId, Result<std::time::Instant, String>>,
    /// Contact names per device, keyed by `phone_key`.
    pub contacts: BTreeMap<DeviceId, HashMap<String, String>>,
    /// (device, thread) -> date of the newest message opened in Lasso. Reads
    /// done here do not reach the phone, so its `read` flag stays 0.
    pub seen: HashMap<(DeviceId, i64), i64>,
    /// (device, thread) -> history page state, set when Lasso asks the phone for it.
    pub history: HashMap<(DeviceId, i64), History>,
    history_request_id: u64,
    /// The phone folder open on the Files page; `None` when not browsing.
    pub storage: Option<Storage>,
    folder_request_id: u64,
}

/// What changed, so the adapter refreshes only what it must.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changed {
    pub devices: bool,
    pub media: bool,
    pub transfers: bool,
    pub notifications: bool,
    pub messages: bool,
    pub storage: bool,
}

/// Where a transfer row comes from: the KDE Connect engine or a download saved by Lasso.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferSource {
    Phone(TransferKind),
    LocalDownload,
}

impl TransferSource {
    pub fn device(&self) -> Option<&DeviceId> {
        match self {
            Self::Phone(kind) => Some(kind.device()),
            Self::LocalDownload => None,
        }
    }

    pub fn is_download(&self) -> bool {
        match self {
            Self::Phone(kind) => kind.is_download(),
            Self::LocalDownload => true,
        }
    }
}

/// One row in Lasso's transfer list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferEntry {
    pub transfer_id: String,
    pub source: TransferSource,
    pub filename: String,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub path: Option<std::path::PathBuf>,
    pub state: TransferState,
}

impl From<TransferInfo> for TransferEntry {
    fn from(info: TransferInfo) -> Self {
        Self {
            transfer_id: info.transfer_id,
            source: TransferSource::Phone(info.kind),
            filename: info.filename,
            bytes_transferred: info.bytes_transferred,
            total_bytes: info.total_bytes,
            path: info.path,
            state: info.state,
        }
    }
}

/// One device's phone storage, as the Files page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Storage {
    pub device: DeviceId,
    /// Folders entered from the storage roots; the last is on screen. Empty at the roots.
    pub trail: Vec<Place>,
    pub listing: Listing,
}

/// The folder on screen: waiting for the phone, its entries, or why it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    /// The first folder also waits for the phone's server to start.
    Loading(u64),
    Ready(Vec<kdeconnect_core::plugins::sftp::Entry>),
    Failed(String),
}

impl Listing {
    /// The entries on screen; none while loading or after a failure.
    pub fn entries(&self) -> &[kdeconnect_core::plugins::sftp::Entry] {
        match self {
            Self::Ready(entries) => entries,
            Self::Loading(_) | Self::Failed(_) => &[],
        }
    }
}

/// A phone folder: its shown name and its path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Place {
    pub name: String,
    pub path: String,
}

impl Changed {
    pub fn all() -> Self {
        Self {
            devices: true,
            media: true,
            transfers: true,
            notifications: true,
            messages: true,
            storage: true,
        }
    }
}
