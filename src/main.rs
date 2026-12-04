use slint::ComponentHandle;
use std::{cell::OnceCell, error::Error, io, path::PathBuf, rc::Rc, time::Duration};

use lasso::ui::{MainWindow, Tray};

type AppResult = Result<(), Box<dyn Error>>;

fn main() -> AppResult {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,kdeconnect_core=info".into()),
        )
        .init();
    #[cfg(target_os = "linux")]
    if let Some(arg) = std::env::args_os().nth(1)
        && lasso::live::run_web_chat_worker(&arg)?
    {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    let whatsapp = std::env::var_os("LASSO_SNAPSHOT").is_none()
        && std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty());
    #[cfg(target_os = "linux")]
    if whatsapp {
        use slint::winit_030::winit::{
            event_loop::EventLoop, platform::x11::EventLoopBuilderExtX11,
        };
        let mut builder = EventLoop::with_user_event();
        builder.with_x11();
        slint::BackendSelector::new()
            .with_winit_event_loop_builder(builder)
            // XWayland must composite the native WebKit child over an opaque Slint window.
            .with_winit_window_attributes_hook(|attrs| attrs.with_transparent(false))
            .select()?;
    }
    let window = MainWindow::new()?;

    // Snapshots render built-in preview data and never touch the network.
    if let Some(path) = std::env::var_os("LASSO_SNAPSHOT") {
        window.on_action(|action| eprintln!("preview: {action:?}"));
        window.on_run_command(|id| eprintln!("preview: run-command {id}"));
        window.on_dismiss_notice(|id| eprintln!("preview: dismiss-notice {id}"));
        window.on_dismiss_group(|app| eprintln!("preview: dismiss-group {app}"));
        return snapshot(&window, path.into());
    }
    let tray = tray(&window)?;
    let _live = if std::env::var_os("LASSO_PREVIEW").is_none() {
        // Fails if KDE Connect already owns port 1716; it shares our config.
        Some(
            lasso::live::start(&window, Some(&tray), lasso::platform::native())
                .map_err(|e| format!("KDE Connect engine: {e:#}"))?,
        )
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let _web_chats = whatsapp.then(|| lasso::live::bind_web_chats(&window));
    window.show()?;
    slint::run_event_loop_until_quit()?;
    Ok(())
}

fn tray(window: &MainWindow) -> Result<Tray, slint::PlatformError> {
    let tray = Tray::new()?;
    let weak = window.as_weak();
    let show = move |connect: bool| {
        let Some(window) = weak.upgrade() else { return };
        if let Err(error) = window.show() {
            eprintln!("Could not open Lasso: {error}");
        }
        if connect {
            window.set_connecting(true);
        }
    };
    let open = show.clone();
    tray.on_open(move || open(false));
    tray.on_connect_device(move || show(true));
    tray.on_quit(|| {
        if let Err(error) = slint::quit_event_loop() {
            eprintln!("Could not quit Lasso: {error}");
        }
    });
    tray.show()?;
    Ok(tray)
}

fn snapshot_selection(value: &str, devices: usize) -> Option<(i32, i32)> {
    let (device, section) = value.split_once(',')?;
    let device = device.trim().parse::<usize>().ok()?;
    let section = section.trim().parse::<i32>().ok()?;
    (device < devices && (0..=3).contains(&section))
        .then_some((i32::try_from(device).ok()?, section))
}

/// Render without a tray, write RGBA, and print the image dimensions.
fn snapshot(window: &MainWindow, path: PathBuf) -> AppResult {
    use slint::{
        Model,
        platform::{Key, WindowEvent},
    };

    if let Ok(dark) = std::env::var("LASSO_DARK") {
        window.invoke_set_dark(dark == "1");
    }
    if let Ok(selection) = std::env::var("LASSO_SELECT") {
        let (device, section) = snapshot_selection(&selection, window.get_devices().row_count())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "LASSO_SELECT must be device,section with valid indexes",
                )
            })?;
        window.set_selected_device(device);
        window.set_selected_section(section);
    }
    let tabs = std::env::var("LASSO_TABS").map_or(Ok(0u16), |value| value.parse())?;
    let weak = window.as_weak();
    let result = Rc::new(OnceCell::new());
    let output = result.clone();
    // Input tests (xdotool) need longer than the default 500 ms to drag and animate.
    let wait = std::env::var("LASSO_SNAPSHOT_MS").map_or(Ok(500u64), |value| value.parse())?;
    slint::Timer::single_shot(Duration::from_millis(wait), move || {
        let capture = || -> AppResult {
            let window = weak
                .upgrade()
                .ok_or_else(|| io::Error::other("snapshot window closed"))?;
            for _ in 0..tabs {
                let text: slint::SharedString = Key::Tab.into();
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                window
                    .window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
            }
            let pixels = window.window().take_snapshot()?;
            std::fs::write(&path, pixels.as_bytes())?;
            println!("{}x{}", pixels.width(), pixels.height());
            Ok(())
        };
        let captured = capture();
        let quit = slint::quit_event_loop();
        let _ = output.set(captured.and_then(|()| Ok(quit?)));
    });
    window.show()?;
    slint::run_event_loop()?;
    Rc::try_unwrap(result)
        .ok()
        .and_then(OnceCell::into_inner)
        .ok_or_else(|| io::Error::other("snapshot did not complete"))?
}

#[cfg(test)]
mod tests {
    use super::snapshot_selection;

    #[test]
    fn snapshot_rejects_invalid_indexes_and_trailing_fields() {
        assert_eq!(snapshot_selection(" 2, 3 ", 3), Some((2, 3)));
        for invalid in ["3,0", "-1,0", "0,4", "0,-1", "0,0,1", "0", "x,1"] {
            assert_eq!(snapshot_selection(invalid, 3), None, "{invalid}");
        }
    }
}
