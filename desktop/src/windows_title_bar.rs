// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Shell-owned controls in the DWM caption area, above either WebView.

#![allow(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use anyhow::{Context, Result};
use tauri::menu::{ContextMenu, Menu};
use tauri::{Manager, PhysicalPosition, Window};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_MOVE_FOCUS_REASON, COREWEBVIEW2_MOVE_FOCUS_REASON_NEXT,
    COREWEBVIEW2_MOVE_FOCUS_REASON_PREVIOUS, ICoreWebView2Controller,
};
use webview2_com::MoveFocusRequestedEventHandler;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_BUTTON_BOUNDS, DwmDefWindowProc, DwmExtendFrameIntoClientArea,
    DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, BeginPaint, COLOR_BTNFACE, COLOR_BTNTEXT, ClientToScreen, DEFAULT_GUI_FONT,
    DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DrawTextW, EndPaint,
    FillRect, GetStockObject, GetSysColor, GetSysColorBrush, InvalidateRect, PAINTSTRUCT,
    ScreenToClient, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, w};

const SUBCLASS: usize = 0x54504342;

struct Caption {
    view: RefCell<CaptionView>,
    menu: HWND,
    help: HWND,
    pressed_system_button: Cell<Option<u32>>,
    open_menu: Box<dyn Fn(i32, i32)>,
    open_help: Box<dyn Fn()>,
}

struct CaptionView {
    controller: ICoreWebView2Controller,
    focus_event: Option<i64>,
}

impl CaptionView {
    fn new(controller: ICoreWebView2Controller) -> Self {
        Self {
            controller,
            focus_event: None,
        }
    }

    unsafe fn bind_focus(&mut self, menu: HWND, help: HWND) -> windows::core::Result<()> {
        let handler = MoveFocusRequestedEventHandler::create(Box::new(move |_, args| {
            if let Some(args) = args {
                unsafe {
                    let mut reason = COREWEBVIEW2_MOVE_FOCUS_REASON::default();
                    args.Reason(&mut reason)?;
                    let button = if reason == COREWEBVIEW2_MOVE_FOCUS_REASON_PREVIOUS {
                        help
                    } else {
                        menu
                    };
                    if IsWindowVisible(button).as_bool() {
                        let _ = SetFocus(Some(button));
                        args.SetHandled(GetFocus() == button)?;
                    }
                }
            }
            Ok(())
        }));
        let mut token = 0;
        unsafe {
            self.controller
                .add_MoveFocusRequested(&handler, &mut token)?
        };
        self.focus_event = Some(token);
        Ok(())
    }
}

impl Drop for CaptionView {
    fn drop(&mut self) {
        if let Some(token) = self.focus_event {
            // The previous controller may have already closed during WebView recovery.
            let _ = unsafe { self.controller.remove_MoveFocusRequested(token) };
        }
    }
}

#[derive(Debug)]
struct Layout {
    height: i32,
    system_buttons_left: i32,
    system_buttons: Option<RECT>,
    menu: RECT,
    help: RECT,
    title: RECT,
}

impl Layout {
    fn new(width: i32, available_height: i32, dpi: u32, caption_buttons: i32) -> Self {
        let scale = |value: i32| (value * dpi as i32 + 48) / 96;
        let height = scale(36).min(available_height);
        let right = (width - caption_buttons).max(0);
        let padding = scale(4);
        let mut left = padding.min(right);
        let mut button = |width| {
            let end = (left + scale(width)).min(right);
            let bounds = RECT {
                left,
                right: end,
                top: padding.min(height),
                bottom: (height - padding).max(padding.min(height)),
            };
            left = (end + padding).min(right);
            bounds
        };
        let menu = button(67);
        let help = button(83);
        let left = (left + padding).min(right);
        Self {
            height,
            system_buttons_left: right,
            system_buttons: None,
            menu,
            help,
            title: RECT {
                left,
                top: 0,
                right: (right - padding).max(left),
                bottom: height,
            },
        }
    }

    unsafe fn for_window(hwnd: HWND) -> windows::core::Result<Self> {
        unsafe {
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client)?;
            let dpi = match GetDpiForWindow(hwnd) {
                0 => 96,
                dpi => dpi,
            };
            if GetWindowLongW(hwnd, GWL_STYLE) & WS_CAPTION.0 as i32 != WS_CAPTION.0 as i32 {
                return Ok(Self::new(0, 0, dpi, 0));
            }

            let mut buttons = RECT::default();
            let has_bounds = DwmGetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_BUTTON_BOUNDS,
                (&raw mut buttons).cast(),
                size_of::<RECT>() as u32,
            )
            .is_ok()
                && buttons.right > buttons.left;
            let fallback = 3 * GetSystemMetricsForDpi(SM_CXSIZE, dpi);
            let mut inset = fallback;
            if has_bounds {
                let mut outer = RECT::default();
                GetWindowRect(hwnd, &mut outer)?;
                inset = (outer.right - outer.left - buttons.left).max(fallback);
                buttons.left += outer.left;
                buttons.right += outer.left;
                buttons.top += outer.top;
                buttons.bottom += outer.top;
            }
            let mut layout = Self::new(client.right, client.bottom, dpi, inset);
            layout.system_buttons = has_bounds.then_some(buttons);
            Ok(layout)
        }
    }

    fn system_button_hit(&self, point: POINT) -> Option<LRESULT> {
        let bounds = self.system_buttons?;
        if !(bounds.left..bounds.right).contains(&point.x)
            || !(bounds.top..bounds.bottom).contains(&point.y)
        {
            return None;
        }
        // DWM supplies the combined bounds of the three standard caption buttons.
        let index = 3 * (point.x - bounds.left) / (bounds.right - bounds.left);
        let hit = [HTMINBUTTON, HTMAXBUTTON, HTCLOSE][index as usize];
        Some(LRESULT(hit as isize))
    }
}

pub(crate) fn install(
    window: &Window,
    menu: &Menu<tauri::Wry>,
    controller: ICoreWebView2Controller,
) -> Result<()> {
    let hwnd = window.hwnd()?;
    let popup = menu
        .items()?
        .into_iter()
        .find_map(|item| item.as_submenu().cloned())
        .context("missing Windows connection menu")?;
    let owner = window.clone();
    let app = window.app_handle().clone();
    // The HWND, controller, and subclass belong to the window's UI thread.
    unsafe {
        let menu = button(hwnd, crate::remote::language("Menu", "Меню"))?;
        let help = match button(hwnd, crate::remote::language("Help", "Справка")) {
            Ok(help) => help,
            Err(error) => {
                let _ = DestroyWindow(menu);
                return Err(error.into());
            }
        };
        let mut view = CaptionView::new(controller);
        if let Err(error) = view.bind_focus(menu, help) {
            let _ = DestroyWindow(menu);
            let _ = DestroyWindow(help);
            return Err(error.into());
        }
        let caption = Rc::new(Caption {
            view: RefCell::new(view),
            menu,
            help,
            pressed_system_button: Cell::new(None),
            open_menu: Box::new(move |x, y| {
                if let Err(error) = popup.popup_at(owner.clone(), PhysicalPosition::new(x, y)) {
                    tracing::warn!(%error, "could not open the Windows caption menu");
                }
            }),
            open_help: Box::new(move || crate::help::open_help(&app)),
        });
        let data = Rc::into_raw(caption.clone());
        if !SetWindowSubclass(hwnd, Some(caption_proc), SUBCLASS, data as usize).as_bool() {
            drop(Rc::from_raw(data));
            let _ = DestroyWindow(menu);
            let _ = DestroyWindow(help);
            anyhow::bail!("could not attach the Windows title bar");
        }
        if let Err(error) = extend_frame(hwnd).and_then(|()| {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }) {
            if RemoveWindowSubclass(hwnd, Some(caption_proc), SUBCLASS).as_bool() {
                drop(Rc::from_raw(data));
            }
            caption.restore_frame(hwnd);
            return Err(error.into());
        }
        caption.layout(hwnd);
    }
    Ok(())
}

/// WebView2 recovery replaces the controller and installs its own resize subclass.
pub(crate) fn replace_controller(
    window: &Window,
    controller: ICoreWebView2Controller,
) -> Result<()> {
    let hwnd = window.hwnd()?;
    unsafe {
        let mut data = 0;
        if GetWindowSubclass(hwnd, Some(caption_proc), SUBCLASS, Some(&mut data)).as_bool() {
            let pointer = data as *const Caption;
            Rc::increment_strong_count(pointer);
            let caption = Rc::from_raw(pointer);
            // Run after Wry's resize work, which otherwise covers the caption.
            if RemoveWindowSubclass(hwnd, Some(caption_proc), SUBCLASS).as_bool()
                && !SetWindowSubclass(hwnd, Some(caption_proc), SUBCLASS, data).as_bool()
            {
                drop(Rc::from_raw(pointer));
                caption.restore_frame(hwnd);
                anyhow::bail!("could not restore the Windows title bar");
            }
            let mut view = CaptionView::new(controller);
            let focus = view.bind_focus(caption.menu, caption.help);
            drop(caption.view.replace(view));
            caption.layout(hwnd);
            focus?;
        }
    }
    Ok(())
}

unsafe fn button(hwnd: HWND, label: &str) -> windows::core::Result<HWND> {
    unsafe {
        let child = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            &HSTRING::from(label),
            WS_CHILD | WS_TABSTOP,
            0,
            0,
            0,
            0,
            Some(hwnd),
            None,
            None,
            None,
        )?;
        if !SetWindowSubclass(child, Some(button_proc), SUBCLASS, 0).as_bool() {
            let _ = DestroyWindow(child);
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ));
        }
        SendMessageW(
            child,
            WM_SETFONT,
            Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)),
            None,
        );
        Ok(child)
    }
}

unsafe fn extend_frame(hwnd: HWND) -> windows::core::Result<()> {
    unsafe {
        let layout = Layout::for_window(hwnd)?;
        DwmExtendFrameIntoClientArea(
            hwnd,
            &MARGINS {
                cyTopHeight: layout.height,
                ..MARGINS::default()
            },
        )
    }
}

impl Caption {
    unsafe fn restore_frame(&self, hwnd: HWND) {
        unsafe {
            let _ = DestroyWindow(self.menu);
            let _ = DestroyWindow(self.help);
            let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS::default());
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    unsafe fn layout(&self, hwnd: HWND) {
        unsafe {
            let Ok(layout) = Layout::for_window(hwnd) else {
                return;
            };
            let mut client = RECT::default();
            if IsIconic(hwnd).as_bool() || GetClientRect(hwnd, &mut client).is_err() {
                return;
            }
            let controller = self.view.borrow().controller.clone();
            let mut view = HWND::default();
            if controller.ParentWindow(&mut view).is_ok() {
                let height = (client.bottom - layout.height).max(0);
                let _ = controller.SetBounds(RECT {
                    bottom: height,
                    ..client
                });
                let _ = SetWindowPos(
                    view,
                    None,
                    0,
                    layout.height,
                    client.right,
                    height,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            for (button, bounds) in [(self.menu, layout.menu), (self.help, layout.help)] {
                let visible = bounds.right > bounds.left && bounds.bottom > bounds.top;
                let _ = SetWindowPos(
                    button,
                    Some(HWND_TOP),
                    bounds.left,
                    bounds.top,
                    bounds.right - bounds.left,
                    bounds.bottom - bounds.top,
                    SWP_NOACTIVATE
                        | if visible {
                            SWP_SHOWWINDOW
                        } else {
                            SWP_HIDEWINDOW
                        },
                );
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    unsafe fn paint(hwnd: HWND) -> windows::core::Result<()> {
        unsafe {
            let layout = Layout::for_window(hwnd)?;
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client)?;
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            if !dc.is_invalid() {
                FillRect(
                    dc,
                    &RECT {
                        right: layout.system_buttons_left,
                        bottom: layout.height,
                        ..client
                    },
                    GetSysColorBrush(COLOR_BTNFACE),
                );
                // Black leaves the extended DWM frame visible under the system buttons.
                FillRect(
                    dc,
                    &RECT {
                        left: layout.system_buttons_left,
                        bottom: layout.height,
                        ..client
                    },
                    windows::Win32::Graphics::Gdi::HBRUSH(GetStockObject(BLACK_BRUSH).0),
                );
                let font = SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(GetSysColor(COLOR_BTNTEXT)));
                let mut title = [0; 512];
                let length = GetWindowTextW(hwnd, &mut title) as usize;
                DrawTextW(
                    dc,
                    &mut title[..length],
                    &mut { layout.title },
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                SelectObject(dc, font);
            }
            let _ = EndPaint(hwnd, &paint);
            Ok(())
        }
    }
}

unsafe extern "system" fn button_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    unsafe {
        if message == WM_KEYDOWN && wparam.0 == VK_TAB.0 as usize {
            let mut data = 0;
            if let Ok(parent) = GetParent(hwnd)
                && GetWindowSubclass(parent, Some(caption_proc), SUBCLASS, Some(&mut data))
                    .as_bool()
            {
                let caption = &*(data as *const Caption);
                let backwards = GetKeyState(VK_SHIFT.0 as i32) < 0;
                let neighbor = if backwards && hwnd == caption.help {
                    Some(caption.menu)
                } else if !backwards && hwnd == caption.menu {
                    Some(caption.help)
                } else {
                    None
                };
                if let Some(button) = neighbor.filter(|button| IsWindowVisible(*button).as_bool()) {
                    let _ = SetFocus(Some(button));
                } else {
                    let controller = caption.view.borrow().controller.clone();
                    let reason = if backwards {
                        COREWEBVIEW2_MOVE_FOCUS_REASON_PREVIOUS
                    } else {
                        COREWEBVIEW2_MOVE_FOCUS_REASON_NEXT
                    };
                    let _ = controller.MoveFocus(reason);
                }
                return LRESULT(0);
            }
        }
        if message == WM_CHAR && wparam.0 == VK_TAB.0 as usize {
            return LRESULT(0);
        }
        if message == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(button_proc), SUBCLASS);
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

unsafe extern "system" fn caption_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    unsafe {
        let pointer = data as *const Caption;
        // Native dispatch can reenter and destroy the window, including during a popup.
        Rc::increment_strong_count(pointer);
        let caption = Rc::from_raw(pointer);
        match message {
            WM_NCCALCSIZE if lparam.0 != 0 => {
                // Both forms start with the proposed window rectangle.
                let rect = lparam.0 as *mut RECT;
                let top = (*rect).top;
                DefSubclassProc(hwnd, message, wparam, lparam);
                if GetWindowLongW(hwnd, GWL_STYLE) & WS_CAPTION.0 as i32 == WS_CAPTION.0 as i32 {
                    let caption = GetSystemMetricsForDpi(SM_CYCAPTION, GetDpiForWindow(hwnd));
                    (*rect).top = ((*rect).top - caption).max(top);
                }
                return LRESULT(0);
            }
            WM_NCLBUTTONDOWN if matches!(wparam.0 as u32, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) => {
                let mut native = LRESULT(0);
                let native_hit =
                    DwmDefWindowProc(hwnd, WM_NCHITTEST, WPARAM(0), lparam, &mut native);
                if (!native_hit.as_bool() || native.0 != wparam.0 as isize)
                    && let Ok(layout) = Layout::for_window(hwnd)
                    && layout.system_button_hit(screen_point(lparam))
                        == Some(LRESULT(wparam.0 as isize))
                {
                    // Windows cannot start its standard button tracking for an
                    // extended frame hit it still classifies as client or caption.
                    SetCapture(hwnd);
                    if GetCapture() == hwnd {
                        caption.pressed_system_button.set(Some(wparam.0 as u32));
                        return LRESULT(0);
                    }
                }
                let mut result = LRESULT(0);
                if DwmDefWindowProc(hwnd, message, wparam, lparam, &mut result).as_bool() {
                    return result;
                }
            }
            WM_LBUTTONUP | WM_NCLBUTTONUP if caption.pressed_system_button.get().is_some() => {
                let pressed = caption.pressed_system_button.take();
                let mut point = screen_point(lparam);
                let screen_position =
                    message == WM_NCLBUTTONUP || ClientToScreen(hwnd, &mut point).as_bool();
                let _ = ReleaseCapture();
                if screen_position
                    && let Ok(layout) = Layout::for_window(hwnd)
                    && let Some(pressed) = pressed
                    && layout.system_button_hit(point) == Some(LRESULT(pressed as isize))
                {
                    let command = match pressed {
                        HTMINBUTTON => SC_MINIMIZE,
                        HTMAXBUTTON if IsZoomed(hwnd).as_bool() => SC_RESTORE,
                        HTMAXBUTTON => SC_MAXIMIZE,
                        _ => SC_CLOSE,
                    };
                    let _ = PostMessageW(
                        Some(hwnd),
                        WM_SYSCOMMAND,
                        WPARAM(command as usize),
                        LPARAM(0),
                    );
                }
                return LRESULT(0);
            }
            WM_CAPTURECHANGED => caption.pressed_system_button.set(None),
            WM_CANCELMODE if caption.pressed_system_button.take().is_some() => {
                let _ = ReleaseCapture();
            }
            WM_NCHITTEST | WM_NCMOUSEMOVE | WM_NCMOUSELEAVE | WM_NCLBUTTONDOWN | WM_NCLBUTTONUP => {
                let mut result = LRESULT(0);
                if !DwmDefWindowProc(hwnd, message, wparam, lparam, &mut result).as_bool() {
                    result = DefSubclassProc(hwnd, message, wparam, lparam);
                }
                if message == WM_NCHITTEST
                    && (result.0 == HTCLIENT as isize || result.0 == HTCAPTION as isize)
                    && let Ok(layout) = Layout::for_window(hwnd)
                {
                    let mut point = screen_point(lparam);
                    // Keep standard Windows button handling when the extended frame
                    // is classified as ordinary caption or client area by DWM.
                    if let Some(hit) = layout.system_button_hit(point) {
                        return hit;
                    }
                    if result.0 == HTCLIENT as isize
                        && ScreenToClient(hwnd, &mut point).as_bool()
                        && (0..layout.height).contains(&point.y)
                        && (0..layout.system_buttons_left).contains(&point.x)
                        && ![layout.menu, layout.help].iter().any(|bounds| {
                            (bounds.left..bounds.right).contains(&point.x)
                                && (bounds.top..bounds.bottom).contains(&point.y)
                        })
                    {
                        return LRESULT(HTCAPTION as isize);
                    }
                }
                return result;
            }
            WM_COMMAND if ((wparam.0 >> 16) & 0xffff) == BN_CLICKED as usize => {
                if lparam.0 == caption.menu.0 as isize {
                    if let Ok(layout) = Layout::for_window(hwnd) {
                        (caption.open_menu)(layout.menu.left, layout.height);
                    }
                    return LRESULT(0);
                }
                if lparam.0 == caption.help.0 as isize {
                    (caption.open_help)();
                    return LRESULT(0);
                }
            }
            WM_PAINT if Caption::paint(hwnd).is_ok() => return LRESULT(0),
            WM_NCDESTROY if RemoveWindowSubclass(hwnd, Some(caption_proc), SUBCLASS).as_bool() => {
                drop(Rc::from_raw(pointer));
            }
            _ => {}
        }
        let result = DefSubclassProc(hwnd, message, wparam, lparam);
        match message {
            WM_SIZE => caption.layout(hwnd),
            WM_ACTIVATE | WM_DPICHANGED | WM_STYLECHANGED | WM_DWMCOMPOSITIONCHANGED => {
                let _ = extend_frame(hwnd);
                caption.layout(hwnd);
            }
            WM_SETTEXT | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
            _ => {}
        }
        result
    }
}

fn screen_point(lparam: LPARAM) -> POINT {
    POINT {
        x: lparam.0 as i16 as i32,
        y: (lparam.0 >> 16) as i16 as i32,
    }
}
