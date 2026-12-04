//! Offers provided by the caller. Remote requests may only read the current offer.

use std::{collections::HashMap, path::PathBuf};

/// One player's cover: the file to send and the URL the phone knows it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtOffer {
    pub path: PathBuf,
    pub url: String,
}

#[derive(Default)]
pub struct LocalArt(HashMap<String, ArtOffer>);

impl LocalArt {
    /// Set or clear a player's cover. Returns whether the offer changed.
    pub fn set(&mut self, player: &str, offer: Option<ArtOffer>) -> bool {
        let changed = self.0.get(player) != offer.as_ref();
        match offer {
            Some(offer) => self.0.insert(player.to_owned(), offer),
            None => self.0.remove(player),
        };
        changed
    }

    /// The URL to advertise for a player, or empty for no cover.
    pub fn url(&self, player: &str) -> String {
        self.0
            .get(player)
            .map(|o| o.url.clone())
            .unwrap_or_default()
    }

    /// The file for a phone request, only if `url` is what this player offers
    /// now. A stale URL or any other path is refused.
    pub fn file_for(&self, player: &str, url: &str) -> Option<PathBuf> {
        self.0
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
    fn only_the_current_offer_is_served() {
        let dir = tempfile::tempdir().unwrap();
        let old = file(&dir, "old.png", b"old");
        let new = file(&dir, "new.png", b"new");
        let mut art = LocalArt::default();
        let offer = |path: &PathBuf, url: &str| {
            Some(ArtOffer {
                path: path.clone(),
                url: url.into(),
            })
        };
        assert!(art.set("mpv", offer(&old, "kdeconnect://old")));
        assert!(
            !art.set("mpv", offer(&old, "kdeconnect://old")),
            "unchanged"
        );
        let old_url = art.url("mpv");
        assert_eq!(art.file_for("mpv", &old_url), Some(old.clone()));

        assert!(art.set("mpv", offer(&new, "kdeconnect://new")));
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
