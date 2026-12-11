// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;

use anyhow::{Context, Result};
use block2::Block;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{
    NSDictionary, NSError, NSHTTPURLResponse, NSKeyValueObservingOptions,
    NSObjectNSKeyValueObserverRegistration, NSObjectProtocol, NSString, NSURL, NSURLRequest,
};
use objc2_web_kit::{
    WKBackForwardListItem, WKContentWorld, WKNavigation, WKNavigationAction,
    WKNavigationActionPolicy, WKNavigationDelegate, WKNavigationResponse,
    WKNavigationResponsePolicy, WKNavigationType, WKScriptMessage, WKScriptMessageHandler,
    WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView,
};
use tauri::{Url, Window};
use wry::WebViewExtMacOS;

use super::{Failure, allowed_page, current, tell_browser};

const PLAYER_WORLD: &str = "torrplay-remote-player";
const PLAYER_HANDLER: &str = "torrplayRemotePlayer";

pub(super) fn isolated_view() -> wry::WebViewBuilder<'static> {
    use wry::WebViewBuilderExtDarwin as _;

    // macOS 15 and later support a persistent named store for this raw view.
    // This UUID is reserved for the remote window, independent of its origin.
    wry::WebViewBuilder::new().with_data_store_identifier(*b"TorrPlay.Remote!")
}

pub(super) fn set_title_tooltip(window: &Window, address: &str) {
    if let Ok(native) = window.ns_window() {
        // The window and its standard buttons are live on the main thread during setup.
        let native: &objc2_app_kit::NSWindow = unsafe { &*native.cast() };
        if let Some(close) = native.standardWindowButton(objc2_app_kit::NSWindowButton::CloseButton)
            && let Some(bar) = unsafe { close.superview() }
        {
            bar.setToolTip(Some(&NSString::from_str(address)));
        }
    }
}

pub(super) fn set_parent_enabled(window: &Window, enabled: bool) {
    if let Ok(native) = window.ns_window() {
        // Tauri's macOS set_enabled(false) attaches a blank modal sheet.
        // The owned dialog has its own window and must be able to take focus.
        // This function runs on the main thread while the parent is alive.
        let native: &objc2_app_kit::NSWindow = unsafe { &*native.cast() };
        native.setIgnoresMouseEvents(!enabled);
    }
}

struct State {
    own: Url,
    window: Window,
    navigation: RefCell<Option<PendingNavigation>>,
    valid_history: RefCell<VecDeque<Retained<WKBackForwardListItem>>>,
}

struct PendingNavigation {
    // WebKit can restore a back/forward item without a WKNavigation object.
    native: Option<Retained<WKNavigation>>,
    valid_response: Option<bool>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = State]
    struct RemoteDelegate;

    unsafe impl NSObjectProtocol for RemoteDelegate {}

    unsafe impl WKScriptMessageHandler for RemoteDelegate {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        unsafe fn received_player_message(
            &self,
            _controller: &WKUserContentController,
            message: &WKScriptMessage,
        ) {
            let frame = unsafe { message.frameInfo() };
            if !unsafe { frame.isMainFrame() } {
                return;
            }
            let Some(remote) = current().filter(|remote| remote.window.label() == self.ivars().window.label()) else { return };
            let Some(url) = (unsafe { frame.request() }).URL().and_then(|url| url.absoluteString()) else { return };
            if let Ok(body) = unsafe { message.body() }.downcast::<NSString>() {
                remote.dispatch_ipc(&url.to_string(), &body.to_string());
            }
        }
    }

    impl RemoteDelegate {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn url_changed(
            &self,
            _key: Option<&NSString>,
            _object: Option<&AnyObject>,
            _change: Option<&NSDictionary<NSString, AnyObject>>,
            _context: *mut c_void,
        ) {
            if let Some(remote) = current() {
                let view = &remote.observer.view;
                // A same-document history update can add an item without
                // another response. The current document was already checked.
                if remote.page_ready.get() && !remote.navigating.get() && !unsafe { view.isLoading() } {
                    self.remember_history(view);
                    remote.bridge.invalidate(false);
                }
            }
        }
    }

    unsafe impl WKNavigationDelegate for RemoteDelegate {
        #[unsafe(method(webView:didStartProvisionalNavigation:))]
        fn started(&self, _view: &WKWebView, navigation: Option<&WKNavigation>) {
            if current().is_some_and(|remote| {
                (navigation.is_some() || !remote.waiting_for_page.get()) &&
                    remote.navigation_started()
            }) {
                // WebKit supplies a live object for this callback when one
                // exists. Retain it until this navigation settles or is replaced.
                let native = navigation.and_then(|navigation| unsafe {
                    Retained::retain(ptr::from_ref(navigation).cast_mut())
                });
                self.ivars().navigation.replace(Some(PendingNavigation {
                    native,
                    valid_response: None,
                }));
            }
        }

        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn policy(
            &self, _view: &WKWebView, action: &WKNavigationAction,
            decide: &Block<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            // WebKit keeps the navigation objects alive for this delegate callback.
            let (allowed, notify) = unsafe {
                let target = action.targetFrame();
                let allowed = !action.shouldPerformDownload()
                    && target.is_some()
                    && action.request().URL().and_then(|url| url.absoluteString())
                        .is_some_and(|url| allowed_page(&self.ivars().own, &url.to_string()));
                let notify = target.is_some_and(|frame| frame.isMainFrame())
                    || action.navigationType() == WKNavigationType::LinkActivated;
                (allowed, notify)
            };
            decide.call((if allowed { WKNavigationActionPolicy::Allow } else { WKNavigationActionPolicy::Cancel },));
            if !allowed && notify {
                tell_browser(&self.ivars().window);
            }
        }

        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        fn response(
            &self, _view: &WKWebView, navigation: &WKNavigationResponse,
            decide: &Block<dyn Fn(WKNavigationResponsePolicy)>,
        ) {
            let (show, main, valid) = unsafe {
                let response = navigation.response();
                let http = response.downcast::<NSHTTPURLResponse>().ok();
                let show = navigation.canShowMIMEType();
                let valid = show && http.as_ref().is_some_and(|response| {
                    response.statusCode() == 200
                        && response.MIMEType().is_some_and(|mime| mime.to_string() == "text/html")
                        && response.URL().and_then(|url| url.absoluteString())
                            .is_some_and(|url| allowed_page(&self.ivars().own, &url.to_string()))
                });
                (show, navigation.isForMainFrame(), valid)
            };
            if main && let Some(pending) = self.ivars().navigation.borrow_mut().as_mut() {
                pending.valid_response = Some(valid);
            }
            decide.call((if show { WKNavigationResponsePolicy::Allow } else { WKNavigationResponsePolicy::Cancel },));
            if !show && main {
                tell_browser(&self.ivars().window);
            }
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn finished(&self, view: &WKWebView, navigation: Option<&WKNavigation>) {
            if let Some(pending) = self.take_navigation(navigation) && let Some(remote) = current() {
                let valid = pending.valid_response.unwrap_or_else(|| self.has_valid_history(view));
                if valid {
                    self.remember_history(view);
                } else {
                    self.forget_history(view);
                }
                remote.navigation_finished(valid.then_some(()).ok_or(Failure::Page));
            }
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn provisional_error(&self, _view: &WKWebView, navigation: Option<&WKNavigation>, error: &NSError) {
            self.failed(navigation, error, None);
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn error(&self, view: &WKWebView, navigation: Option<&WKNavigation>, error: &NSError) {
            self.failed(navigation, error, Some(view));
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn terminated(&self, view: &WKWebView) {
            if let Some(remote) = current().filter(|remote| ptr::eq(view, &*remote.observer.view)) {
                remote.bridge.invalidate(false);
                if remote.attempt.load(std::sync::atomic::Ordering::Acquire) {
                    remote.finish(Err(Failure::Page));
                } else if remote.page_ready.get() {
                    remote.show_load_error(Failure::Page);
                }
            }
        }
    }
);

impl RemoteDelegate {
    fn has_valid_history(&self, view: &WKWebView) -> bool {
        // A back/forward cache restore can finish without a new response.
        // Require WebKit's exact previously validated history item.
        unsafe { view.backForwardList().currentItem() }.is_some_and(|current| {
            self.ivars()
                .valid_history
                .borrow()
                .iter()
                .any(|item| ptr::eq(&**item, &*current))
        })
    }

    fn remember_history(&self, view: &WKWebView) {
        if let Some(current) = unsafe { view.backForwardList().currentItem() } {
            let mut history = self.ivars().valid_history.borrow_mut();
            history.retain(|item| !ptr::eq(&**item, &*current));
            history.push_front(current);
            history.truncate(128);
        }
    }

    fn forget_history(&self, view: &WKWebView) {
        if let Some(current) = unsafe { view.backForwardList().currentItem() } {
            self.ivars()
                .valid_history
                .borrow_mut()
                .retain(|item| !ptr::eq(&**item, &*current));
        }
    }

    fn take_navigation(&self, navigation: Option<&WKNavigation>) -> Option<PendingNavigation> {
        let mut pending = self.ivars().navigation.borrow_mut();
        match (navigation, pending.as_ref()?.native.as_deref()) {
            (Some(actual), Some(expected)) if ptr::eq(actual, expected) => pending.take(),
            (None, None) => pending.take(),
            _ => None,
        }
    }

    fn failed(
        &self,
        navigation: Option<&WKNavigation>,
        error: &NSError,
        committed_view: Option<&WKWebView>,
    ) {
        if self.take_navigation(navigation).is_none() {
            return;
        }
        let Some(remote) = current() else { return };
        match (error.domain().to_string().as_str(), error.code()) {
            ("NSURLErrorDomain", -999) | ("WebKitErrorDomain", 102) => remote.navigation_canceled(),
            (domain, code) => {
                if let Some(view) = committed_view {
                    self.forget_history(view);
                }
                let failure = if domain == "NSURLErrorDomain" && (-1204..=-1201).contains(&code) {
                    Failure::Certificate
                } else {
                    Failure::Page
                };
                remote.navigation_finished(Err(failure));
            }
        }
    }
}

pub(super) struct Observer {
    delegate: Retained<RemoteDelegate>,
    view: Retained<WKWebView>,
}

impl Observer {
    pub(super) fn install(view: &wry::WebView, window: &Window, own: Url) -> Result<Self> {
        let mtm = MainThreadMarker::new()
            .context("installing the remote navigation policy off the main thread")?;
        let delegate = mtm.alloc().set_ivars(State {
            own,
            window: window.clone(),
            navigation: RefCell::new(None),
            valid_history: RefCell::default(),
        });
        // Both objects live on the main thread, and the observer is removed
        // while both are still alive. The separate delegate owns all policy.
        let delegate: Retained<RemoteDelegate> = unsafe { msg_send![super(delegate), init] };
        let view = Retained::into_super(view.webview());
        let object: &NSObject = view.as_ref();
        unsafe {
            view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            let controller = view.configuration().userContentController();
            let world = WKContentWorld::worldWithName(&NSString::from_str(PLAYER_WORLD), mtm);
            let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                mtm.alloc(),
                &NSString::from_str(super::super::ipc::WEBKIT_SCRIPT),
                WKUserScriptInjectionTime::AtDocumentStart,
                true,
                &world,
            );
            controller.addScriptMessageHandler_contentWorld_name(
                ProtocolObject::from_ref(&*delegate),
                &world,
                &NSString::from_str(PLAYER_HANDLER),
            );
            controller.addUserScript(&script);
            object.addObserver_forKeyPath_options_context(
                &delegate,
                &NSString::from_str("URL"),
                NSKeyValueObservingOptions::empty(),
                ptr::null_mut(),
            );
        }
        Ok(Self { delegate, view })
    }

    pub(super) fn reply(&self, script: &str) {
        // Wry's original navigation delegate drains its script queue on
        // commit. The remote view replaces that delegate and delivers replies
        // directly in the page world of the main frame.
        unsafe {
            self.view
                .evaluateJavaScript_completionHandler(&NSString::from_str(script), None);
        }
    }

    pub(super) fn load(&self, own: &Url) -> bool {
        let Some(url) = NSURL::URLWithString(&NSString::from_str(own.as_str())) else {
            return false;
        };
        // The observer retains the exact navigation returned by this request.
        let navigation = unsafe { self.view.loadRequest(&NSURLRequest::requestWithURL(&url)) };
        let started = navigation.is_some();
        self.delegate
            .ivars()
            .navigation
            .replace(navigation.map(|native| PendingNavigation {
                native: Some(native),
                valid_response: None,
            }));
        started
    }

    pub(super) fn stop(&self) {
        self.delegate.ivars().navigation.take();
        // Cancel after clearing identity so WebKit cannot settle a later attempt.
        unsafe { self.view.stopLoading() };
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        let object: &NSObject = self.view.as_ref();
        // This is the same live observer and key registered in install.
        unsafe {
            self.view.setNavigationDelegate(None);
            self.view
                .configuration()
                .userContentController()
                .removeScriptMessageHandlerForName_contentWorld(
                    &NSString::from_str(PLAYER_HANDLER),
                    &WKContentWorld::worldWithName(
                        &NSString::from_str(PLAYER_WORLD),
                        self.view.mtm(),
                    ),
                );
            object.removeObserver_forKeyPath(&self.delegate, &NSString::from_str("URL"));
        }
    }
}
