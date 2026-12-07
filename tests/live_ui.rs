//! Engine events -> AppState -> window models, headless and without a network.

mod support;

use kdeconnect_core::{
    device::{DeviceId, DeviceState, PairState},
    event::{ConnectionEvent, RemoteCommand},
    filetransfer::{TransferInfo, TransferKind, TransferState},
    plugins::{
        mpris::{Mpris, MprisPlayer, album_art_key},
        notification::Notification,
        sms::{SmsMessage, SmsMessages},
    },
    trust::TrustedDevice,
};
use lasso::{
    live::{self, ArtSource},
    platform::{Desktop, Notices, Notify, PlayerCommand, Players, Track},
    state::{AppState, Changed, TransferEntry, TransferSource},
    ui::{MainWindow, NoticeGroup},
};
use slint::{Model, ModelRc, VecModel};
use support::{TempFile, TestResult, connected, headless_window};

const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn phone_state() -> AppState {
    let mut state = AppState::default();
    state.apply(connected("p", "Pixel 9", PairState::Paired));
    state
}

fn apply_and_refresh(ui: &MainWindow, state: &mut AppState, event: ConnectionEvent) {
    let changed = state.apply(event);
    live::refresh(ui, state, &changed);
}

#[test]
fn finished_downloads_show_an_open_files_action() -> TestResult {
    let ui = headless_window()?;
    let mut state = phone_state();
    let download = || TransferKind::DownloadFromPhone {
        device: DeviceId("p".into()),
        source_path: None,
    };
    let transfer = |id: &str, kind, state| {
        ConnectionEvent::FileTransferProgress(TransferInfo {
            transfer_id: id.into(),
            filename: "photo.jpg".into(),
            kind,
            state,
            bytes_transferred: 10,
            total_bytes: if id == "pending" { 0 } else { 10 },
            path: None,
        })
    };
    for (id, direction, outcome) in [
        ("pending", download(), TransferState::Transferring),
        ("cancelled", download(), TransferState::Cancelled),
        (
            "upload",
            TransferKind::UploadToPhone(DeviceId("p".into())),
            TransferState::Completed,
        ),
    ] {
        assert!(!state.apply(transfer(id, direction, outcome)).notifications);
    }
    let completed = transfer("ok", download(), TransferState::Completed);
    assert!(state.apply(completed.clone()).notifications);
    assert!(!state.apply(completed).notifications);
    let failed = transfer(
        "failed",
        download(),
        TransferState::Failed("Disk full".into()),
    );
    assert!(state.apply(failed).notifications);
    live::refresh(&ui, &state, &Changed::all());
    let transfers = ui.get_device_transfers();
    let row = |id| transfers.iter().find(|row| row.id == id).unwrap();
    assert!(row("pending").running && !row("pending").progress_known);
    assert_eq!(row("pending").detail, "10 B received");
    assert_eq!(row("cancelled").detail, "Cancelled");
    assert_eq!(row("failed").detail, "Failed: Disk full");
    assert!(!row("cancelled").running && !row("failed").running);
    let files = ui
        .get_notices()
        .iter()
        .find(|group| group.app == "Files")
        .unwrap();
    let rows: Vec<_> = files.notices.iter().collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].title, "Download failed");
    assert!(rows[0].body.contains("Disk full"));
    assert_eq!(rows[1].title, "Download complete");
    assert!(rows.iter().all(|row| row.action == "Open Files"));
    ui.invoke_open_transfer_history(0);
    assert_eq!(ui.get_selected_section(), 2);
    assert_eq!(ui.get_device_transfers().row_count(), 5);
    assert_eq!(ui.get_files_badge(), 2);
    state.pc_notifications.clear();
    live::refresh(
        &ui,
        &state,
        &Changed {
            notifications: true,
            ..Changed::default()
        },
    );
    assert_eq!(ui.get_files_badge(), 0);
    assert_eq!(ui.get_device_transfers().row_count(), 5);

    let mut local = AppState::default();
    local.apply_transfer(TransferEntry {
        transfer_id: "web".into(),
        source: TransferSource::LocalDownload,
        filename: "photo.jpg".into(),
        bytes_transferred: 10,
        total_bytes: 10,
        path: None,
        state: TransferState::Completed,
    });
    live::refresh(&ui, &local, &Changed::all());
    assert_eq!(ui.get_devices().row_count(), 0);
    assert_eq!(ui.get_device_transfers().row_count(), 1);
    assert!(ui.get_notices().iter().any(|group| group.app == "Files"));
    assert_eq!(ui.get_files_badge(), 1);
    Ok(())
}

#[test]
fn whatsapp_sidebar_badge_counts_visible_notices_once() -> TestResult {
    let ui = headless_window()?;
    let mut state = phone_state();
    live::refresh(&ui, &state, &Changed::all());
    let phone = Notification {
        id: Some("0|com.whatsapp|1".into()),
        app_name: Some("WhatsApp".into()),
        title: Some("Alex".into()),
        text: Some("On my way".into()),
        time: Some("100000".into()),
        is_clearable: Some(true),
        ..Default::default()
    };
    apply_and_refresh(
        &ui,
        &mut state,
        ConnectionEvent::Notification((DeviceId("p".into()), phone.clone())),
    );
    assert_eq!(ui.get_whatsapp_badge(), 1);
    state.add_pc_notification(Notification {
        id: Some("lasso-whatsapp-web:7-1".into()),
        ..phone.clone()
    });
    state.add_pc_notification(Notification {
        id: Some("lasso-whatsapp-web:7-2".into()),
        text: Some("Another message".into()),
        ..phone.clone()
    });
    state.add_pc_notification(Notification {
        id: Some("desktop-mail".into()),
        app_name: Some("Mail".into()),
        ..phone
    });
    live::refresh(&ui, &state, &Changed::all());
    assert_eq!(ui.get_whatsapp_badge(), 2);
    state.pc_notifications.clear();
    apply_and_refresh(
        &ui,
        &mut state,
        notification("0|com.whatsapp|1", "WhatsApp", true),
    );
    assert_eq!(ui.get_whatsapp_badge(), 0);
    Ok(())
}

/// The Files page shows the folder the engine answered with.
#[test]
fn the_phone_folder_reaches_the_window() -> TestResult {
    let ui = headless_window()?;
    let mut state = phone_state();
    live::refresh(&ui, &state, &Changed::all());
    ui.set_selected_device(0);
    let (changed, request_id) = state.open_folder("p", Vec::new());
    live::refresh(&ui, &state, &changed);
    assert!(ui.get_phone_folder().open, "opening shows the browser");
    assert!(ui.get_phone_folder().loading);
    apply_and_refresh(
        &ui,
        &mut state,
        ConnectionEvent::PhoneFolder {
            request_id,
            entries: Ok(vec![
                kdeconnect_core::plugins::sftp::Entry {
                    name: "Internal storage".into(),
                    path: "/storage/emulated/0".into(),
                    is_dir: true,
                    size: 0,
                    modified: None,
                },
                kdeconnect_core::plugins::sftp::Entry {
                    name: ".hidden".into(),
                    path: "/storage/.hidden".into(),
                    is_dir: true,
                    size: 0,
                    modified: None,
                },
            ]),
        },
    );
    let folder = ui.get_phone_folder();
    assert!(!folder.loading);
    assert_eq!(folder.files.row_count(), 1, "dot entries stay hidden");
    assert_eq!(
        folder.crumbs.row_count(),
        1,
        "the roots show the phone's name only"
    );
    Ok(())
}

#[test]
fn phone_browser_matches_downloads_by_device_and_path() -> TestResult {
    use kdeconnect_core::plugins::sftp::Entry;
    let ui = headless_window()?;
    let mut state = phone_state();
    state.open_folder("p", Vec::new());
    state.storage.as_mut().unwrap().listing = lasso::state::Listing::Ready(vec![Entry {
        name: "photo.jpg".into(),
        path: "/DCIM/photo.jpg".into(),
        is_dir: false,
        size: 10,
        modified: None,
    }]);
    live::refresh(&ui, &state, &Changed::all());
    let row = || ui.get_phone_folder().files.row_data(0).unwrap();
    for (id, device, source, local, expected) in [
        (
            "other-folder",
            "p",
            Some("/Pictures/photo.jpg"),
            "/downloads/other.jpg",
            "",
        ),
        (
            "other-phone",
            "q",
            Some("/DCIM/photo.jpg"),
            "/downloads/other-phone.jpg",
            "",
        ),
        ("shared", "p", None, "/downloads/shared.jpg", ""),
        (
            "browsed",
            "p",
            Some("/DCIM/photo.jpg"),
            "/downloads/photo.jpg",
            "browsed",
        ),
    ] {
        apply_and_refresh(
            &ui,
            &mut state,
            ConnectionEvent::FileTransferProgress(TransferInfo {
                transfer_id: id.into(),
                kind: TransferKind::DownloadFromPhone {
                    device: DeviceId(device.into()),
                    source_path: source.map(str::to_owned),
                },
                filename: "photo.jpg".into(),
                bytes_transferred: 10,
                total_bytes: 10,
                path: Some(local.into()),
                state: TransferState::Completed,
            }),
        );
        assert_eq!(row().saved, expected, "{id}");
    }
    Ok(())
}

fn notification(id: &str, app: &str, cancel: bool) -> ConnectionEvent {
    ConnectionEvent::Notification((
        DeviceId("p".into()),
        Notification {
            id: Some(id.into()),
            app_name: Some(app.into()),
            title: Some("Alex".into()),
            text: Some("Are we still on for 4?".into()),
            request_reply_id: Some("r1".into()),
            is_clearable: Some(true),
            is_cancel: Some(cancel),
            ..Default::default()
        },
    ))
}

/// (app, notification IDs) per group, in display order.
fn groups(ui: &MainWindow) -> Vec<(String, Vec<String>)> {
    ui.get_notices()
        .iter()
        .map(|group| {
            let ids = group.notices.iter().map(|n| n.id.to_string()).collect();
            (group.app.to_string(), ids)
        })
        .collect()
}

fn expected_groups(groups: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
    groups
        .iter()
        .map(|(app, ids)| {
            (
                app.to_string(),
                ids.iter().map(|id| id.to_string()).collect(),
            )
        })
        .collect()
}

fn sms(device: &str, thread_id: i64, id: i64, date: i64) -> ConnectionEvent {
    ConnectionEvent::SmsMessages((
        DeviceId(device.into()),
        SmsMessages {
            messages: vec![SmsMessage {
                id,
                thread_id,
                date,
                addresses: Vec::new(),
                attachments: Vec::new(),
                body: "Hello".into(),
                message_type: 1,
                read: 0,
                sub_id: None,
                event: None,
            }],
            version: Some(2),
        },
    ))
}

#[test]
fn conversation_loading_tracks_the_request_and_accepts_a_late_reply() -> TestResult {
    use std::time::{Duration, Instant};
    let ui = headless_window()?;
    let mut state = phone_state();
    live::refresh(&ui, &state, &Changed::all());
    assert!(!ui.get_conversations_loading());
    let device = DeviceId("p".into());
    for (deadline, loading) in [
        (Instant::now() + Duration::from_secs(60), true),
        (Instant::now(), false),
    ] {
        apply_and_refresh(
            &ui,
            &mut state,
            ConnectionEvent::SmsConversationsRequested(device.clone(), Ok(deadline)),
        );
        assert_eq!(ui.get_conversations_loading(), loading);
        assert_eq!(ui.get_conversations_error().is_empty(), loading);
    }
    apply_and_refresh(&ui, &mut state, sms("p", 1, 1, 1000));
    assert!(!ui.get_conversations_loading());
    assert!(ui.get_conversations_error().is_empty());
    assert_eq!(ui.get_conversations().row_count(), 1);
    Ok(())
}

fn selected_thread(ui: &MainWindow) -> Option<i64> {
    let row = usize::try_from(ui.get_conversation_selection()).ok()?;
    ui.get_conversations().row_data(row)?.thread.parse().ok()
}

#[test]
fn devices_requests_and_commands_follow_the_selected_device() -> TestResult {
    let ui = headless_window()?;
    let mut state = AppState::with_trusted(vec![TrustedDevice {
        id: "tab".into(),
        name: "Galaxy Tab".into(),
        device_type: kdeconnect_core::DeviceType::Tablet,
    }]);
    for event in [
        connected("p", "Pixel 9", PairState::Paired),
        connected("n", "Nothing", PairState::NotPaired),
        ConnectionEvent::StateUpdated((
            DeviceId("p".into()),
            DeviceState::Battery(kdeconnect_core::device::BatteryStatus {
                level: kdeconnect_core::percent::Percent::clamped(82),
                charging: true,
            }),
        )),
        ConnectionEvent::PairingRequested((DeviceId("n".into()), "Nothing".into())),
        ConnectionEvent::RunCommandListReceived((
            DeviceId("p".into()),
            vec![RemoteCommand {
                key: "k1".into(),
                name: "Lock".into(),
                command: "loginctl lock-session".into(),
            }],
        )),
    ] {
        state.apply(event);
    }
    live::refresh(&ui, &state, &Changed::all());

    let devices: Vec<_> = ui
        .get_devices()
        .iter()
        .map(|d| (d.name.to_string(), d.connected, d.battery, d.charging))
        .collect();
    assert_eq!(
        devices,
        [
            ("Pixel 9".into(), true, 82, true),
            ("Galaxy Tab".into(), false, -1, false)
        ],
        "connected first, offline paired after"
    );
    assert_eq!(ui.get_nearby().row_count(), 1);
    assert_eq!(
        ui.get_pair_requests().row_data(0).map(|r| r.id),
        Some("n".into())
    );
    assert_eq!(
        ui.get_commands().row_data(0).map(|c| c.id),
        Some("k1".into())
    );

    ui.set_selected_device(1);
    live::refresh(&ui, &state, &Changed::all());
    assert_eq!(
        ui.get_commands().row_count(),
        0,
        "tablet data is not the phone's"
    );
    Ok(())
}

#[test]
fn notifications_group_keep_open_groups_and_use_live_icons() -> TestResult {
    let ui = headless_window()?;
    let mut state = phone_state();
    for event in [
        notification("wa:1", "WhatsApp", false),
        notification("tapo:1", "Tapo", false),
        notification("wa:2", "WhatsApp", false),
    ] {
        state.apply(event);
    }
    live::refresh(&ui, &state, &Changed::all());
    assert_eq!(
        groups(&ui),
        expected_groups(&[("WhatsApp", &["wa:2", "wa:1"]), ("Tapo", &["tapo:1"])])
    );

    let group = ui.get_notices().row_data(0).ok_or("no group")?;
    let notice = group.notices.row_data(0).ok_or("no notification row")?;
    assert_eq!(
        (notice.title.as_str(), notice.reply_id.as_str()),
        ("Alex", "r1")
    );
    assert!(notice.clearable && group.clearable);
    assert_eq!(
        group.artwork.size().width,
        0,
        "fallback without a phone icon"
    );

    let icon = TempFile::new("notice-icon.png", PNG_1X1)?;
    apply_and_refresh(
        &ui,
        &mut state,
        ConnectionEvent::NotificationIcon((
            DeviceId("p".into()),
            "wa:1".into(),
            icon.path().to_string_lossy().into_owned(),
        )),
    );
    let group = ui.get_notices().row_data(0).ok_or("no group")?;
    assert_eq!(
        group.artwork.size().width,
        1,
        "notification picture is the group logo"
    );

    ui.set_notices(ModelRc::new(VecModel::from(vec![NoticeGroup {
        expanded: true,
        ..group
    }])));
    apply_and_refresh(&ui, &mut state, notification("tapo:2", "Tapo", false));
    let open: Vec<_> = ui
        .get_notices()
        .iter()
        .map(|g| (g.app.to_string(), g.expanded))
        .collect();
    assert_eq!(open, [("Tapo".into(), false), ("WhatsApp".into(), true)]);

    for id in ["wa:1", "wa:2"] {
        apply_and_refresh(&ui, &mut state, notification(id, "WhatsApp", true));
    }
    assert_eq!(
        groups(&ui),
        expected_groups(&[("Tapo", &["tapo:2", "tapo:1"])])
    );

    let changed = state.add_pc_notification(Notification {
        id: Some("pc-1".into()),
        app_name: Some("Firefox".into()),
        ..Notification::default()
    });
    live::refresh(&ui, &state, &changed);
    apply_and_refresh(
        &ui,
        &mut state,
        ConnectionEvent::Disconnected(DeviceId("p".into())),
    );
    apply_and_refresh(&ui, &mut state, notification("tapo:3", "Tapo", false));
    assert_eq!(groups(&ui), expected_groups(&[("Firefox", &["pc-1"])]));
    Ok(())
}

/// An OS with no players and no notifications, so only the phone can show a track.
struct NoPlayers;

impl Desktop for NoPlayers {
    fn pick_files(&self) -> Result<Vec<std::path::PathBuf>, String> {
        Ok(Vec::new())
    }
    fn open_folder(&self, _: &std::path::Path) -> Result<(), String> {
        Ok(())
    }
    fn open_file(&self, _: &std::path::Path) -> Result<(), String> {
        Ok(())
    }
}

impl Players for NoPlayers {
    fn list(&self) -> Vec<Track> {
        Vec::new()
    }
    fn control(&self, _: &str, _: PlayerCommand) -> Result<(), String> {
        Ok(())
    }
}

impl Notices for NoPlayers {
    fn watch(&self, _: Box<dyn Fn(Notify) -> bool + Send>) {}
}

/// No cover anywhere but the phone: no network in tests.
struct NoCovers;

impl ArtSource for NoCovers {
    fn find(&self, _: &str, _: &str) -> Option<std::path::PathBuf> {
        None
    }
}

fn engine() -> live::Engine {
    // The receiver is dropped, so a button press only logs that the engine is gone.
    std::sync::Arc::new(tokio::sync::mpsc::unbounded_channel().0)
}

#[test]
fn the_phone_track_reaches_the_bar_and_late_art_is_ignored() -> TestResult {
    let ui = headless_window()?;
    ui.set_live(true);
    assert!(!ui.get_bar_has_media());
    assert_eq!(ui.get_bar_length_ms(), 0.0);
    assert_eq!(ui.get_bar_position_ms(), 0.0);
    assert!(!ui.get_bar_has_volume());
    let mut state = phone_state();
    let track = |title: &str, url: &str| {
        ConnectionEvent::Mpris((
            DeviceId("p".into()),
            Mpris::Info(MprisPlayer {
                player: "Spotify".into(),
                title: Some(title.into()),
                length: Some(313_000),
                pos: Some(93_000),
                album_art_url: Some(url.into()),
                ..Default::default()
            }),
        ))
    };
    let art_ready = |art: &TempFile| {
        ConnectionEvent::Mpris((
            DeviceId("p".into()),
            Mpris::TransferringArt {
                player: "Spotify".into(),
                album_art_url: art.path().to_string_lossy().into_owned(),
                transferring_album_art: false,
            },
        ))
    };
    // The engine names a finished download by the art URL's key.
    let first_art = TempFile::new(
        &format!("art_{}.art", album_art_key("content://art/1")),
        PNG_1X1,
    )?;

    live::install_media(
        &ui,
        None,
        &engine(),
        std::sync::Arc::new(NoPlayers),
        std::sync::Arc::new(NoCovers),
    );
    // Replace the built-in preview devices, so media goes to the phone.
    live::refresh(&ui, &state, &Changed::all());
    assert!(
        !ui.get_bar_has_media(),
        "no fake track before the phone plays"
    );

    apply_and_refresh(&ui, &mut state, track("One", "content://art/1"));
    assert!(ui.get_bar_has_media());
    assert_eq!(ui.get_bar_title(), "One");
    assert!(ui.get_bar_on_phone());
    assert_eq!(ui.get_bar_length_ms(), 313_000.0);
    assert_eq!(ui.get_bar_position_ms(), 93_000.0);
    assert_eq!(
        ui.get_bar_art().size().width,
        0,
        "a plain tile until the art arrives"
    );
    apply_and_refresh(&ui, &mut state, art_ready(&first_art));
    assert_eq!(ui.get_bar_art().size().width, 1, "the phone's picture");
    assert!(
        !ui.get_bar_can_shuffle() && ui.get_bar_loop_status().is_empty(),
        "no shuffle/repeat buttons when the peer does not report them"
    );

    apply_and_refresh(
        &ui,
        &mut state,
        ConnectionEvent::Mpris((
            DeviceId("p".into()),
            Mpris::Info(MprisPlayer {
                player: "Spotify".into(),
                pos: Some(95_000),
                ..Default::default()
            }),
        )),
    );
    assert_eq!(ui.get_bar_title(), "One");
    assert_eq!(ui.get_bar_length_ms(), 313_000.0);
    assert_eq!(ui.get_bar_position_ms(), 95_000.0);
    assert_eq!(ui.get_bar_art().size().width, 1);

    state.apply(track("Two", "content://art/2"));
    state.apply(art_ready(&first_art));
    live::refresh(&ui, &state, &Changed::all());
    assert_eq!(ui.get_bar_title(), "Two");
    assert_eq!(ui.get_bar_art().size().width, 0, "late old art is ignored");

    for remaining in [vec![], vec!["Another player".into()]] {
        let players = |player_list| {
            ConnectionEvent::Mpris((
                DeviceId("p".into()),
                Mpris::List {
                    player_list,
                    supports_album_art_payload: true,
                },
            ))
        };
        apply_and_refresh(&ui, &mut state, track("One", "content://art/1"));
        apply_and_refresh(&ui, &mut state, players(vec!["Spotify".into()]));
        assert!(ui.get_bar_has_media(), "a paused player is still present");

        apply_and_refresh(&ui, &mut state, players(remaining));
        assert!(!ui.get_bar_has_media(), "the closed player disappears");
        apply_and_refresh(&ui, &mut state, art_ready(&first_art));
        assert!(
            !ui.get_bar_has_media(),
            "late art cannot revive a closed player"
        );
    }
    Ok(())
}

#[test]
fn incoming_sms_keeps_the_open_thread_selected() -> TestResult {
    let ui = headless_window()?;
    let mut state = phone_state();
    state.apply(connected("t", "Tablet", PairState::Paired));
    live::refresh(&ui, &state, &Changed::all());

    let thread = i64::from(i32::MAX) + 1;
    apply_and_refresh(&ui, &mut state, sms("p", thread, 1, 20));
    apply_and_refresh(&ui, &mut state, sms("p", 2, 2, 10));
    assert_eq!(selected_thread(&ui), Some(thread));

    apply_and_refresh(&ui, &mut state, sms("p", 2, 3, 30));
    assert_eq!(
        ui.get_conversations().row_data(0).unwrap().thread.as_str(),
        "2"
    );
    assert_eq!(selected_thread(&ui), Some(thread));

    // Thread IDs belong to one device, not to the whole app.
    state.apply(sms("t", thread, 4, 10));
    state.apply(sms("t", 3, 5, 20));
    ui.set_selected_device(1);
    live::refresh(&ui, &state, &Changed::all());
    assert_eq!(selected_thread(&ui), Some(3));
    Ok(())
}
