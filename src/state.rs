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
    filetransfer::TransferInfo,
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
    pub devices: BTreeMap<String, DeviceView>,
    pub pair_requests: BTreeMap<String, String>,
    pub media: BTreeMap<String, Media>,
    pub transfers: Vec<TransferInfo>,
    /// Phone notifications per device, newest first.
    pub notifications: BTreeMap<String, Vec<Notification>>,
    /// Notifications from this computer's apps, newest first. Not tied to a device.
    pub pc_notifications: Vec<Notification>,
    /// SMS/MMS per device, then per thread, oldest first.
    pub messages: BTreeMap<String, BTreeMap<i64, Vec<SmsMessage>>>,
    /// Contact names per device, keyed by `phone_key`.
    pub contacts: BTreeMap<String, HashMap<String, String>>,
    /// (device, thread) -> date of the newest message opened in Lasso. Reads
    /// done here do not reach the phone, so its `read` flag stays 0.
    pub seen: HashMap<(String, i64), i64>,
    /// (device, thread) -> history page state, set when Lasso asks the phone for it.
    pub history: HashMap<(String, i64), History>,
    history_request_id: u64,
    /// The phone folder open on the Files page; `None` when not browsing.
    pub storage: Option<Storage>,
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

/// One device's phone storage, as the Files page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Storage {
    pub device: String,
    /// Folders entered from the storage roots; the last is on screen. Empty at the roots.
    pub trail: Vec<Place>,
    pub listing: Listing,
}

/// The folder on screen: waiting for the phone, its entries, or why it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    /// The first folder also waits for the phone's server to start.
    Loading,
    Ready(Vec<kdeconnect_core::plugins::sftp::Entry>),
    Failed(String),
}

impl Listing {
    /// The entries on screen; none while loading or after a failure.
    pub fn entries(&self) -> &[kdeconnect_core::plugins::sftp::Entry] {
        match self {
            Self::Ready(entries) => entries,
            Self::Loading | Self::Failed(_) => &[],
        }
    }
}

/// A phone folder: its shown name and its path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Place {
    pub name: String,
    pub path: String,
}

impl Storage {
    /// The folder on screen; empty for the list of storage roots.
    pub fn path(&self) -> &str {
        self.trail.last().map_or("", |p| p.path.as_str())
    }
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
