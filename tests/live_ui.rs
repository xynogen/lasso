//! Engine events -> AppState -> window models, headless and without a network.

use std::rc::Rc;

use kdeconnect_core::{
    device::{Device, DeviceId, DeviceState, PairState},
    event::{ConnectionEvent, RemoteCommand},
    plugins::mpris::{Mpris, MprisPlayer, album_art_key},
    plugins::notification::Notification,
    trust::TrustedDevice,
};
use lasso::{
    live,
    state::{AppState, Changed},
    ui::{MainWindow, NoticeGroup},
};
use slint::{
    Model, ModelRc, VecModel,
    platform::{
        Platform, PlatformError, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn notification(device: &str, id: &str, app: &str, cancel: bool) -> ConnectionEvent {
    let n = Notification {
        id: Some(id.into()),
        app_name: Some(app.into()),
        title: Some("Alex".into()),
        text: Some("Are we still on for 4?".into()),
        request_reply_id: Some("r1".into()),
        is_clearable: Some(true),
        is_cancel: Some(cancel),
        ..Default::default()
    };
    ConnectionEvent::Notification((DeviceId(device.into()), n))
}

/// (app, notification IDs) per group, in display order.
fn groups(ui: &MainWindow) -> Vec<(String, Vec<String>)> {
    let groups = ui.get_notices();
    (0..groups.row_count())
        .filter_map(|i| groups.row_data(i))
        .map(|g| {
            let ids = (0..g.notices.row_count())
                .filter_map(|i| g.notices.row_data(i))
                .map(|n| n.id.to_string())
                .collect();
            (g.app.to_string(), ids)
        })
        .collect()
}

fn connected(id: &str, name: &str, state: PairState) -> ConnectionEvent {
    let device = Device {
        name: name.into(),
        device_id: DeviceId(id.into()),
        pair_state: state,
        ..Default::default()
    };
    ConnectionEvent::Connected((DeviceId(id.into()), device))
}

#[test]
fn engine_events_fill_the_window() -> Result<(), Box<dyn std::error::Error>> {
    slint::platform::set_platform(Box::new(Headless(MinimalSoftwareWindow::new(
        RepaintBufferType::NewBuffer,
    ))))?;
    let ui = MainWindow::new()?;
    let all = Changed::all();

    let mut state = AppState::with_trusted(vec![TrustedDevice {
        id: "tab".into(),
        name: "Galaxy Tab".into(),
        device_type: "tablet".into(),
    }]);
    for event in [
        connected("p", "Pixel 9", PairState::Paired),
        connected("n", "Nothing", PairState::NotPaired),
        ConnectionEvent::StateUpdated((
            DeviceId("p".into()),
            DeviceState::Battery {
                level: 82,
                charging: true,
            },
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
        notification("p", "wa:1", "WhatsApp", false),
        notification("p", "tapo:1", "Tapo", false),
        notification("p", "wa:2", "WhatsApp", false),
    ] {
        state.apply(event);
    }
    live::refresh(&ui, &state, &all);

    let devices = ui.get_devices();
    let names: Vec<_> = (0..devices.row_count())
        .filter_map(|i| devices.row_data(i))
        .map(|d| (d.name.to_string(), d.connected, d.battery, d.charging))
        .collect();
    assert_eq!(
        names,
        [
            ("Pixel 9".into(), true, 82, true),
            ("Galaxy Tab".into(), false, -1, false)
        ],
        "connected first, offline paired after"
    );
    assert_eq!(ui.get_nearby().row_count(), 1);
    assert_eq!(
        ui.get_pair_requests()
            .row_data(0)
            .map(|r| r.id.to_string())
            .as_deref(),
        Some("n")
    );
    assert_eq!(
        ui.get_commands()
            .row_data(0)
            .map(|c| c.id.to_string())
            .as_deref(),
        Some("k1")
    );
    assert!(
        !ui.get_has_media(),
        "no fake track when the phone reports none"
    );
    // Grouped by app like Android; the group with the newest notification first.
    let expect = |v: &[(&str, &[&str])]| -> Vec<(String, Vec<String>)> {
        v.iter()
            .map(|(a, ids)| (a.to_string(), ids.iter().map(|s| s.to_string()).collect()))
            .collect()
    };
    assert_eq!(
        groups(&ui),
        expect(&[("WhatsApp", &["wa:2", "wa:1"]), ("Tapo", &["tapo:1"])])
    );
    let group = ui.get_notices().row_data(0).ok_or("no group")?;
    let notice = group.notices.row_data(0).ok_or("no notification row")?;
    assert_eq!(
        (notice.title.as_str(), notice.reply_id.as_str()),
        ("Alex", "r1")
    );
    assert!(notice.clearable);
    assert!(
        group.clearable,
        "a group with a clearable row offers Clear all"
    );
    assert_eq!(
        group.artwork.size().width,
        0,
        "fallback without a phone icon"
    );
    let icon = std::env::temp_dir().join(format!("lasso-notice-icon-{}.png", std::process::id()));
    std::fs::write(&icon, PNG_1X1)?;
    state.apply(ConnectionEvent::NotificationIcon((
        DeviceId("p".into()),
        "wa:1".into(),
        icon.to_string_lossy().into_owned(),
    )));
    live::refresh(&ui, &state, &all);
    assert_eq!(
        ui.get_notices()
            .row_data(0)
            .ok_or("no group")?
            .artwork
            .size()
            .width,
        1,
        "use a notification picture as the group logo"
    );

    // An opened group stays open when another notification arrives.
    ui.set_notices(ModelRc::new(VecModel::from(vec![NoticeGroup {
        expanded: true,
        ..group
    }])));
    state.apply(notification("p", "tapo:2", "Tapo", false));
    live::refresh(&ui, &state, &all);
    let open: Vec<_> = (0..ui.get_notices().row_count())
        .filter_map(|i| ui.get_notices().row_data(i))
        .map(|g| (g.app.to_string(), g.expanded))
        .collect();
    assert_eq!(open, [("Tapo".into(), false), ("WhatsApp".into(), true)]);

    // The phone removes them: rows and empty groups go.
    for id in ["wa:1", "wa:2"] {
        state.apply(notification("p", id, "WhatsApp", true));
    }
    live::refresh(&ui, &state, &all);
    assert_eq!(groups(&ui), expect(&[("Tapo", &["tapo:2", "tapo:1"])]));

    // Album art: the phone's own picture, never an older track's, else the player logo.
    let track = |title: &str, art: &str| {
        ConnectionEvent::Mpris((
            DeviceId("p".into()),
            Mpris::Info(MprisPlayer {
                player: "Spotify".into(),
                title: Some(title.into()),
                album_art_url: Some(art.into()),
                ..Default::default()
            }),
        ))
    };
    let art_ready = |art: &str| -> Result<ConnectionEvent, std::io::Error> {
        // Cached like the engine names it; a 1x1 PNG, decoded by content as the real JPEGs are.
        let path = std::env::temp_dir().join(format!("lasso-test_{}.art", album_art_key(art)));
        std::fs::write(&path, PNG_1X1)?;
        Ok(ConnectionEvent::Mpris((
            DeviceId("p".into()),
            Mpris::TransferringArt {
                player: "Spotify".into(),
                album_art_url: path.to_string_lossy().into_owned(),
                transferring_album_art: false,
            },
        )))
    };
    state.apply(track("One", "content://art/1"));
    live::refresh(&ui, &state, &all);
    assert_eq!(
        ui.get_track_art().size().width,
        0,
        "logo until the art arrives"
    );
    state.apply(art_ready("content://art/1")?);
    live::refresh(&ui, &state, &all);
    assert_eq!(ui.get_track_art().size().width, 1, "the phone's picture");
    assert!(
        !ui.get_can_shuffle() && ui.get_loop_status().is_empty(),
        "no shuffle/repeat buttons when the peer does not report them"
    );
    state.apply(track("Two", "content://art/2"));
    state.apply(art_ready("content://art/1")?);
    live::refresh(&ui, &state, &all);
    assert_eq!(
        ui.get_track_art().size().width,
        0,
        "a late download for the old track is ignored"
    );

    // Selecting the tablet shows its (empty) data, not the phone's.
    ui.set_selected_device(1);
    live::refresh(&ui, &state, &all);
    assert_eq!(ui.get_commands().row_count(), 0);
    assert_eq!(ui.get_notices().row_count(), 0);
    std::fs::remove_file(icon)?;
    Ok(())
}
