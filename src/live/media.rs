use std::cell::RefCell;

use kdeconnect_core::plugins::mpris::MprisLoopStatus;

use crate::{
    state::{self, Media},
    ui::MainWindow,
};

thread_local! {
    /// Art file (path, size, mtime) shown in the player, so other media updates skip the decode.
    static ART_PATH: RefCell<String> = const { RefCell::new(String::new()) };
}

pub(super) fn refresh_media(ui: &MainWindow, media: Option<&Media>) {
    let media = media.filter(|m| !m.title.is_empty());
    ui.set_has_media(media.is_some());
    if let Some(m) = media {
        ui.set_track_title(m.title.as_str().into());
        let subtitle = [m.artist.as_str(), m.album.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" \u{2014} ");
        ui.set_track_subtitle(subtitle.into());
        ui.set_playing(m.playing);
        ui.set_can_seek(m.can_seek && m.length_ms > 0);
        ui.set_length_ms(m.length_ms as f32);
        // Other updates (battery etc.) must not rewind the locally ticking clock.
        ui.set_position_ms(m.position_at(state::now_ms()) as f32);
        ui.set_volume(m.volume as f32);
        // The peer reports these only if its player supports them; hide the buttons when it does not.
        ui.set_can_shuffle(m.shuffle.is_some());
        ui.set_shuffle(m.shuffle.unwrap_or(false));
        ui.set_loop_status(
            m.loop_status
                .map_or("", |s| match s {
                    MprisLoopStatus::None => "None",
                    MprisLoopStatus::Track => "Track",
                    MprisLoopStatus::Playlist => "Playlist",
                })
                .into(),
        );
        // Decoding full-size art blocks the UI; redo it only when the file changes.
        // Size and mtime are part of the key: the phone's download writes the same
        // path in chunks, and a half-written file must not stick.
        // A missing or broken file leaves the art empty, so the logo shows.
        let key = std::fs::metadata(&m.art_path)
            .map(|f| format!("{}|{}|{:?}", m.art_path, f.len(), f.modified().ok()))
            .unwrap_or_default();
        ART_PATH.with(|last| {
            if *last.borrow() != key {
                let art = slint::Image::load_from_path(std::path::Path::new(&m.art_path))
                    .unwrap_or_default();
                ui.set_track_tint(art_tint(&art));
                ui.set_track_art(art);
                last.replace(key);
            }
        });
    }
}

/// Average colour of the track art for the player tint. Black when there is no art
/// or most of it is near-white, since a white tint would wash out the card.
pub(super) fn art_tint(art: &slint::Image) -> slint::Color {
    let black = slint::Color::from_rgb_u8(0, 0, 0);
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
    slint::Color::from_rgb_u8(sum(|p| p.r), sum(|p| p.g), sum(|p| p.b))
}

#[cfg(test)]
mod tests {
    use super::art_tint;
    use slint::{Color, Image, Rgb8Pixel, SharedPixelBuffer};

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
}
