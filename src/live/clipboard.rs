//! Clipboard sync in both directions, like KDE Connect: text copied on this computer goes to
//! the phone, and the phone's copies land here. No button.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use kdeconnect_core::event::AppEvent;

use super::Engine;

/// How often this computer's clipboard is read. Wayland has no change signal for apps without
/// focus, so it is polled.
const POLL: Duration = Duration::from_secs(1);

/// The last text both sides agree on. A copy from the phone is written here first, so the
/// poll does not send it straight back.
#[derive(Clone, Default)]
pub(super) struct ClipboardSync(Arc<Mutex<String>>);

impl ClipboardSync {
    fn last(&self) -> std::sync::MutexGuard<'_, String> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Text the phone sent. True when it differs from what is here and must be written.
    fn phone_copied(&self, text: &str) -> bool {
        let mut last = self.last();
        if text.is_empty() || *last == text {
            return false;
        }
        text.clone_into(&mut last);
        true
    }

    /// Text read on this computer. `Some` when it is new and goes to the phone.
    fn here_copied(&self, text: String) -> Option<String> {
        let mut last = self.last();
        if text.is_empty() || *last == text {
            return None;
        }
        last.clone_from(&text);
        Some(text)
    }

    /// Put the phone's text on this computer's clipboard. Blocks; call off the UI thread.
    pub(super) fn write_from_phone(&self, text: String) {
        if !self.phone_copied(&text) {
            return;
        }
        if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
            tracing::warn!("cannot write phone clipboard: {e}");
        }
    }

    /// Start sending this computer's new copies to every connected phone. The engine skips
    /// phones that are not paired or have the clipboard plugin off.
    pub(super) fn watch(&self, engine: Engine) {
        let sync = self.clone();
        let spawned = std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || {
                // The first read only records what is there: an old copy is not sent.
                let mut clipboard = None;
                let mut first = true;
                loop {
                    if clipboard.is_none() {
                        clipboard = arboard::Clipboard::new()
                            .inspect_err(|e| tracing::warn!("cannot open the clipboard: {e}"))
                            .ok();
                    }
                    // ponytail: text only; arboard skips sources that offer other text types.
                    let text = clipboard.as_mut().and_then(|c| c.get_text().ok());
                    if let Some(text) = text.and_then(|t| sync.here_copied(t))
                        && !first
                        && engine.send(AppEvent::ShareClipboard(text)).is_err()
                    {
                        return; // The engine is gone.
                    }
                    first = false;
                    std::thread::sleep(POLL);
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("cannot start clipboard sync: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_from_the_phone_is_not_sent_back() {
        let sync = ClipboardSync::default();
        assert!(sync.phone_copied("from phone"));
        assert_eq!(sync.here_copied("from phone".into()), None, "no echo");
        assert!(!sync.phone_copied("from phone"), "already here");
    }

    #[test]
    fn only_new_text_from_here_goes_to_the_phone() {
        let sync = ClipboardSync::default();
        assert_eq!(sync.here_copied("a".into()), Some("a".into()));
        assert_eq!(sync.here_copied("a".into()), None);
        assert_eq!(sync.here_copied(String::new()), None, "empty is never sent");
        assert_eq!(sync.here_copied("b".into()), Some("b".into()));
        assert!(!sync.phone_copied(""), "empty is never written");
    }
}
