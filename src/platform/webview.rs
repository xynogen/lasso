//! WebView2 host. Browser policy is supplied by the caller; COM stays on the UI thread.

use std::{cell::Cell, path::PathBuf};

use anyhow::Context;
use slint::{Window, winit_030::WinitWindowAccessor};
use webview2_com::{
    ClearBrowsingDataCompletedHandler, Microsoft::Web::WebView2::Win32::*,
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, take_pwstr,
};
use windows::core::{BOOL, Interface, PWSTR};
use wry::{
    PermissionKind, PermissionResponse, Rect, Theme, WebContext, WebView, WebViewBuilder,
    WebViewBuilderExtWindows, WebViewExtWindows,
    dpi::{PhysicalPosition, PhysicalSize},
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Viewport {
    pub bounds: [f32; 4],
    pub visible: bool,
    pub dark: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Navigation {
    Embed,
    External,
    Block,
}

pub(crate) struct Browser {
    view: WebView,
    viewport: Cell<Option<Viewport>>,
}

impl Browser {
    pub fn open(
        window: &Window,
        profile: PathBuf,
        script: &str,
        navigate: fn(&str, bool, bool) -> Navigation,
        message: impl Fn(&str, &str) + 'static,
        failed: impl Fn() + 'static,
        downloaded: impl Fn(Option<PathBuf>, bool) + 'static,
    ) -> anyhow::Result<Self> {
        let mut context = WebContext::new(Some(profile));
        let view = window
            .with_winit_window(|window| {
                WebViewBuilder::new_with_web_context(&mut context)
                    .with_visible(false)
                    .with_focused(false)
                    .with_default_context_menus(false)
                    .with_browser_accelerator_keys(false)
                    .with_additional_browser_args("--disable-features=msWebOOUI,msPdfOOUI")
                    // Only URLs the page may embed (its origin and its own blobs) download.
                    // WebView2 picks a free name in the Downloads folder.
                    .with_download_started_handler(move |uri, _| {
                        navigate(&uri, false, false) == Navigation::Embed
                    })
                    .with_download_completed_handler(move |_, path, ok| downloaded(path, ok))
                    .with_permission_handler(|kind| match kind {
                        PermissionKind::Notifications => PermissionResponse::Allow,
                        _ => PermissionResponse::Deny,
                    })
                    .with_initialization_script_for_main_only(script, true)
                    .with_ipc_handler(move |request| {
                        message(&request.uri().to_string(), request.body())
                    })
                    .build_as_child(window)
            })
            .context("Slint window has no native host")??;
        Self::bind_navigation(&view, navigate, failed)?;
        Ok(Self {
            view,
            viewport: Cell::new(None),
        })
    }

    #[allow(unsafe_code)]
    fn bind_navigation(
        view: &WebView,
        decide: fn(&str, bool, bool) -> Navigation,
        failed: impl Fn() + 'static,
    ) -> anyhow::Result<()> {
        let web = view.webview();
        let open = |url: String| {
            if let Err(error) = webbrowser::open(&url) {
                tracing::warn!(%error, "could not open the default browser");
            }
        };
        // SAFETY: Wry owns the live WebView2 apartment on this thread. Registration
        // tokens and event outputs are written to valid storage; take_pwstr frees COM strings.
        unsafe {
            web.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        args.SetCancel(true)?;
                        let (mut clicked, mut redirected, mut uri) =
                            (BOOL(0), BOOL(0), PWSTR::null());
                        args.IsUserInitiated(&mut clicked)?;
                        args.IsRedirected(&mut redirected)?;
                        args.Uri(&mut uri)?;
                        let uri = take_pwstr(uri);
                        match decide(&uri, clicked.as_bool() && !redirected.as_bool(), false) {
                            Navigation::Embed => args.SetCancel(false)?,
                            Navigation::External => open(uri),
                            Navigation::Block => (),
                        }
                    }
                    Ok(())
                })),
                &mut 0,
            )?;
            web.add_FrameNavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        args.SetCancel(true)?;
                        let mut uri = PWSTR::null();
                        args.Uri(&mut uri)?;
                        let uri = take_pwstr(uri);
                        // WhatsApp's viewer frames start blank, then load the page's blob.
                        if uri == "about:blank" || decide(&uri, false, false) == Navigation::Embed {
                            args.SetCancel(false)?;
                        }
                    }
                    Ok(())
                })),
                &mut 0,
            )?;
            web.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(move |sender, args| {
                    if let Some(args) = args {
                        args.SetHandled(true)?;
                        let (mut clicked, mut uri) = (BOOL(0), PWSTR::null());
                        args.IsUserInitiated(&mut clicked)?;
                        args.Uri(&mut uri)?;
                        let uri = take_pwstr(uri);
                        match decide(&uri, clicked.as_bool(), true) {
                            Navigation::External => open(uri),
                            // A blob only works in the page that made it, so the page opens it.
                            Navigation::Embed => {
                                if let Some(view) = sender {
                                    let script = format!(
                                        "window.open({}, '_self')",
                                        serde_json::to_string(&uri).unwrap_or_default()
                                    );
                                    view.ExecuteScript(
                                        &windows::core::HSTRING::from(script),
                                        None::<&ICoreWebView2ExecuteScriptCompletedHandler>,
                                    )?;
                                }
                            }
                            Navigation::Block => (),
                        }
                    }
                    Ok(())
                })),
                &mut 0,
            )?;
            web.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                        args.WebErrorStatus(&mut status)?;
                        if status != COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN
                            && status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                        {
                            failed();
                        }
                    }
                    Ok(())
                })),
                &mut 0,
            )?;
        }
        Ok(())
    }

    pub fn show(&self, viewport: Viewport) -> anyhow::Result<()> {
        let old = self.viewport.get();
        if old.is_none_or(|old| old.dark != viewport.dark) {
            self.view.set_theme(if viewport.dark {
                Theme::Dark
            } else {
                Theme::Light
            })?;
        }
        if old.is_none_or(|old| old.bounds != viewport.bounds) {
            let [x, y, width, height] = viewport.bounds;
            self.view.set_bounds(Rect {
                position: PhysicalPosition::new(x.round() as i32, y.round() as i32).into(),
                size: PhysicalSize::new(
                    width.round().max(1.0) as u32,
                    height.round().max(1.0) as u32,
                )
                .into(),
            })?;
        }
        if old.is_none_or(|old| old.visible != viewport.visible) {
            self.view.set_visible(viewport.visible)?;
        }
        self.viewport.set(Some(viewport));
        Ok(())
    }

    pub fn load(&self, url: &str) -> anyhow::Result<()> {
        Ok(self.view.load_url(url)?)
    }

    #[allow(unsafe_code)]
    pub fn clear_session(&self, done: impl Fn(bool) + 'static) -> anyhow::Result<()> {
        // SAFETY: the WebView and profile belong to the current UI-thread apartment.
        unsafe {
            self.view
                .webview()
                .cast::<ICoreWebView2_13>()?
                .Profile()?
                .cast::<ICoreWebView2Profile2>()?
                .ClearBrowsingDataAll(&ClearBrowsingDataCompletedHandler::create(Box::new(
                    move |result| {
                        done(result.is_ok());
                        Ok(())
                    },
                )))?;
        }
        Ok(())
    }
}
