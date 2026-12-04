use std::{
    cell::RefCell,
    fs::File,
    path::{Path, PathBuf},
    rc::Rc,
};

use anyhow::{Context, ensure};
use gtk::gio::{self, prelude::FileExt};
use webkit2gtk::{
    ContextMenuAction as Menu, ContextMenuExt, ContextMenuItemExt, DownloadExt, URIRequestExt,
    URIResponseExt, WebContextExt, WebViewExt,
};

use super::{Site, WorkerEvent, write_frame};

const MAX_ATTACHMENT: u64 = 256 * 1024 * 1024;

fn allowed(site: Site, uri: &str) -> bool {
    site.attachments && site.allows(uri.strip_prefix("blob:").unwrap_or(uri))
}

pub(super) fn hide_menu_items(view: &webkit2gtk::WebView) {
    view.connect_context_menu(|_, menu, _, _| {
        for item in menu.items() {
            if matches!(
                item.stock_action(),
                Menu::DownloadLinkToDisk
                    | Menu::DownloadImageToDisk
                    | Menu::DownloadVideoToDisk
                    | Menu::DownloadAudioToDisk
                    | Menu::OpenLinkInNewWindow
                    | Menu::OpenImageInNewWindow
                    | Menu::OpenFrameInNewWindow
                    | Menu::OpenVideoInNewWindow
                    | Menu::OpenAudioInNewWindow
                    | Menu::InspectElement
            ) {
                menu.remove(&item);
            }
        }
        false
    });
}

pub(super) fn bind(context: &webkit2gtk::WebContext, site: Site, events: Rc<RefCell<File>>) {
    let next = std::cell::Cell::new(0_u64);
    context.connect_download_started(move |_, download| {
        if !download
            .web_view()
            .and_then(|view| view.uri())
            .is_some_and(|uri| site.allows(&uri))
            || !download
                .request()
                .and_then(|request| request.uri())
                .is_some_and(|uri| allowed(site, &uri))
        {
            download.cancel();
            return;
        }
        let id = next.get();
        next.set(id.wrapping_add(1));
        let pending = Rc::new(RefCell::new(None));
        let failure = Rc::new(RefCell::new(None::<String>));
        let destination = pending.clone();
        let destination_error = failure.clone();
        let started_events = events.clone();
        download.connect_decide_destination(move |download, suggested| {
            let result = (|| -> anyhow::Result<Pending> {
                let response = download.response().context("Missing download response")?;
                ensure!(
                    response.uri().is_some_and(|uri| allowed(site, &uri)),
                    "The download was redirected outside the allowed origin"
                );
                ensure!(
                    response.content_length() <= MAX_ATTACHMENT,
                    "Attachment exceeds 256 MiB"
                );
                Pending::new(suggested)
            })();
            match result {
                Ok(file) => {
                    let uri = gio::File::for_path(file.partial()).uri();
                    if let Err(error) = write_frame(
                        &mut *started_events.borrow_mut(),
                        &WorkerEvent::AttachmentStarted {
                            id,
                            filename: file.name.clone(),
                        },
                    ) {
                        tracing::warn!(%error, "could not report the start of the attachment download");
                    }
                    *destination.borrow_mut() = Some(file);
                    download.set_allow_overwrite(false);
                    download.set_destination(&uri);
                }
                Err(error) => {
                    *destination_error.borrow_mut() = Some(error.to_string());
                    download.cancel();
                }
            }
            true
        });
        let size_error = failure.clone();
        download.connect_received_data(move |download, _| {
            if download.received_data_length() > MAX_ATTACHMENT && size_error.borrow().is_none() {
                *size_error.borrow_mut() = Some("Attachment exceeds 256 MiB".into());
                download.cancel();
            }
        });
        let failed = failure.clone();
        download.connect_failed(move |_, error| {
            failed.borrow_mut().get_or_insert_with(|| error.to_string());
        });
        let events = events.clone();
        download.connect_finished(move |download| {
            let file = pending.borrow_mut().take();
            let filename = file.as_ref().map_or_else(
                || "WhatsApp attachment".to_owned(),
                |file| file.name.clone(),
            );
            let result = match failure.borrow_mut().take() {
                Some(error) => Err(error),
                None => file
                    .context("Attachment was not saved")
                    .and_then(|file| file.publish())
                    .map_err(|error| error.to_string()),
            };
            let event = WorkerEvent::Attachment {
                id,
                filename,
                bytes: download.received_data_length(),
                result,
            };
            if let Err(error) = write_frame(&mut *events.borrow_mut(), &event) {
                tracing::warn!(%error, "could not report the attachment download result");
            }
        });
    });
}

struct Pending {
    dir: tempfile::TempDir,
    name: String,
}

impl Pending {
    fn new(suggested: &str) -> anyhow::Result<Self> {
        let downloads = dirs::download_dir().context("Downloads folder is not configured")?;
        std::fs::create_dir_all(&downloads)?;
        let dir = tempfile::Builder::new()
            .prefix(".lasso-download-")
            .tempdir_in(downloads)?;
        Ok(Self {
            dir,
            name: filename(suggested).to_owned(),
        })
    }

    fn partial(&self) -> PathBuf {
        self.dir.path().join("attachment.part")
    }

    fn publish(self) -> anyhow::Result<PathBuf> {
        let parent = self
            .dir
            .path()
            .parent()
            .context("Missing Downloads folder")?;
        let partial = self.partial();
        let metadata = std::fs::symlink_metadata(&partial)?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_ATTACHMENT,
            "Invalid saved attachment"
        );
        let name = Path::new(&self.name);
        let stem = name
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("attachment");
        let extension = name
            .extension()
            .and_then(|s| s.to_str())
            .map_or(String::new(), |s| format!(".{s}"));
        for i in 0..1_000 {
            let destination = parent.join(if i == 0 {
                self.name.clone()
            } else {
                format!("{stem} ({i}){extension}")
            });
            match std::fs::hard_link(&partial, &destination) {
                Ok(()) => return Ok(destination),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("Could not find an available filename for the attachment")
    }
}

fn filename(name: &str) -> &str {
    if name.is_empty()
        || name.starts_with('.')
        || name.len() > 220
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        "attachment"
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_origin_and_file_destination_are_restricted() -> anyhow::Result<()> {
        let site = crate::live::whatsapp::SITE;
        assert!(allowed(site, "blob:https://web.whatsapp.com/id"));
        assert!(allowed(site, "https://web.whatsapp.com/media"));
        for url in [
            "https://nlnet.nl/file",
            "blob:https://web.whatsapp.com.evil.test/id",
            "file:///etc/passwd",
            "data:text/plain,x",
        ] {
            assert!(!allowed(site, url));
        }
        assert!(!allowed(
            Site {
                attachments: false,
                ..site
            },
            site.url
        ));
        let dir = tempfile::tempdir()?;
        let file = Pending {
            dir: tempfile::tempdir_in(dir.path())?,
            name: filename("../../a").into(),
        };
        std::fs::write(dir.path().join("attachment"), "existing")?;
        std::fs::write(file.partial(), "download")?;
        let saved = file.publish()?;
        assert_eq!(saved, dir.path().join("attachment (1)"));
        assert_eq!(std::fs::read(saved)?, b"download");
        assert_eq!(std::fs::read(dir.path().join("attachment"))?, b"existing");
        Ok(())
    }
}
