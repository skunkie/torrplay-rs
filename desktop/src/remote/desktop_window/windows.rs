// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT,
    COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED,
    COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID,
    COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED,
    COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED, ICoreWebView2, ICoreWebView2_18,
    ICoreWebView2NavigationCompletedEventArgs2,
};
use webview2_com::{
    LaunchingExternalUriSchemeEventHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, ProcessFailedEventHandler,
};
use windows_core::{BOOL, Interface};
use wry::WebViewExtWindows;

use super::{Failure, RemoteWindow, current, tell_browser};

#[cfg(feature = "service-player")]
pub(super) const PLAYER_SCRIPT: &str = r#"
    if (window === window.top) {
        window.addEventListener('torrplay-remote-player-discover', () => {
            window.dispatchEvent(new Event('torrplay-remote-player-ready'));
        });
        window.addEventListener('torrplay-remote-player-request', event => {
            if (typeof event.detail === 'string' && event.detail.length <= 4096)
                window.chrome.webview.postMessage(event.detail);
        });
    }
"#;

fn current_controller(sender: Option<ICoreWebView2>) -> Option<std::rc::Rc<RemoteWindow>> {
    let sender = sender?;
    current().filter(|remote| remote.with_view(|view| view.webview() == sender) == Some(true))
}

#[allow(unsafe_code)]
pub(super) fn observe(view: &wry::WebView, window: &tauri::Window) -> Result<()> {
    let native = view.webview();
    let notice = window.clone();
    // Register on the view's owning thread before its first navigation. COM
    // retains these event delegates for the lifetime of this controller.
    unsafe {
        let settings = native.Settings()?;
        // The remote view has no Wry IPC or host objects. WebView2's
        // top-level event delivers only the dedicated playback messages.
        settings.SetIsWebMessageEnabled(cfg!(feature = "service-player"))?;
        settings.SetAreHostObjectsAllowed(false)?;
        let mut web_messages = BOOL(0);
        let mut host_objects = BOOL(0);
        settings.IsWebMessageEnabled(&mut web_messages)?;
        settings.AreHostObjectsAllowed(&mut host_objects)?;
        anyhow::ensure!(
            web_messages.as_bool() == cfg!(feature = "service-player") && !host_objects.as_bool(),
            "the remote WebView transport configuration did not apply"
        );
        #[cfg(feature = "service-player")]
        native.add_WebMessageReceived(
            &webview2_com::WebMessageReceivedEventHandler::create(Box::new(move |sender, args| {
                if let (Some(remote), Some(args)) = (current_controller(sender), args) {
                    let mut source = windows_core::PWSTR::null();
                    args.Source(&mut source)?;
                    let source = webview2_com::take_pwstr(source);
                    let mut message = windows_core::PWSTR::null();
                    if args.TryGetWebMessageAsString(&mut message).is_ok() {
                        remote.dispatch_ipc(&source, &webview2_com::take_pwstr(message));
                    }
                }
                Ok(())
            })),
            &mut 0,
        )?;
        #[cfg(feature = "remote-ipc-smoke")]
        observe_test_messages(&native)?;
        native
            .cast::<ICoreWebView2_18>()?
            .add_LaunchingExternalUriScheme(
                &LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        args.SetCancel(true)?;
                        let mut user_initiated = BOOL(0);
                        args.IsUserInitiated(&mut user_initiated)?;
                        if user_initiated.as_bool() {
                            tell_browser(&notice);
                        }
                    }
                    Ok(())
                })),
                &mut 0,
            )?;
        #[cfg(feature = "service-player")]
        native.add_SourceChanged(
            &webview2_com::SourceChangedEventHandler::create(Box::new(|sender, args| {
                if let (Some(remote), Some(args)) = (current_controller(sender), args) {
                    let mut new_document = BOOL(0);
                    args.IsNewDocument(&mut new_document)?;
                    if !new_document.as_bool() {
                        remote.bridge.invalidate(false);
                    }
                }
                Ok(())
            })),
            &mut 0,
        )?;
        native.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(|sender, args| {
                if let (Some(remote), Some(args)) = (current_controller(sender), args) {
                    let mut canceled = BOOL(0);
                    args.Cancel(&mut canceled)?;
                    if !canceled.as_bool() && remote.navigation_started() {
                        let mut navigation = 0;
                        args.NavigationId(&mut navigation)?;
                        remote.navigation.set(Some(navigation));
                    }
                }
                Ok(())
            })),
            &mut 0,
        )?;
        native.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(|sender, args| {
                if let (Some(remote), Some(args)) = (current_controller(sender), args) {
                    let mut navigation = 0;
                    args.NavigationId(&mut navigation)?;
                    if remote.navigation.get() != Some(navigation) {
                        return Ok(());
                    }
                    let mut succeeded = BOOL(0);
                    args.IsSuccess(&mut succeeded)?;
                    let mut status = 0;
                    args.cast::<ICoreWebView2NavigationCompletedEventArgs2>()?
                        .HttpStatusCode(&mut status)?;
                    if succeeded.as_bool() && status == 200 {
                        // NavigationCompleted exposes status but no content type.
                        // Read one document property through WebView2 without a page bridge.
                        let attempt = remote.attempt.clone();
                        let generation = remote.generation.get();
                        let scheduled = remote.with_view(|view| {
                            view.evaluate_script_with_callback(
                                "document.contentType === 'text/html'",
                                move |html| {
                                    if let Some(remote) = current().filter(|remote| {
                                        Arc::ptr_eq(&remote.attempt, &attempt)
                                            && remote.generation.get() == generation
                                            && remote.navigation.get() == Some(navigation)
                                    }) {
                                        remote.navigation.set(None);
                                        remote.navigation_finished(
                                            (html == "true").then_some(()).ok_or(Failure::Page),
                                        );
                                    }
                                },
                            )
                        });
                        if !matches!(scheduled, Some(Ok(()))) {
                            remote.navigation.set(None);
                            remote.navigation_finished(Err(Failure::Page));
                        }
                        return Ok(());
                    }
                    let mut error = Default::default();
                    args.WebErrorStatus(&mut error)?;
                    remote.navigation.set(None);
                    if error == COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                        remote.navigation_canceled();
                        return Ok(());
                    }
                    let failure = if matches!(
                        error,
                        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
                            | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
                            | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID
                            | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED
                    ) {
                        Failure::Certificate
                    } else {
                        Failure::Page
                    };
                    remote.navigation_finished(Err(failure));
                }
                Ok(())
            })),
            &mut 0,
        )?;
        native.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(|sender, args| {
                let (Some(remote), Some(args)) = (current_controller(sender), args) else {
                    return Ok(());
                };
                let mut kind = Default::default();
                args.ProcessFailedKind(&mut kind)?;
                if matches!(
                    kind,
                    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                        | COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                ) && !remote.recreate_view.replace(true)
                {
                    #[cfg(feature = "service-player")]
                    remote.bridge.invalidate(false);
                    remote.page_ready.set(false);
                    remote.navigation.set(None);
                    let generation = remote.generation.get();
                    let attempt = remote.attempt.clone();
                    let window = remote.window.clone();
                    // Let the controller return from its native callback before
                    // opening a modal dialog or eventually replacing the view.
                    tauri::async_runtime::spawn(async move {
                        let _ = window.run_on_main_thread(move || {
                            if let Some(remote) = current().filter(|remote| {
                                Arc::ptr_eq(&remote.attempt, &attempt)
                                    && remote.generation.get() == generation
                                    && remote.recreate_view.get()
                            }) {
                                if remote.attempt.load(Ordering::Acquire) {
                                    remote.finish(Err(Failure::Page));
                                } else {
                                    remote.show_load_error(Failure::Page);
                                }
                            }
                        });
                    });
                }
                Ok(())
            })),
            &mut 0,
        )?;
    }
    Ok(())
}

#[allow(unsafe_code)]
pub(super) fn stop(view: &wry::WebView) {
    // This runs on the controller's owning thread, after clearing its navigation ID.
    let _ = unsafe { view.webview().Stop() };
}

#[cfg(feature = "remote-ipc-smoke")]
#[allow(unsafe_code)]
fn observe_test_messages(
    native: &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2,
) -> Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2_4, ICoreWebView2Frame2};
    use webview2_com::{
        FrameCreatedEventHandler, FrameWebMessageReceivedEventHandler,
        WebMessageReceivedEventHandler,
    };

    let Some(root) = std::env::var_os("TORRPLAY_FIXTURE_ROOT").map(std::path::PathBuf::from) else {
        return Ok(());
    };
    // These delegates record delivery only. They never dispatch to app or plugin commands.
    unsafe {
        let top = root.join("remote-ipc-top-received");
        native.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, _| {
                std::fs::write(&top, b"received")?;
                Ok(())
            })),
            &mut 0,
        )?;
        let frames = root.clone();
        native.cast::<ICoreWebView2_4>()?.add_FrameCreated(
            &FrameCreatedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let frame = args.Frame()?.cast::<ICoreWebView2Frame2>()?;
                    let child = frames.join("remote-ipc-frame-received");
                    frame.add_WebMessageReceived(
                        &FrameWebMessageReceivedEventHandler::create(Box::new(move |_, _| {
                            std::fs::write(&child, b"received")?;
                            Ok(())
                        })),
                        &mut 0,
                    )?;
                    std::fs::write(frames.join("remote-ipc-frame-observed"), b"registered")?;
                }
                Ok(())
            })),
            &mut 0,
        )?;
    }
    std::fs::write(root.join("remote-ipc-top-observed"), b"registered")?;
    Ok(())
}
