use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, SharedString};
use std::cell::RefCell;
use std::rc::Rc;

use lasso::ui::{CommandPreview, MainWindow};

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn run_button_emits_the_injected_command_id() -> Result<(), Box<dyn std::error::Error>> {
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(adapter)))?;
    let ui = MainWindow::new()?;
    ui.set_commands(ModelRc::from([CommandPreview {
        id: "test-command-42".into(),
        name: "Sample action".into(),
        detail: "Injected test data".into(),
        ..Default::default()
    }]));
    ui.set_selected_section(4);
    ui.window().set_size(LogicalSize::new(1000.0, 680.0));
    let received = Rc::new(RefCell::new(Vec::<SharedString>::new()));
    let events = received.clone();
    ui.on_run_command(move |id| events.borrow_mut().push(id));
    ui.show()?;

    let position = LogicalPosition::new(932.0, 203.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });

    assert_eq!(received.borrow().as_slice(), &["test-command-42"]);
    Ok(())
}
