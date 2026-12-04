// Each integration-test binary uses a different subset of these helpers.
#![allow(dead_code)]

use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use kdeconnect_core::{
    device::{Device, DeviceId, PairState},
    event::ConnectionEvent,
};
use lasso::ui::MainWindow;
use slint::platform::{
    Platform, PlatformError, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Headless(Rc<MinimalSoftwareWindow>);

thread_local! {
    static TEST_TIME: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

pub fn advance_animations(ms: u64) {
    TEST_TIME.with(|time| time.set(time.get() + Duration::from_millis(ms)));
    slint::platform::update_timers_and_animations();
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }

    fn duration_since_start(&self) -> Duration {
        TEST_TIME.get()
    }
}

/// A window on Slint's software renderer, so tests never open a desktop window.
pub fn headless_window() -> Result<MainWindow, Box<dyn std::error::Error>> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window)))?;
    Ok(MainWindow::new()?)
}

pub fn connected(id: &str, name: &str, state: PairState) -> ConnectionEvent {
    ConnectionEvent::Connected((
        DeviceId(id.into()),
        Device {
            name: name.into(),
            device_id: DeviceId(id.into()),
            pair_state: state,
            ..Default::default()
        },
    ))
}

/// A file removed when the test ends, including after a failed assertion.
pub struct TempFile(PathBuf);

impl TempFile {
    pub fn new(name: &str, bytes: &[u8]) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("lasso-test-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes)?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
