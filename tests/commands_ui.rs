mod support;

use std::{cell::RefCell, rc::Rc};

use lasso::ui::{CommandPreview, Device, DeviceAction};
use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, Model, ModelRc, SharedString, VecModel,
    platform::{PointerEventButton, WindowEvent},
};
use support::{TestResult, advance_animations, headless_window};

const COMMANDS_TAB: LogicalPosition = LogicalPosition::new(90.0, 306.0);
const RUN_BUTTON: LogicalPosition = LogicalPosition::new(940.0, 140.0);

fn click(ui: &lasso::ui::MainWindow, position: LogicalPosition) {
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    for event in [
        WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        },
    ] {
        ui.window().dispatch_event(event);
    }
}

#[test]
fn audio_bar_chevron_resizes_the_panel_without_changing_playback() -> TestResult {
    let ui = headless_window()?;
    ui.set_whatsapp_enabled(true);
    ui.set_selected_section(4);
    ui.set_bar_has_media(true);
    ui.set_bar_playing(true);
    ui.show()?;
    for width in [1000.0, 1400.0] {
        ui.window().set_size(LogicalSize::new(width, 680.0));
        let expanded = ui.get_whatsapp_height();
        click(&ui, LogicalPosition::new(width - 48.0, 642.0));
        advance_animations(300);
        let collapsed = ui.get_whatsapp_height();
        assert!(collapsed > expanded);
        ui.set_bar_title("A long title ".repeat(20).into());
        ui.set_bar_length_ms(0.0);
        assert_eq!(ui.get_whatsapp_height(), collapsed);
        assert!(ui.get_bar_playing());
        click(&ui, LogicalPosition::new(width - 48.0, 662.0));
        advance_animations(300);
        assert_eq!(ui.get_whatsapp_height(), expanded);
    }
    Ok(())
}

#[test]
fn sidebar_opens_commands_and_run_emits_id() -> TestResult {
    let ui = headless_window()?;
    ui.set_whatsapp_enabled(true);
    ui.set_commands(ModelRc::from([CommandPreview {
        id: "test-command-42".into(),
        name: "Sample action ".repeat(50).into(),
        detail: "Injected test data ".repeat(50).into(),
    }]));
    ui.window().set_size(LogicalSize::new(1000.0, 680.0));
    let received = Rc::new(RefCell::new(Vec::<SharedString>::new()));
    let events = received.clone();
    ui.on_run_command(move |id| events.borrow_mut().push(id));
    let actions = Rc::new(RefCell::new(Vec::new()));
    let device_events = actions.clone();
    ui.on_action(move |action| device_events.borrow_mut().push(action));
    ui.show()?;

    click(&ui, LogicalPosition::new(39.0, 44.0));
    assert!(actions.borrow().is_empty());
    click(&ui, LogicalPosition::new(39.0, 44.0));
    click(&ui, COMMANDS_TAB);
    click(&ui, RUN_BUTTON);

    assert_eq!(ui.get_selected_section(), 3);
    assert_eq!(received.borrow().as_slice(), &["test-command-42"]);
    click(&ui, LogicalPosition::new(940.0, 200.0));
    assert_eq!(actions.borrow().as_slice(), &[DeviceAction::Find]);
    assert_eq!(received.borrow().as_slice(), &["test-command-42"]);
    Ok(())
}

#[test]
fn notification_group_header_toggles_without_dismissing() -> TestResult {
    let ui = headless_window()?;
    ui.window().set_size(LogicalSize::new(1200.0, 680.0));
    ui.show()?;
    let expanded = || ui.get_notices().row_data(0).map(|group| group.expanded);
    assert_eq!(expanded(), Some(true));
    click(&ui, LogicalPosition::new(620.0, 273.0));
    assert_eq!(expanded(), Some(false));
    click(&ui, LogicalPosition::new(620.0, 273.0));
    assert_eq!(expanded(), Some(true));
    assert_eq!(ui.get_notices().row_count(), 3);
    Ok(())
}

#[test]
fn whatsapp_is_available_without_an_android_connection() -> TestResult {
    let ui = headless_window()?;
    ui.set_devices(ModelRc::default());
    ui.set_whatsapp_enabled(true);
    ui.window().set_size(LogicalSize::new(1000.0, 680.0));
    ui.show()?;
    click(&ui, LogicalPosition::new(90.0, 154.0));
    assert_eq!(ui.get_selected_section(), 4);
    assert!(ui.get_whatsapp_visible());
    assert!(ui.get_whatsapp_width() > 0.0);
    assert!(ui.get_whatsapp_height() > 0.0);
    let width = ui.get_whatsapp_width();
    let height = ui.get_whatsapp_height();
    ui.set_web_download_ready(true);
    ui.set_web_download_status("Saved to Downloads: photo.jpg".into());
    assert!((1.0..=80.0).contains(&ui.get_whatsapp_toast_height()));
    assert!(ui.get_whatsapp_toast_width() <= 480.0);
    assert_eq!(ui.get_whatsapp_height(), height);
    assert_eq!(ui.get_whatsapp_width(), width);
    ui.set_web_download_status("".into());
    assert_eq!(ui.get_whatsapp_toast_height(), 0.0);
    // Only the dedicated toggle collapses the sidebar.
    click(&ui, LogicalPosition::new(150.0, 12.0));
    assert_eq!(ui.get_whatsapp_x(), 260.0);
    click(&ui, LogicalPosition::new(226.0, 44.0));
    assert!(ui.get_whatsapp_x() > 72.0);
    advance_animations(100);
    assert!((72.0..260.0).contains(&ui.get_whatsapp_x()));
    advance_animations(100);
    assert_eq!(ui.get_whatsapp_x(), 72.0);
    assert_eq!(ui.get_whatsapp_width(), width + 188.0);
    assert_eq!(ui.get_selected_section(), 4);
    // Mid-rail is the page list; only the top bar expands the rail.
    click(&ui, LogicalPosition::new(36.0, 350.0));
    assert_eq!(ui.get_whatsapp_x(), 72.0);
    click(&ui, LogicalPosition::new(36.0, 44.0));
    assert!(ui.get_whatsapp_x() < 260.0);
    advance_animations(100);
    assert!((72.0..260.0).contains(&ui.get_whatsapp_x()));
    advance_animations(100);
    assert_eq!(ui.get_whatsapp_x(), 260.0);
    assert_eq!(ui.get_whatsapp_width(), width);
    ui.window().set_size(LogicalSize::new(1600.0, 880.0));
    assert_eq!(ui.get_whatsapp_width(), width + 600.0);
    assert_eq!(ui.get_whatsapp_height(), height + 200.0);
    ui.set_connecting(true);
    assert!(!ui.get_whatsapp_visible());
    ui.set_connecting(false);
    ui.set_whatsapp_error("Could not run the embedded browser.".into());
    assert!(!ui.get_whatsapp_visible());
    // "Try again", centred under the error in the 1340 x 803 panel.
    click(&ui, LogicalPosition::new(930.0, 470.0));
    assert_eq!(ui.get_whatsapp_error(), "");
    assert!(ui.get_whatsapp_visible());
    ui.set_whatsapp_error("Could not run the embedded browser.".into());
    click(&ui, LogicalPosition::new(90.0, 106.0));
    click(&ui, LogicalPosition::new(90.0, 154.0));
    assert_eq!(ui.get_whatsapp_error(), "");
    Ok(())
}

#[test]
fn whatsapp_disconnect_asks_before_clearing_the_session() -> TestResult {
    let ui = headless_window()?;
    ui.set_devices(ModelRc::default());
    ui.set_whatsapp_enabled(true);
    ui.window().set_size(LogicalSize::new(1000.0, 680.0));
    ui.show()?;
    let whatsapp = LogicalPosition::new(90.0, 154.0);
    click(&ui, whatsapp);
    click(&ui, LogicalPosition::new(700.0, 400.0));
    let height = ui.get_whatsapp_height();
    assert!(height > 0.0);
    let top = ui.get_whatsapp_y();
    ui.set_whatsapp_disconnect_available(true);
    let fired = Rc::new(RefCell::new(0));
    let count = fired.clone();
    ui.on_disconnect_whatsapp(move || *count.borrow_mut() += 1);
    let closed = Rc::new(RefCell::new(0));
    let count = closed.clone();
    ui.on_close_whatsapp(move || *count.borrow_mut() += 1);
    // The options do not take space from the chat.
    let options = LogicalPosition::new(228.0, 154.0);
    let reload = LogicalPosition::new(90.0, 202.0);
    let close = LogicalPosition::new(90.0, 250.0);
    let disconnect = LogicalPosition::new(90.0, 298.0);
    click(&ui, disconnect);
    click(&ui, disconnect);
    assert_eq!(*fired.borrow(), 0);
    click(&ui, options);
    advance_animations(300);
    // Refresh closes the menu and never disconnects.
    let reloads = ui.get_whatsapp_reloads();
    click(&ui, reload);
    advance_animations(300);
    assert_eq!(ui.get_whatsapp_reloads(), reloads + 1);
    assert_eq!(*fired.borrow(), 0);
    click(&ui, disconnect);
    assert_eq!(*fired.borrow(), 0);
    assert_eq!(ui.get_whatsapp_height(), height);
    assert_eq!(ui.get_whatsapp_y(), top);
    // Close returns to Home without reloading or disconnecting.
    click(&ui, options);
    advance_animations(300);
    click(&ui, close);
    assert_eq!(*closed.borrow(), 1);
    assert_eq!(ui.get_selected_section(), 0);
    assert!(!ui.get_whatsapp_visible());
    assert_eq!(ui.get_whatsapp_reloads(), reloads + 1);
    assert_eq!(*fired.borrow(), 0);
    ui.window().set_size(LogicalSize::new(1400.0, 740.0));
    ui.set_whatsapp_badge(200);
    click(&ui, whatsapp);
    assert!(ui.get_whatsapp_visible());
    assert!(ui.get_whatsapp_height() > height);
    click(&ui, close); // Reopening WhatsApp leaves its options collapsed.
    assert!(ui.get_whatsapp_visible());
    assert_eq!(*closed.borrow(), 1);
    click(&ui, options);
    advance_animations(300);
    click(&ui, disconnect);
    assert_eq!(*fired.borrow(), 0);
    click(&ui, LogicalPosition::new(64.0, 298.0)); // Cancel, on the same row as Confirm.
    advance_animations(300);
    click(&ui, disconnect);
    assert_eq!(*fired.borrow(), 0);
    click(&ui, LogicalPosition::new(150.0, 298.0));
    assert_eq!(*fired.borrow(), 1);
    Ok(())
}

#[test]
fn sidebar_navigation_stays_put_when_phone_data_changes() -> TestResult {
    let ui = headless_window()?;
    let device = Device {
        name: "Phone".into(),
        connected: true,
        battery: -1,
        ..Default::default()
    };
    let devices = Rc::new(VecModel::from(vec![device.clone()]));
    ui.set_devices(devices.clone().into());
    ui.set_badges(ModelRc::from([ModelRc::from([0, 0, 0])]));
    ui.set_whatsapp_enabled(true);
    ui.show()?;

    let home = LogicalPosition::new(90.0, 106.0);
    let whatsapp = LogicalPosition::new(90.0, 154.0);
    for width in [1000.0, 1400.0] {
        ui.window().set_size(LogicalSize::new(width, 680.0));
        for (connected, charging, battery, network, badge) in [
            (true, false, -1, "", 0),
            (true, false, 9, "LTE", 1),
            (true, true, 100, "A very long mobile network name", 200),
            (false, false, -1, "", 0),
        ] {
            devices.set_row_data(
                0,
                Device {
                    name: if battery == 100 {
                        "A very long phone name ".repeat(20).into()
                    } else {
                        device.name.clone()
                    },
                    network: network.into(),
                    battery,
                    charging,
                    connected,
                    ..device.clone()
                },
            );
            ui.set_whatsapp_badge(badge);
            click(&ui, home);
            assert_eq!(ui.get_selected_section(), 0);
            click(&ui, whatsapp);
            assert_eq!(ui.get_selected_section(), 4);
            assert_eq!(ui.get_whatsapp_x(), 260.0);
            assert_eq!(ui.get_whatsapp_width(), width - 260.0);
        }
    }
    Ok(())
}

#[test]
fn unpair_disappears_when_android_disconnects() -> TestResult {
    let ui = headless_window()?;
    let device = Device {
        id: "android".into(),
        name: "Android".into(),
        connected: true,
        ..Default::default()
    };
    let devices = Rc::new(VecModel::from(vec![device.clone()]));
    ui.set_devices(devices.clone().into());
    ui.set_badges(ModelRc::from([ModelRc::from([0, 0, 0])]));
    ui.window().set_size(LogicalSize::new(1000.0, 680.0));
    ui.show()?;
    assert!(ui.get_unpair_visible());
    click(&ui, LogicalPosition::new(90.0, 565.0));
    assert!(ui.get_confirming_unpair());
    devices.set_row_data(
        0,
        Device {
            connected: false,
            ..device
        },
    );
    assert!(!ui.get_unpair_visible());
    assert!(!ui.get_confirming_unpair());
    Ok(())
}
