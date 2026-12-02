mod support;

use std::{cell::RefCell, rc::Rc};

use lasso::ui::CommandPreview;
use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, ModelRc, SharedString,
    platform::{PointerEventButton, WindowEvent},
};
use support::{TestResult, headless_window};

const COMMANDS_TAB: LogicalPosition = LogicalPosition::new(90.0, 288.0);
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
fn sidebar_opens_commands_and_run_emits_id() -> TestResult {
    let ui = headless_window()?;
    ui.set_commands(ModelRc::from([CommandPreview {
        id: "test-command-42".into(),
        name: "Sample action".into(),
        detail: "Injected test data".into(),
    }]));
    ui.window().set_size(LogicalSize::new(1000.0, 680.0));
    let received = Rc::new(RefCell::new(Vec::<SharedString>::new()));
    let events = received.clone();
    ui.on_run_command(move |id| events.borrow_mut().push(id));
    ui.show()?;

    click(&ui, COMMANDS_TAB);
    click(&ui, RUN_BUTTON);

    assert_eq!(ui.get_selected_section(), 3);
    assert_eq!(received.borrow().as_slice(), &["test-command-42"]);
    Ok(())
}
