use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use pin_project::pin_project;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch},
    time::{Duration, Interval, interval},
};

use crate::{device::DeviceId, event::ConnectionEvent};

#[pin_project]
pub(crate) struct TransferAdapter<R: AsyncRead> {
    #[pin]
    inner: R,
    transfer_interval: Interval,
    transfer_bytes: usize,
    total_size: u64,
    processed_percent: u8,
    pub(crate) notify_tx: mpsc::UnboundedSender<ConnectionEvent>,
}

impl<R: AsyncRead> TransferAdapter<R> {
    pub fn new(
        inner: R,
        total_size: u64,
        connection_tx: mpsc::UnboundedSender<ConnectionEvent>,
    ) -> Self {
        Self {
            inner,
            transfer_interval: interval(Duration::from_millis(100)),
            transfer_bytes: 0,
            total_size,
            processed_percent: 0,
            notify_tx: connection_tx,
        }
    }
}

impl<R: AsyncRead> AsyncRead for TransferAdapter<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.project();
        let before = buf.filled().len();
        let result = this.inner.poll_read(cx, buf);
        let filled_len = buf.filled().len() - before;

        *this.transfer_bytes += filled_len;
        *this.processed_percent =
            calculate_progress(*this.transfer_bytes as f64, *this.total_size as f64);

        // Emit 100% immediately on EOF (zero-byte read) so small/fast
        // transfers always surface a completion update regardless of the
        // 100 ms ticker cadence.
        if matches!(result, std::task::Poll::Ready(Ok(()))) && filled_len == 0 {
            send_progress(100, this.notify_tx.clone());
            return result;
        }

        match this.transfer_interval.poll_tick(cx) {
            std::task::Poll::Pending => {}
            std::task::Poll::Ready(_) => {
                send_progress(*this.processed_percent, this.notify_tx.clone());
            }
        }

        result
    }
}

fn calculate_progress(transferred: f64, total: f64) -> u8 {
    if total > 0.0 && transferred > 0.0 {
        (transferred / total * 100.0).round().min(100.0) as u8
    } else {
        0
    }
}

pub(crate) fn send_progress(percent: u8, notify_tx: mpsc::UnboundedSender<ConnectionEvent>) {
    let _ = notify_tx.send(ConnectionEvent::UpdateTransferProgress(percent));
}

/// How the file moves between the desktop and a phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferKind {
    UploadToPhone(DeviceId),
    DownloadFromPhone {
        device: DeviceId,
        source_path: Option<String>,
    },
}

impl TransferKind {
    pub fn device(&self) -> &DeviceId {
        match self {
            Self::UploadToPhone(device) | Self::DownloadFromPhone { device, .. } => device,
        }
    }

    pub fn is_download(&self) -> bool {
        matches!(self, Self::DownloadFromPhone { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    Transferring,
    Completed,
    Cancelled,
    Failed(String),
}

/// Progress reported to the app for one file.
#[derive(Debug, Clone)]
pub struct TransferInfo {
    pub transfer_id: String,
    pub kind: TransferKind,
    pub filename: String,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    /// Local path: the source file for uploads, the saved file for downloads
    /// (set once it is published).
    pub path: Option<PathBuf>,
    pub state: TransferState,
}

/// Cancel switches of the transfers still running, by `transfer_id`. A clone shares the table.
#[derive(Clone, Default)]
pub struct Transfers(Arc<Mutex<HashMap<String, watch::Sender<bool>>>>);

impl Transfers {
    fn table(&self) -> std::sync::MutexGuard<'_, HashMap<String, watch::Sender<bool>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Stop a running transfer. Returns false when it already ended.
    pub fn cancel(&self, transfer_id: &str) -> bool {
        self.table()
            .get(transfer_id)
            .is_some_and(|switch| switch.send(true).is_ok())
    }

    pub(crate) fn cancel_all(&self) {
        for switch in self.table().values() {
            let _ = switch.send(true);
        }
    }
}

pub(crate) struct FileTransfer {
    progress: TransferInfo,
    events: mpsc::UnboundedSender<ConnectionEvent>,
    last_update: Instant,
    cancel: watch::Receiver<bool>,
    transfers: Transfers,
}

impl FileTransfer {
    pub fn new(
        kind: TransferKind,
        filename: &str,
        total_bytes: u64,
        events: mpsc::UnboundedSender<ConnectionEvent>,
        transfers: &Transfers,
    ) -> Self {
        let transfer_id = uuid::Uuid::new_v4().to_string();
        let (switch, cancel) = watch::channel(false);
        transfers.table().insert(transfer_id.clone(), switch);
        let transfer = Self {
            progress: TransferInfo {
                transfer_id,
                kind,
                filename: filename.to_owned(),
                bytes_transferred: 0,
                total_bytes,
                path: None,
                state: TransferState::Transferring,
            },
            events,
            last_update: Instant::now(),
            cancel,
            transfers: transfers.clone(),
        };
        transfer.report();
        transfer
    }

    fn report(&self) {
        let _ = self
            .events
            .send(ConnectionEvent::FileTransferProgress(self.progress.clone()));
        let percent = if self.progress.state == TransferState::Transferring {
            ((u128::from(self.progress.bytes_transferred) * 100)
                / u128::from(self.progress.total_bytes.max(1)))
            .min(99) as u8
        } else {
            100
        };
        send_progress(percent, self.events.clone());
    }

    fn advance(&mut self, bytes: u64) {
        self.progress.bytes_transferred += bytes;
        if self.last_update.elapsed() >= Duration::from_millis(100) {
            self.report();
            self.last_update = Instant::now();
        }
    }

    /// The switch to watch while waiting on the network; see [`until_cancelled`].
    pub fn cancel_signal(&self) -> watch::Receiver<bool> {
        self.cancel.clone()
    }

    pub fn finish<T>(&mut self, result: &anyhow::Result<T>) {
        if self.progress.state != TransferState::Transferring {
            return;
        }
        self.progress.state = match result {
            Ok(_) => TransferState::Completed,
            Err(_) if *self.cancel.borrow() => TransferState::Cancelled,
            Err(error) => TransferState::Failed(error.to_string()),
        };
        self.report();
    }

    pub fn set_path(&mut self, path: &Path) {
        self.progress.path = Some(path.to_owned());
    }
}

impl Drop for FileTransfer {
    fn drop(&mut self) {
        if self.progress.state == TransferState::Transferring {
            self.finish(&Err::<(), _>(anyhow::anyhow!(
                "The transfer stopped before it finished."
            )));
        }
        self.transfers.table().remove(&self.progress.transfer_id);
    }
}

#[test]
fn dropping_an_unfinished_transfer_reports_one_terminal_status_and_keeps_native_paths() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let transfers = Transfers::default();
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        Path::new(std::ffi::OsStr::from_bytes(b"/tmp/non-utf8-\xff/file"))
    };
    #[cfg(not(unix))]
    let path = Path::new("file");
    for cancelled in [false, true] {
        let mut transfer = FileTransfer::new(
            TransferKind::UploadToPhone(DeviceId("phone".into())),
            "file",
            1,
            tx.clone(),
            &transfers,
        );
        let id = transfer.progress.transfer_id.clone();
        transfer.set_path(path);
        if cancelled {
            assert!(transfers.cancel(&id));
        }
        drop(transfer);
        let statuses: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                ConnectionEvent::FileTransferProgress(info) => Some(info),
                _ => None,
            })
            .collect();
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].state, TransferState::Transferring);
        assert_eq!(statuses[1].path.as_deref(), Some(path));
        if cancelled {
            assert_eq!(statuses[1].state, TransferState::Cancelled);
        } else {
            assert!(matches!(statuses[1].state, TransferState::Failed(_)));
        }
        assert!(!transfers.cancel(&id));
    }
}

/// Run `work` until it ends or the user cancels the transfer.
pub(crate) async fn until_cancelled<T>(
    mut cancel: watch::Receiver<bool>,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::select! {
        result = work => result,
        _ = cancel.wait_for(|cancelled| *cancelled) => anyhow::bail!("Cancelled"),
    }
}

pub(crate) async fn copy_payload(
    input: impl AsyncRead + Unpin,
    output: &mut (impl AsyncWrite + Unpin),
    expected_size: Option<u64>,
    mut progress: Option<&mut FileTransfer>,
) -> anyhow::Result<()> {
    let cancel = progress.as_ref().map(|p| p.cancel_signal());
    let copy = async {
        let mut input = input.take(expected_size.unwrap_or(u64::MAX));
        let mut buffer = vec![0u8; 64 * 1024];
        let mut received = 0u64;
        loop {
            let bytes =
                tokio::time::timeout(Duration::from_secs(30), input.read(&mut buffer)).await??;
            if bytes == 0 {
                break;
            }
            tokio::time::timeout(Duration::from_secs(30), output.write_all(&buffer[..bytes]))
                .await??;
            received += bytes as u64;
            if let Some(progress) = progress.as_deref_mut() {
                progress.advance(bytes as u64);
            }
        }
        anyhow::ensure!(
            expected_size.is_none_or(|size| received == size),
            "Incomplete payload: received {received} bytes, expected {expected_size:?}"
        );
        tokio::time::timeout(Duration::from_secs(30), output.flush()).await??;
        Ok(())
    };
    match cancel {
        Some(cancel) => until_cancelled(cancel, copy).await,
        None => copy.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_files_are_identifiable_and_truncation_fails() {
        let (events, mut received) = mpsc::unbounded_channel();
        let transfers = Transfers::default();
        let mut first = FileTransfer::new(
            TransferKind::DownloadFromPhone {
                device: DeviceId("device-a".into()),
                source_path: Some("/DCIM/same.txt".into()),
            },
            "same.txt",
            4,
            events.clone(),
            &transfers,
        );
        let mut second = FileTransfer::new(
            TransferKind::UploadToPhone(DeviceId("device-a".into())),
            "same.txt",
            3,
            events,
            &transfers,
        );
        assert_ne!(first.progress.transfer_id, second.progress.transfer_id);
        let ConnectionEvent::FileTransferProgress(started) = received.try_recv().unwrap() else {
            panic!("expected initial transfer progress")
        };
        assert!(
            matches!(&started.kind, TransferKind::DownloadFromPhone { source_path: Some(path), .. } if path == "/DCIM/same.txt")
        );
        let partial = copy_payload(&b"abc"[..], &mut Vec::new(), Some(4), Some(&mut first)).await;
        first.finish(&partial);
        let complete = copy_payload(&b"abc"[..], &mut Vec::new(), Some(3), Some(&mut second)).await;
        second.finish(&complete);
        let mut finished = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let ConnectionEvent::FileTransferProgress(progress) = event
                && progress.state != TransferState::Transferring
            {
                finished.push(progress);
            }
        }
        assert_eq!(finished.len(), 2);
        assert_eq!(finished[0].kind.device(), &DeviceId("device-a".into()));
        assert_eq!(finished[0].filename, "same.txt");
        assert_eq!(finished[0].kind, started.kind);
        assert_eq!(finished[0].bytes_transferred, 3);
        assert!(matches!(&finished[0].state, TransferState::Failed(error) if !error.is_empty()));
        assert!(finished[0].kind.is_download());
        assert!(!finished[1].kind.is_download());
        assert_eq!(finished[1].bytes_transferred, 3);
        assert_eq!(finished[1].state, TransferState::Completed);
    }

    #[tokio::test]
    async fn a_cancelled_transfer_stops_and_says_so() {
        let (events, mut received) = mpsc::unbounded_channel();
        let transfers = Transfers::default();
        let mut transfer = FileTransfer::new(
            TransferKind::UploadToPhone(DeviceId("d".into())),
            "big.bin",
            10,
            events,
            &transfers,
        );
        let id = transfer.progress.transfer_id.clone();
        // A sender that never delivers: only the cancel can end the copy.
        let (stalled, _keep_open) = tokio::io::duplex(1);
        let cancel = transfers.clone();
        tokio::spawn(async move { assert!(cancel.cancel(&id)) });
        let result = copy_payload(stalled, &mut Vec::new(), Some(10), Some(&mut transfer)).await;
        transfer.finish(&result);
        let id = transfer.progress.transfer_id.clone();
        drop(transfer);
        assert!(!transfers.cancel(&id), "an ended transfer leaves the table");
        let mut last = None;
        while let Ok(event) = received.try_recv() {
            if let ConnectionEvent::FileTransferProgress(p) = event {
                last = Some(p);
            }
        }
        let last = last.unwrap();
        assert_eq!(last.state, TransferState::Cancelled);
    }
}
