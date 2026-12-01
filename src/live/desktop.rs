//! Native clipboard and file dialogs.

#[cfg(target_os = "linux")]
use crate::state;

/// Clipboard text, or why there is none (shown to the user).
pub(super) fn clipboard_text() -> Result<String, String> {
    let text = match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
        Ok(text) => text,
        // Some sources offer text only in types arboard skips; wl-paste asks the
        // compositor for any text type.
        #[cfg(target_os = "linux")]
        Err(e) => {
            tracing::warn!("cannot read the clipboard: {e}");
            std::process::Command::new("wl-paste")
                .args(["--no-newline", "--type", "text"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .unwrap_or_default()
        }
        #[cfg(not(target_os = "linux"))]
        Err(e) => {
            tracing::warn!("cannot read the clipboard: {e}");
            String::new()
        }
    };
    if text.is_empty() {
        // On Wayland the copy is gone when the app you copied from closes.
        Err(
            "The clipboard is empty. Copy the text again; keep the app you copied from open."
                .into(),
        )
    } else {
        Ok(text)
    }
}

/// Run one portal request on its own runtime. Blocks; call off the UI thread.
#[cfg(target_os = "linux")]
fn run_portal<T>(task: impl std::future::Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(task)
}

/// Native file dialog through the desktop portal.
#[cfg(target_os = "linux")]
pub(super) fn pick_files() -> Result<Vec<String>, String> {
    run_portal(async {
        let request = ashpd::desktop::file_chooser::SelectedFiles::open_file()
            .title("Send files")
            .accept_label("Send")
            .modal(true)
            .multiple(true)
            .send()
            .await
            .map_err(|e| format!("Cannot open the file dialog: {e}"))?;
        match request.response() {
            Ok(files) => Ok(files
                .uris()
                .iter()
                .filter_map(|u| state::file_uri_to_path(u.as_str()))
                .filter_map(|p| p.into_os_string().into_string().ok())
                .collect()),
            // Cancelled by the user.
            Err(ashpd::Error::Response(_)) => Ok(Vec::new()),
            Err(e) => Err(format!("The file dialog failed: {e}")),
        }
    })
}

/// Open the folder that holds `path` in the file manager (portal OpenURI.OpenDirectory).
#[cfg(target_os = "linux")]
pub(super) fn open_folder(path: &str) -> Result<(), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("Cannot open {path}: {e}"))?;
    run_portal(async {
        ashpd::desktop::open_uri::OpenDirectoryRequest::default()
            .send(&file)
            .await
            .map(drop)
            .map_err(|e| format!("Cannot open the folder: {e}"))
    })
}

/// Native Windows file dialog. Blocks; call off the UI thread.
#[cfg(windows)]
pub(super) fn pick_files() -> Result<Vec<String>, String> {
    Ok(rfd::FileDialog::new()
        .set_title("Send files")
        .pick_files()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| p.into_os_string().into_string().ok())
        .collect())
}

/// Open Explorer with `path` selected.
#[cfg(windows)]
pub(super) fn open_folder(path: &str) -> Result<(), String> {
    if !std::path::Path::new(path).exists() {
        return Err(format!("Cannot open {path}: file not found"));
    }
    std::process::Command::new("explorer")
        .arg(format!("/select,{path}"))
        .spawn()
        .map(drop)
        .map_err(|e| format!("Cannot open the folder: {e}"))
}
