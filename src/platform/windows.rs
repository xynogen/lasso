//! Windows: native file dialog and Explorer. Clipboard through `arboard`.

use super::{
    Desktop, Notices, Notify, PlayerCommand, Players, Track, Unsupported, non_empty_clipboard,
};

pub struct Windows;

// Not done yet: no media players or PC notifications on Windows. See `Unsupported`.
impl Players for Windows {
    fn list(&self) -> Vec<Track> {
        Unsupported.list()
    }
    fn control(&self, id: &str, command: PlayerCommand) {
        Unsupported.control(id, command);
    }
}

impl Notices for Windows {
    fn watch(&self, on_notify: Box<dyn Fn(Notify) -> bool + Send>) {
        Unsupported.watch(on_notify);
    }
}

impl Desktop for Windows {
    fn clipboard_text(&self) -> Result<String, String> {
        let text = arboard::Clipboard::new()
            .and_then(|mut c| c.get_text())
            .unwrap_or_else(|e| {
                tracing::warn!("cannot read the clipboard: {e}");
                String::new()
            });
        non_empty_clipboard(text)
    }

    /// Native Windows file dialog. Blocks; call off the UI thread.
    fn pick_files(&self) -> Result<Vec<String>, String> {
        Ok(rfd::FileDialog::new()
            .set_title("Send files")
            .pick_files()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| p.into_os_string().into_string().ok())
            .collect())
    }

    /// Open Explorer with `path` selected.
    fn open_folder(&self, path: &str) -> Result<(), String> {
        if !std::path::Path::new(path).exists() {
            return Err(format!("Cannot open {path}: file not found"));
        }
        std::process::Command::new("explorer")
            .arg(format!("/select,{path}"))
            .spawn()
            .map(drop)
            .map_err(|e| format!("Cannot open the folder: {e}"))
    }
}
