//! The cover the phone sees for a player on this computer. The app decides the
//! cover (player file or lookup) and publishes it here, so the phone gets the
//! same image the window shows.
//!
//! The phone caches covers by URL (`AlbumArtCache.kt`), and asks this computer
//! for `file`/`kdeconnect` URLs. So the URL is derived from the file's bytes:
//! new bytes give a new URL, and no path on this computer is revealed.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock},
};

const URL_PREFIX: &str = "kdeconnect://lasso-art/";

/// One player's cover: the file to send and the URL the phone knows it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtOffer {
    pub path: PathBuf,
    pub url: String,
}

impl ArtOffer {
    /// `None` when the file cannot be read.
    pub fn of(path: PathBuf) -> Option<Self> {
        let bytes = std::fs::read(&path)
            .inspect_err(|e| tracing::debug!("[mpris] cover {} unreadable: {e}", path.display()))
            .ok()?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        let url = format!("{URL_PREFIX}{:016x}", hasher.finish());
        Some(Self { path, url })
    }
}

/// Covers on offer, by MPRIS player identity (the name the phone uses).
/// Shared between the event loop (writer) and the MPRIS thread (reader).
#[derive(Clone, Default)]
pub struct LocalArt(Arc<RwLock<HashMap<String, ArtOffer>>>);

impl LocalArt {
    /// Set or clear a player's cover. Returns whether the offer changed.
    pub fn set(&self, player: &str, cover: Option<&Path>) -> bool {
        let offer = cover.and_then(|p| ArtOffer::of(p.to_path_buf()));
        let mut map = self.0.write().unwrap_or_else(PoisonError::into_inner);
        let changed = map.get(player) != offer.as_ref();
        match offer {
            Some(offer) => map.insert(player.to_owned(), offer),
            None => map.remove(player),
        };
        changed
    }

    /// The URL to advertise for a player, or empty for no cover.
    pub fn url(&self, player: &str) -> String {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(player)
            .map(|o| o.url.clone())
            .unwrap_or_default()
    }

    /// The file for a phone request, only if `url` is what this player offers
    /// now. A stale URL or any other path is refused.
    pub fn file_for(&self, player: &str, url: &str) -> Option<PathBuf> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(player)
            .filter(|o| o.url == url)
            .map(|o| o.path.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn the_url_follows_the_bytes_not_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let a = file(&dir, "a.png", b"one");
        let same = file(&dir, "copy.png", b"one");
        let first = ArtOffer::of(a.clone()).unwrap();
        assert_eq!(first.url, ArtOffer::of(same).unwrap().url, "same bytes");
        assert!(first.url.starts_with(URL_PREFIX));
        assert!(!first.url.contains("a.png"), "no local path is revealed");

        std::fs::write(&a, b"two").unwrap();
        assert_ne!(
            ArtOffer::of(a).unwrap().url,
            first.url,
            "new bytes, new URL"
        );
        assert_eq!(ArtOffer::of(dir.path().join("missing")), None);
    }

    #[test]
    fn only_the_current_offer_is_served() {
        let dir = tempfile::tempdir().unwrap();
        let old = file(&dir, "old.png", b"old");
        let new = file(&dir, "new.png", b"new");
        let art = LocalArt::default();

        assert!(art.set("mpv", Some(&old)));
        assert!(!art.set("mpv", Some(&old)), "unchanged");
        let old_url = art.url("mpv");
        assert_eq!(art.file_for("mpv", &old_url), Some(old.clone()));

        assert!(art.set("mpv", Some(&new)));
        let new_url = art.url("mpv");
        assert_eq!(art.file_for("mpv", &new_url), Some(new));
        assert_eq!(art.file_for("mpv", &old_url), None, "stale URL");
        assert_eq!(art.file_for("vlc", &new_url), None, "other player");
        let any_path = format!("file://{}", old.display());
        assert_eq!(art.file_for("mpv", &any_path), None, "arbitrary path");

        assert!(art.set("mpv", None));
        assert_eq!(art.url("mpv"), "");
        assert_eq!(art.file_for("mpv", &new_url), None);
    }
}
