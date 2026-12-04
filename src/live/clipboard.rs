//! Clipboard sync in both directions, like KDE Connect: text copied on this computer goes to
//! the phone, and the phone's copies land here. No button.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use kdeconnect_core::event::AppEvent;
use tokio::sync::watch;

use super::Engine;

/// How often this computer's clipboard is read. Wayland has no change signal for apps without
/// focus, so it is polled.
const POLL: Duration = Duration::from_secs(1);

/// One serial writer. While it is busy, keep only the latest pending copy.
pub(super) fn incoming(
    mut write: impl FnMut(String) + Send + 'static,
) -> watch::Sender<Option<String>> {
    let (sender, mut pending) = watch::channel::<Option<String>>(None);
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        while runtime.block_on(pending.changed()).is_ok() {
            let text = pending.borrow_and_update().clone();
            if let Some(text) = text {
                write(text);
            }
        }
    });
    sender
}

/// Last synchronized text. Keep the lock across clipboard I/O so the poll can't observe a
/// phone write before its echo has been recorded.
#[derive(Clone, Default)]
pub(super) struct ClipboardSync(Arc<Mutex<String>>);

impl ClipboardSync {
    fn last(&self) -> std::sync::MutexGuard<'_, String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn phone_copied(
        &self,
        text: String,
        write: impl FnOnce(&str) -> Result<(), arboard::Error>,
    ) -> Result<(), arboard::Error> {
        let mut last = self.last();
        if !text.is_empty() && *last != text {
            write(&text)?;
            *last = text;
        }
        Ok(())
    }

    /// Text read on this computer. `Some` when it is new and goes to the phone.
    fn here_copied(&self, read: impl FnOnce() -> Option<String>) -> Option<String> {
        let mut last = self.last();
        let text = read()?;
        if text.is_empty() || *last == text {
            return None;
        }
        last.clone_from(&text);
        Some(text)
    }

    /// Put the phone's text on this computer's clipboard. Blocks; call off the UI thread.
    pub(super) fn write_from_phone(&self, text: String) {
        if let Err(e) = self.phone_copied(text, |text| arboard::Clipboard::new()?.set_text(text)) {
            tracing::warn!("cannot copy text from the phone to the clipboard: {e}");
        }
    }

    /// Start sending this computer's new copies to every connected phone. The engine skips
    /// phones that are not paired or have the clipboard plugin off.
    pub(super) fn watch(&self, engine: Engine) {
        let sync = self.clone();
        tokio::task::spawn_blocking(move || {
            // The first read only records what is there: an old copy is not sent.
            let mut clipboard = None;
            let mut first = true;
            while !engine.is_closed() {
                if clipboard.is_none() {
                    clipboard = arboard::Clipboard::new()
                        .inspect_err(|e| tracing::warn!("cannot open the clipboard: {e}"))
                        .ok();
                }
                // ponytail: text only; arboard skips sources that offer other text types.
                if let Some(text) =
                    sync.here_copied(|| clipboard.as_mut().and_then(|c| c.get_text().ok()))
                    && !first
                    && engine.send(AppEvent::ShareClipboard(text)).is_err()
                {
                    return; // The engine is gone.
                }
                first = false;
                std::thread::sleep(POLL);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_phone_writes_keep_only_the_latest_pending_copy() {
        let (written, observed) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let timeout = Duration::from_secs(2);
        let pending = incoming(move |text| {
            let first = text == "first";
            written.send(text).unwrap();
            if first {
                blocked.recv_timeout(timeout).unwrap();
            }
        });

        pending.send(Some("first".into())).unwrap();
        assert_eq!(observed.recv_timeout(timeout).unwrap(), "first");
        pending.send(Some("stale".into())).unwrap();
        pending.send(Some("latest".into())).unwrap();
        drop(pending);
        release.send(()).unwrap();
        assert_eq!(observed.recv_timeout(timeout).unwrap(), "latest");
        assert_eq!(
            observed.recv_timeout(timeout),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn a_failed_phone_write_can_be_retried_without_echo() {
        let sync = ClipboardSync::default();
        assert_eq!(
            sync.here_copied(|| Some("local".into())),
            Some("local".into())
        );
        assert!(
            sync.phone_copied("from phone".into(), |_| Err(
                arboard::Error::ClipboardOccupied
            ))
            .is_err()
        );
        assert_eq!(sync.here_copied(|| Some("local".into())), None);
        sync.phone_copied("from phone".into(), |text| {
            assert_eq!(text, "from phone");
            Ok(())
        })
        .unwrap();
        assert_eq!(
            sync.here_copied(|| Some("from phone".into())),
            None,
            "no echo"
        );
        sync.phone_copied("from phone".into(), |_| panic!("already here"))
            .unwrap();
    }

    #[test]
    fn only_new_text_from_here_goes_to_the_phone() {
        let sync = ClipboardSync::default();
        assert_eq!(sync.here_copied(|| Some("a".into())), Some("a".into()));
        assert_eq!(sync.here_copied(|| Some("a".into())), None);
        assert_eq!(
            sync.here_copied(|| Some(String::new())),
            None,
            "empty is never sent"
        );
        assert_eq!(sync.here_copied(|| Some("b".into())), Some("b".into()));
        sync.phone_copied(String::new(), |_| panic!("empty is never written"))
            .unwrap();
    }
}
