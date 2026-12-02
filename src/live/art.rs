//! Track covers that are not on the phone: where they come from (`ArtSource`) and a background
//! cache (`Covers`), so the UI thread never waits on the network.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use slint::{Color, Image};

use super::media::art_tint;

/// Where covers come from. Injected into `Covers`, so tests need no network.
pub(super) trait ArtSource: Send + Sync {
    /// A local image file for the track, or `None` when there is no cover.
    fn find(&self, artist: &str, title: &str) -> Option<PathBuf>;
}

/// Covers from the iTunes Search API, cached as files.
pub(super) struct Itunes;

impl ArtSource for Itunes {
    fn find(&self, artist: &str, title: &str) -> Option<PathBuf> {
        fetch_art(artist, title)
    }
}

type Key = (String, String);

#[derive(Default)]
struct Lookups {
    /// `None`: asked, and there is no cover.
    // ponytail: a miss is remembered until restart (also when offline), and the map only grows;
    // add an expiry if either matters.
    done: HashMap<Key, Option<PathBuf>>,
    running: HashSet<Key>,
}

/// Looks covers up on a background thread and remembers the answers.
pub(super) struct Covers {
    source: Arc<dyn ArtSource>,
    /// Called from the lookup thread when a cover was found, so the UI can redraw.
    redraw: Arc<dyn Fn() + Send + Sync>,
    lookups: Arc<Mutex<Lookups>>,
}

impl Covers {
    pub(super) fn new(source: Arc<dyn ArtSource>, redraw: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            source,
            redraw,
            lookups: Arc::default(),
        }
    }

    /// The cover file if it is known. Otherwise starts a lookup, once, and returns `None`;
    /// `redraw` runs when the cover arrives.
    pub(super) fn get(&self, artist: &str, title: &str) -> Option<PathBuf> {
        if title.is_empty() {
            return None;
        }
        let key = (artist.to_owned(), title.to_owned());
        let mut lookups = self.lookups.lock().ok()?;
        if let Some(found) = lookups.done.get(&key) {
            return found.clone();
        }
        if !lookups.running.insert(key.clone()) {
            return None;
        }
        drop(lookups);
        let (source, redraw, lookups) = (
            self.source.clone(),
            self.redraw.clone(),
            self.lookups.clone(),
        );
        std::thread::spawn(move || {
            let found = source.find(&key.0, &key.1);
            if let Ok(mut lookups) = lookups.lock() {
                lookups.running.remove(&key);
                lookups.done.insert(key, found.clone());
            }
            if found.is_some() {
                redraw();
            }
        });
        None
    }
}

/// Decodes a cover file once, on the UI thread. Redraws reuse the last one.
#[derive(Default)]
pub(super) struct CoverImage(RefCell<Option<(PathBuf, Image, Color)>>);

impl CoverImage {
    /// The cover and its tint for a track, or an empty image while there is none yet.
    pub(super) fn of(&self, covers: &Covers, artist: &str, title: &str) -> (Image, Color) {
        let Some(path) = covers.get(artist, title) else {
            return (Image::default(), Color::from_rgb_u8(0, 0, 0));
        };
        let mut last = self.0.borrow_mut();
        if let Some((cached, image, tint)) = last.as_ref()
            && *cached == path
        {
            return (image.clone(), *tint);
        }
        let image = Image::load_from_path(&path).unwrap_or_default();
        let tint = art_tint(&image);
        *last = Some((path, image.clone(), tint));
        (image, tint)
    }
}

/// Cover URL from an iTunes Search API reply, at 600 px instead of the 100 px it offers.
fn itunes_art_url(reply: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_str(reply).ok()?;
    let url = json
        .get("results")?
        .get(0)?
        .get("artworkUrl100")?
        .as_str()?;
    Some(url.replace("100x100", "600x600"))
}

/// Cover for a track from iTunes, cached as a file; `None` if iTunes has nothing.
/// Sends the artist and title to Apple, with the owner's approval (see AGENTS.md).
fn fetch_art(artist: &str, title: &str) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (artist, title).hash(&mut hasher);
    let dir = std::env::temp_dir().join("lasso-local-art");
    let path = dir.join(format!("{:x}", hasher.finish()));
    if path.exists() {
        return Some(path);
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .unversioned_rustls_crypto_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .build(),
        )
        .timeout_global(Some(std::time::Duration::from_secs(5)))
        .build()
        .into();
    let term = format!("{artist} {title}");
    let reply = agent
        .get("https://itunes.apple.com/search")
        .query("term", term.trim())
        .query("entity", "song")
        .query("limit", "1")
        .call()
        .ok()?
        .body_mut()
        .read_to_string()
        .ok()?;
    let bytes = agent
        .get(&itunes_art_url(&reply)?)
        .call()
        .ok()?
        .body_mut()
        .read_to_vec()
        .ok()?;
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering::SeqCst},
            mpsc,
        },
        time::Duration,
    };

    use super::*;

    struct Fake {
        path: Option<&'static str>,
        calls: AtomicUsize,
    }

    impl Fake {
        fn new(path: Option<&'static str>) -> Arc<Self> {
            Arc::new(Self {
                path,
                calls: AtomicUsize::new(0),
            })
        }
    }

    impl ArtSource for Fake {
        fn find(&self, _: &str, _: &str) -> Option<PathBuf> {
            self.calls.fetch_add(1, SeqCst);
            self.path.map(PathBuf::from)
        }
    }

    #[test]
    fn a_cover_is_looked_up_in_the_background_once() {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let source = Fake::new(Some("/c/a"));
        let covers = Covers::new(
            source.clone(),
            Arc::new(move || {
                if let Ok(tx) = tx.lock() {
                    let _ = tx.send(());
                }
            }),
        );
        assert_eq!(covers.get("Artist", "Title"), None);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert_eq!(covers.get("Artist", "Title"), Some(PathBuf::from("/c/a")));
        assert_eq!(covers.get("Artist", "Title"), Some(PathBuf::from("/c/a")));
        assert_eq!(source.calls.load(SeqCst), 1);
    }

    #[test]
    fn a_missing_cover_is_remembered_and_does_not_redraw() {
        let redraws = Arc::new(AtomicUsize::new(0));
        let counter = redraws.clone();
        let source = Fake::new(None);
        let covers = Covers::new(
            source.clone(),
            Arc::new(move || {
                counter.fetch_add(1, SeqCst);
            }),
        );
        assert_eq!(covers.get("Artist", "Title"), None);
        for _ in 0..1000 {
            if covers.lookups.lock().is_ok_and(|l| l.done.len() == 1) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(covers.get("Artist", "Title"), None);
        assert_eq!(covers.get("", ""), None);
        assert_eq!(source.calls.load(SeqCst), 1);
        assert_eq!(redraws.load(SeqCst), 0);
    }

    #[test]
    fn reads_the_cover_from_an_itunes_reply() {
        let reply =
            r#"{"resultCount":1,"results":[{"artworkUrl100":"https://x/a/100x100bb.jpg"}]}"#;
        assert_eq!(
            itunes_art_url(reply).as_deref(),
            Some("https://x/a/600x600bb.jpg")
        );
        assert_eq!(itunes_art_url(r#"{"resultCount":0,"results":[]}"#), None);
        assert_eq!(itunes_art_url("not json"), None);
    }

    /// Needs internet; run with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn downloads_a_real_cover() {
        let path = Itunes.find("Miles Davis", "Blue in Green");
        assert!(path.is_some_and(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 1000)));
    }
}
