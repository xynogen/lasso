//! Phone storage, read over the phone's own SFTP server without mounting anything.
//!
//! Lazy: nothing happens until the app lists a folder. The first request asks the
//! phone to start its server (`kdeconnect.sftp.request`), waits for the login it
//! sends back (`kdeconnect.sftp`), and opens one SSH session. Later requests reuse
//! that session, so a folder costs one SFTP round trip. A session idle for
//! [`IDLE`] closes, and so does a device's session when it disconnects.
//!
//! The phone's SSH server uses the key of its pairing certificate, so the server
//! key is checked against that certificate: only the paired phone gets the
//! password, even if someone else answers on its address.

use std::{
    collections::HashMap,
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use russh::{
    client,
    keys::{
        PublicKey,
        ssh_key::public::{EcdsaPublicKey, KeyData},
    },
};
use russh_sftp::client::SftpSession;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tracing::{debug, info, warn};

use crate::{
    device::DeviceId,
    filetransfer::{FileTransfer, copy_payload},
    plugins::share::{download_dir, persist_received, validate_filename},
};

/// How long the phone may take to start its server and send the login.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
/// A session nobody used for this long is closed; the next request reopens it.
const IDLE: Duration = Duration::from_secs(60);

/// Outgoing `kdeconnect.sftp.request`: ask the phone to start its SFTP server.
#[derive(Serialize, Clone, Copy, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SftpRequest {
    pub start_browsing: bool,
}

/// Incoming `kdeconnect.sftp`. Android sends the login after a request, an
/// `errorMessage` when it cannot serve (no storage permission, no IP), and
/// `serverRunning: false` when the plugin loads.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum SftpReply {
    Server(SftpServer),
    Error {
        #[serde(rename = "errorMessage")]
        error_message: String,
    },
    Status {
        #[serde(rename = "serverRunning")]
        server_running: bool,
    },
}

/// The phone's SFTP login. `ip` is ignored: Lasso connects to the address of the
/// paired connection, so a phone cannot point it at another host.
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SftpServer {
    pub port: u16,
    pub user: String,
    pub password: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub multi_paths: Vec<String>,
    #[serde(default)]
    pub path_names: Vec<String>,
}

/// Hand-written so the one-time password never reaches a log.
impl std::fmt::Debug for SftpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SftpServer")
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &"<hidden>")
            .field("multi_paths", &self.multi_paths)
            .finish()
    }
}

impl SftpServer {
    /// The storage roots the phone shares (internal storage, SD card), by name.
    fn roots(&self) -> Vec<Entry> {
        let mut roots: Vec<Entry> = self
            .multi_paths
            .iter()
            .enumerate()
            .map(|(i, path)| Entry {
                name: self
                    .path_names
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| path.clone()),
                path: path.clone(),
                is_dir: true,
                size: 0,
                modified: None,
            })
            .collect();
        if roots.is_empty() {
            let path = self.path.clone().unwrap_or_else(|| "/".into());
            roots.push(Entry {
                name: path.clone(),
                path,
                is_dir: true,
                size: 0,
                modified: None,
            });
        }
        roots
    }
}

/// One file or folder on the phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// Full path on the phone; pass it back to list a folder or download a file.
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub modified: Option<u64>,
}

/// What a session needs to know about the phone, taken from the paired link.
#[derive(Clone)]
pub struct Phone {
    pub id: DeviceId,
    pub ip: IpAddr,
    /// DER certificate of the paired connection.
    pub certificate: Vec<u8>,
}

/// Phone storage sessions, one per device. Cheap to clone; clones share them.
#[derive(Clone, Default)]
pub struct Storage(Arc<Inner>);

#[derive(Default)]
struct Inner {
    slots: Mutex<HashMap<DeviceId, Arc<AsyncMutex<Slot>>>>,
    /// A request waiting for the phone's `kdeconnect.sftp` answer.
    waiting: Mutex<HashMap<DeviceId, oneshot::Sender<Result<SftpServer, String>>>>,
}

#[derive(Default)]
struct Slot {
    open: Option<Arc<Session>>,
    /// Bumped on each use; the idle timer closes the session only if unchanged.
    uses: u64,
}

struct Session {
    sftp: SftpSession,
    roots: Vec<Entry>,
    /// Keeps the SSH connection open while the SFTP channel is in use.
    ssh: client::Handle<PairedKey>,
}

impl Storage {
    /// The phone's answer to a request. Unasked answers are dropped.
    pub fn deliver(&self, device: &DeviceId, reply: SftpReply) {
        let answer = match reply {
            SftpReply::Server(server) => Ok(server),
            SftpReply::Error { error_message } => Err(error_message),
            SftpReply::Status { server_running } => {
                debug!("[sftp] {device} server running: {server_running}");
                return;
            }
        };
        let waiter = lock(&self.0.waiting).remove(device);
        match waiter {
            Some(waiter) => {
                let _ = waiter.send(answer);
            }
            None => debug!("[sftp] unasked answer from {device}"),
        }
    }

    /// Close the device's session (disconnect, unpair).
    pub fn forget(&self, device: &DeviceId) {
        lock(&self.0.slots).remove(device);
        lock(&self.0.waiting).remove(device);
    }

    /// A folder's entries, folders first, then by name. An empty `path` lists the
    /// storage roots. `ask` sends the start request to the phone.
    pub async fn list(
        &self,
        phone: &Phone,
        path: &str,
        ask: impl FnOnce(),
    ) -> anyhow::Result<Vec<Entry>> {
        let session = self.session(phone, ask).await?;
        if path.is_empty() {
            return Ok(session.roots.clone());
        }
        let mut entries: Vec<Entry> = session
            .sftp
            .read_dir(path)
            .await?
            .filter(|e| e.file_name() != "." && e.file_name() != "..")
            .map(|e| {
                let meta = e.metadata();
                Entry {
                    path: join(path, &e.file_name()),
                    name: e.file_name(),
                    is_dir: meta.is_dir(),
                    size: meta.len(),
                    modified: meta.mtime.map(u64::from),
                }
            })
            .collect();
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    /// Copy a phone file to Downloads, reporting progress on `progress` (which
    /// also carries the cancel switch). Returns the saved path.
    pub(crate) async fn download(
        &self,
        phone: &Phone,
        path: &str,
        progress: &mut FileTransfer,
        ask: impl FnOnce(),
    ) -> anyhow::Result<PathBuf> {
        let name = path.rsplit('/').next().unwrap_or_default();
        validate_filename(name)?;
        let session = self.session(phone, ask).await?;
        let file = session.sftp.open(path).await?;
        let dir = download_dir();
        tokio::fs::create_dir_all(&dir).await?;
        let temporary = tempfile::Builder::new()
            .prefix(".kdeconnect-")
            .tempfile_in(&dir)?;
        let mut out = tokio::fs::File::create(temporary.path()).await?;
        copy_payload(file, &mut out, None, Some(progress)).await?;
        let saved = persist_received(temporary, &dir, name)?;
        info!("[sftp] saved {path} to {}", saved.display());
        Ok(saved)
    }

    /// The device's open session, or a new one. Concurrent callers share one connect.
    async fn session(&self, phone: &Phone, ask: impl FnOnce()) -> anyhow::Result<Arc<Session>> {
        let slot = lock(&self.0.slots)
            .entry(phone.id.clone())
            .or_default()
            .clone();
        let mut guard = slot.lock().await;
        guard.uses += 1;
        let session = match &guard.open {
            Some(open) if !open.ssh.is_closed() => open.clone(),
            _ => {
                let open = Arc::new(self.open(phone, ask).await?);
                guard.open = Some(open.clone());
                open
            }
        };
        let uses = guard.uses;
        drop(guard);
        tokio::spawn(async move {
            tokio::time::sleep(IDLE).await;
            let mut guard = slot.lock().await;
            if guard.uses == uses && guard.open.take().is_some() {
                debug!("[sftp] closed an idle session");
            }
        });
        Ok(session)
    }

    async fn open(&self, phone: &Phone, ask: impl FnOnce()) -> anyhow::Result<Session> {
        let (tx, rx) = oneshot::channel();
        lock(&self.0.waiting).insert(phone.id.clone(), tx);
        ask();
        let server = match tokio::time::timeout(ANSWER_TIMEOUT, rx).await {
            Ok(Ok(answer)) => answer.map_err(anyhow::Error::msg)?,
            Ok(Err(_)) => anyhow::bail!("The phone disconnected"),
            Err(_) => {
                lock(&self.0.waiting).remove(&phone.id);
                anyhow::bail!("The phone did not answer. Is file access allowed in KDE Connect?")
            }
        };
        let config = Arc::new(client::Config::default());
        let key = PairedKey {
            certificate: phone.certificate.clone(),
        };
        let mut ssh = client::connect(config, (phone.ip, server.port), key).await?;
        let auth = ssh
            .authenticate_password(server.user.clone(), server.password.clone())
            .await?;
        anyhow::ensure!(auth.success(), "The phone refused the login");
        let channel = ssh.channel_open_session().await?;
        channel.request_subsystem(true, "sftp").await?;
        let sftp = SftpSession::new(channel.into_stream()).await?;
        info!("[sftp] session open for {}", phone.id);
        Ok(Session {
            sftp,
            roots: server.roots(),
            ssh,
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

/// Accepts only the SSH server key of the paired phone's certificate.
struct PairedKey {
    certificate: Vec<u8>,
}

impl client::Handler for PairedKey {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let ok = same_key(key, &self.certificate);
        if !ok {
            warn!("[sftp] server key does not match the paired certificate");
        }
        Ok(ok)
    }
}

/// True when `key` is the public key inside the DER certificate.
fn same_key(key: &PublicKey, certificate: &[u8]) -> bool {
    use x509_parser::public_key::PublicKey as X509Key;
    let Ok((_, cert)) = x509_parser::parse_x509_certificate(certificate) else {
        return false;
    };
    let Ok(spki) = cert.public_key().parsed() else {
        return false;
    };
    fn digits(bytes: &[u8]) -> &[u8] {
        let start = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
        &bytes[start..]
    }
    match (key.key_data(), spki) {
        (KeyData::Ecdsa(ec @ EcdsaPublicKey::NistP256(_)), X509Key::EC(point)) => {
            ec.as_sec1_bytes() == point.data()
        }
        (KeyData::Rsa(rsa), X509Key::RSA(x509)) => {
            digits(rsa.n().as_bytes()) == digits(x509.modulus)
                && digits(rsa.e().as_bytes()) == digits(x509.exponent)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p256() -> (rcgen::KeyPair, Vec<u8>) {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["phone".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        (key, cert.der().to_vec())
    }

    fn ssh_key(key: &rcgen::KeyPair) -> PublicKey {
        KeyData::Ecdsa(EcdsaPublicKey::from_sec1_bytes(key.public_key_raw()).unwrap()).into()
    }

    /// The password goes only to the phone that owns the paired certificate.
    #[test]
    fn only_the_paired_phones_key_is_accepted() {
        let (phone, certificate) = p256();
        let (stranger, _) = p256();
        assert!(same_key(&ssh_key(&phone), &certificate));
        assert!(!same_key(&ssh_key(&stranger), &certificate));
        assert!(!same_key(&ssh_key(&phone), b"not a certificate"));
    }

    #[test]
    fn android_replies_decode() {
        let reply = |json| serde_json::from_value::<SftpReply>(json).unwrap();
        assert!(matches!(
            reply(serde_json::json!({ "serverRunning": false })),
            SftpReply::Status {
                server_running: false
            }
        ));
        assert!(matches!(
            reply(serde_json::json!({ "errorMessage": "Permissions missing" })),
            SftpReply::Error { .. }
        ));
        let SftpReply::Server(server) = reply(serde_json::json!({
            "ip": "10.0.0.2", "port": 1739, "user": "kdeconnect", "password": "secret",
            "path": "/", "multiPaths": ["/storage/emulated/0", "/storage/1234"],
            "pathNames": ["Internal storage", "SD card"]
        })) else {
            panic!("not a server login");
        };
        assert!(!format!("{:?}", SftpReply::Server(server.clone())).contains("secret"));
        let roots = server.roots();
        assert_eq!(roots[1].name, "SD card");
        assert_eq!(roots[1].path, "/storage/1234");
    }

    #[test]
    fn a_login_without_multi_paths_uses_its_path() {
        let server: SftpServer = serde_json::from_value(serde_json::json!({
            "port": 1739, "user": "kdeconnect", "password": "p", "path": "/sdcard"
        }))
        .unwrap();
        assert_eq!(server.roots()[0].path, "/sdcard");
        assert_eq!(join("/sdcard/", "a.jpg"), "/sdcard/a.jpg");
    }

    #[tokio::test]
    async fn an_answer_reaches_only_the_request_waiting_for_it() {
        let storage = Storage::default();
        let phone = DeviceId("p".into());
        let (tx, rx) = oneshot::channel();
        lock(&storage.0.waiting).insert(phone.clone(), tx);
        storage.deliver(
            &phone,
            SftpReply::Status {
                server_running: true,
            },
        );
        storage.deliver(
            &phone,
            SftpReply::Error {
                error_message: "no permission".into(),
            },
        );
        assert_eq!(rx.await.unwrap().unwrap_err(), "no permission");
        storage.deliver(
            &phone,
            SftpReply::Error {
                error_message: "late".into(),
            },
        );
    }
}
