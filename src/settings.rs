//! User settings in `settings.json` under the OS config folder
//! (`%APPDATA%\lasso` on Windows, `~/.config/lasso` on Linux).

use std::{
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use slint::{CloseRequestResponse, ComponentHandle};

use crate::ui::MainWindow;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

/// Missing fields take their default, so older files keep loading.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
    pub close_to_tray: bool,
    pub whatsapp: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            close_to_tray: true,
            whatsapp: true,
        }
    }
}

fn path() -> io::Result<PathBuf> {
    let dir = dirs::config_dir().ok_or_else(|| io::Error::other("no config folder"))?;
    Ok(dir.join("lasso").join("settings.json"))
}

fn read(path: &Path) -> io::Result<Settings> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

/// Write a temporary file and rename it, so a crash never leaves half a file.
fn write(path: &Path, settings: &Settings) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, serde_json::to_vec_pretty(settings)?)?;
    std::fs::rename(temp, path)
}

/// A missing or broken file gives the defaults; the next change rewrites it.
pub fn load() -> Settings {
    path().and_then(|path| read(&path)).unwrap_or_else(|error| {
        if error.kind() != io::ErrorKind::NotFound {
            tracing::warn!(%error, "could not read settings; using defaults");
        }
        Settings::default()
    })
}

/// Show `settings` in the window and save every change the user makes.
pub fn bind(ui: &MainWindow, settings: Settings) {
    ui.set_theme(match settings.theme {
        Theme::System => 0,
        Theme::Light => 1,
        Theme::Dark => 2,
    });
    ui.set_close_to_tray(settings.close_to_tray);
    ui.set_whatsapp_setting(settings.whatsapp);
    let weak = ui.as_weak();
    ui.on_settings_changed(move || {
        let Some(ui) = weak.upgrade() else { return };
        let settings = Settings {
            theme: match ui.get_theme() {
                1 => Theme::Light,
                2 => Theme::Dark,
                _ => Theme::System,
            },
            close_to_tray: ui.get_close_to_tray(),
            whatsapp: ui.get_whatsapp_setting(),
        };
        if let Err(error) = path().and_then(|path| write(&path, &settings)) {
            tracing::warn!(%error, "could not save settings");
        }
    });
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        weak.upgrade()
            .map_or(CloseRequestResponse::HideWindow, |ui| close_window(&ui))
    });
}

/// Hide to the tray, or quit when the user turned that off.
pub fn close_window(ui: &MainWindow) -> CloseRequestResponse {
    if !ui.get_close_to_tray()
        && let Err(error) = slint::quit_event_loop()
    {
        tracing::warn!(%error, "could not quit Lasso");
    }
    CloseRequestResponse::HideWindow
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_tolerate_old_or_broken_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lasso").join("settings.json");
        let saved = Settings {
            theme: Theme::Dark,
            close_to_tray: false,
            whatsapp: false,
        };
        write(&path, &saved).unwrap();
        assert_eq!(read(&path).unwrap(), saved);
        assert!(!path.with_extension("json.tmp").exists());

        // Missing fields take defaults; unknown fields from a newer Lasso are ignored.
        std::fs::write(&path, r#"{"theme":"light","future":1}"#).unwrap();
        assert_eq!(
            read(&path).unwrap(),
            Settings {
                theme: Theme::Light,
                ..Settings::default()
            }
        );
        std::fs::write(&path, "not json").unwrap();
        assert!(read(&path).is_err());
    }
}
