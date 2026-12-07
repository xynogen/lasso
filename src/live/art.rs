//! Track covers that are not on the phone: where they come from (`ArtSource`) and a background
//! cache (`Covers`), so the UI thread never waits on the network.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use slint::{Color, Image};

/// Where covers come from. Injected into `Covers`, so tests need no network.
pub trait ArtSource: Send + Sync {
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

    /// The one cover decision for a track, shared by the window and the phone:
    /// the player's own file if it is a readable image, else one lookup result,
    /// else none. A file that fails to decode does not block the lookup.
    pub(super) fn pick(&self, own: Option<PathBuf>, artist: &str, title: &str) -> Option<PathBuf> {
        own.filter(|path| is_image(path))
            .or_else(|| self.get(artist, title))
    }
}

/// Whether `path` decodes as an image, by the same decoder the window draws with.
/// Remembered by path, size and modified time: the poll asks every second, and a
/// full decode each time would be wasted work. A file that changes is checked again.
fn is_image(path: &std::path::Path) -> bool {
    static CHECKED: Mutex<Option<HashMap<PathBuf, (Stamp, bool)>>> = Mutex::new(None);
    let stamp = stamp(path);
    let mut checked = CHECKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let checked = checked.get_or_insert_with(HashMap::new);
    if let Some((seen, ok)) = checked.get(path)
        && *seen == stamp
    {
        return *ok;
    }
    let ok = Image::load_from_path(path).is_ok_and(|image| image.size().width > 0);
    // ponytail: grows by one entry per distinct cover path; covers are few per session.
    checked.insert(path.to_path_buf(), (stamp, ok));
    ok
}

fn stamp(path: &std::path::Path) -> Stamp {
    std::fs::metadata(path)
        .ok()
        .map(|f| (f.len(), f.modified().ok()))
}

/// Size and modified time of a file. The phone writes its art in chunks, so a half-written
/// file must not stay decoded once it is complete.
type Stamp = Option<(u64, Option<std::time::SystemTime>)>;

/// Decodes a cover file once, on the UI thread. Redraws reuse the last one.
#[derive(Default)]
pub(super) struct CoverImage(RefCell<Option<(PathBuf, Stamp, Image, Color)>>);

impl CoverImage {
    /// The cover and its tint for a track, or an empty image while there is none yet.
    /// `own` is a cover file the player gave; it wins over a lookup.
    pub(super) fn of(
        &self,
        own: Option<PathBuf>,
        covers: &Covers,
        artist: &str,
        title: &str,
    ) -> (Image, Color) {
        let Some(path) = covers.pick(own, artist, title) else {
            return (Image::default(), Color::from_rgb_u8(0, 0, 0));
        };
        let stamp = stamp(&path);
        let mut last = self.0.borrow_mut();
        if let Some((cached, seen, image, tint)) = last.as_ref()
            && *cached == path
            && *seen == stamp
        {
            return (image.clone(), *tint);
        }
        let image = Image::load_from_path(&path).unwrap_or_default();
        let tint = art_tint(&image);
        *last = Some((path, stamp, image.clone(), tint));
        (image, tint)
    }
}

/// Average colour of the track art for the player tint. Black when there is no art
/// or most of it is near-white, since a white tint would wash out the card.
pub(super) fn art_tint(art: &Image) -> Color {
    let black = Color::from_rgb_u8(0, 0, 0);
    let Some(buf) = art.to_rgb8() else {
        return black;
    };
    // Full-size art can be megapixels; about 4096 samples is plenty for an average.
    let px: Vec<_> = buf
        .as_slice()
        .iter()
        .step_by((buf.as_slice().len() / 4096).max(1))
        .collect();
    let white = px.iter().filter(|p| p.r.min(p.g).min(p.b) >= 230).count();
    if px.is_empty() || white * 2 > px.len() {
        return black;
    }
    let sum = |f: fn(&&slint::Rgb8Pixel) -> u8| {
        (px.iter().map(|p| f(p) as usize).sum::<usize>() / px.len()) as u8
    };
    Color::from_rgb_u8(sum(|p| p.r), sum(|p| p.g), sum(|p| p.b))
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
pub(super) mod tests {
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering::SeqCst},
            mpsc,
        },
        time::Duration,
    };

    use slint::{Rgb8Pixel, SharedPixelBuffer};

    use super::*;

    pub(in crate::live) const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn img(pixels: &[(u8, u8, u8)]) -> Image {
        let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(pixels.len() as u32, 1);
        for (d, &(r, g, b)) in buf.make_mut_slice().iter_mut().zip(pixels) {
            *d = Rgb8Pixel { r, g, b };
        }
        Image::from_rgb8(buf)
    }

    #[test]
    fn tint_averages_art_and_falls_back_to_black() {
        let black = Color::from_rgb_u8(0, 0, 0);
        assert_eq!(art_tint(&Image::default()), black);
        assert_eq!(
            art_tint(&img(&[(200, 0, 0), (100, 0, 50)])),
            Color::from_rgb_u8(150, 0, 25)
        );
        assert_eq!(
            art_tint(&img(&[(255, 255, 255), (250, 240, 235), (200, 0, 0)])),
            black
        );
    }

    #[test]
    fn a_cover_file_is_decoded_again_once_it_is_complete() {
        let path =
            std::env::temp_dir().join(format!("lasso-test-{}-cover.png", std::process::id()));
        let covers = Covers::new(Fake::new(None), Arc::new(|| {}));
        let image = CoverImage::default();
        let width = || image.of(Some(path.clone()), &covers, "", "").0.size().width;
        // The phone has written only the first bytes.
        std::fs::write(&path, &PNG_1X1[..10]).unwrap_or_default();
        assert_eq!(width(), 0);
        std::fs::write(&path, PNG_1X1).unwrap_or_default();
        assert_eq!(width(), 1);
        let _ = std::fs::remove_file(&path);
    }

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
    fn a_cover_the_player_gave_is_used_without_any_lookup() {
        let source = Fake::new(Some("/c/lookup"));
        let covers = Covers::new(source.clone(), Arc::new(|| {}));
        let image = CoverImage::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("own.png");
        std::fs::write(&path, PNG_1X1).unwrap();
        assert_eq!(
            image
                .of(Some(path), &covers, "Artist", "Title")
                .0
                .size()
                .width,
            1
        );
        assert!(covers.lookups.lock().unwrap().running.is_empty());
        assert_eq!(source.calls.load(SeqCst), 0);
        image.of(None, &covers, "Artist", "Title");
        for _ in 0..1000 {
            if source.calls.load(SeqCst) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(source.calls.load(SeqCst), 1);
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
