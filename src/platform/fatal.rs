//! Themed fatal-error window drawn with GDI.
//! The window depends on neither the renderer nor the font system nor the language catalogues, because any of them may be the component that failed. Captions are fixed English text for the same reason. Colours repeat the dark theme; the accent comes from set_accent and defaults to the stock accent when the configuration was never read.
//! show runs its own message loop on the calling thread and returns after the window is destroyed. Enter and Escape close it, Ctrl+C and the Copy button place the complete message on the clipboard. Text taller than the panel is clipped; the clipboard copy is never shortened.
//! Layout is computed once, in pixels of the monitor the window opens on. When the class or the window cannot be created, a system message box carries the text instead.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::platform::desktop;
use crate::platform::win32::ffi::*;
use crate::platform::win32::wide;

const WM_PAINT: UINT = 0x000F;
const WS_CAPTION: DWORD = 0x00C0_0000;
const KEY_C: usize = 0x43;

const DT_CENTER: UINT = 0x0001;
const DT_VCENTER: UINT = 0x0004;
const DT_WORDBREAK: UINT = 0x0010;
const DT_SINGLELINE: UINT = 0x0020;
const DT_EXPANDTABS: UINT = 0x0040;
const DT_CALCRECT: UINT = 0x0400;
const DT_NOPREFIX: UINT = 0x0800;
const DT_EDITCONTROL: UINT = 0x2000;
/// Message text: wrapped at words, long unbroken runs such as paths wrapped at characters, ampersands shown literally.
const TEXT_FORMAT: UINT = DT_WORDBREAK | DT_EDITCONTROL | DT_EXPANDTABS | DT_NOPREFIX;
const CAPTION_FORMAT: UINT = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;

/// Converts 0xRRGGBB to the 0x00BBGGRR order GDI expects.
const fn colour(rgb: u32) -> u32 {
    ((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF)
}

const BACKGROUND: u32 = colour(0x1E1E1E);
const SURFACE: u32 = colour(0x141414);
const CONTROL: u32 = colour(0x2D2D30);
const CONTROL_HOVER: u32 = colour(0x3E3E42);
const CONTROL_ACTIVE: u32 = colour(0x094771);
const BORDER: u32 = colour(0x3F3F46);
const BORDER_STRONG: u32 = colour(0x555559);
const TEXT: u32 = colour(0xE6E6E6);

const COPY: usize = 1;
const CLOSE: usize = 2;

static ACCENT: AtomicU32 = AtomicU32::new(0x4A9EFF);

/// Stores the accent as 0xRRGGBB for a later show call. Safe from any thread.
pub fn set_accent(rgb: u32) {
    ACCENT.store(rgb & 0xFF_FFFF, Ordering::Relaxed);
}

/// PAINTSTRUCT, seventy-two bytes on 64-bit Windows. Only the size matters here; BeginPaint fills it and EndPaint reads it back.
#[repr(C)]
#[allow(dead_code)]
struct PaintStruct {
    dc: *mut c_void,
    erase: BOOL,
    paint: RECT,
    restore: BOOL,
    update: BOOL,
    reserved: [u8; 32],
}

#[link(name = "user32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    fn GetMessageW(message: *mut MSG, hwnd: HWND, min_filter: UINT, max_filter: UINT) -> BOOL;
    fn BeginPaint(hwnd: HWND, paint: *mut PaintStruct) -> *mut c_void;
    fn EndPaint(hwnd: HWND, paint: *const PaintStruct) -> BOOL;
    fn InvalidateRect(hwnd: HWND, rect: *const RECT, erase: BOOL) -> BOOL;
    fn FillRect(dc: *mut c_void, rect: *const RECT, brush: HBRUSH) -> i32;
    fn DrawTextW(dc: *mut c_void, text: *const u16, count: i32, rect: *mut RECT, format: UINT) -> i32;
    fn SetForegroundWindow(hwnd: HWND) -> BOOL;
    fn MessageBeep(kind: UINT) -> BOOL;
    fn GetDC(hwnd: *mut c_void) -> *mut c_void;
    fn ReleaseDC(hwnd: *mut c_void, dc: *mut c_void) -> i32;
}

#[link(name = "gdi32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    fn CreateSolidBrush(colour: u32) -> HBRUSH;
    fn CreateFontW(
        height: i32, width: i32, escapement: i32, orientation: i32, weight: i32,
        italic: u32, underline: u32, strikeout: u32, charset: u32, out_precision: u32,
        clip_precision: u32, quality: u32, pitch_and_family: u32, face: *const u16,
    ) -> HANDLE;
    fn SelectObject(dc: *mut c_void, object: HANDLE) -> HANDLE;
    fn DeleteObject(object: HANDLE) -> BOOL;
    fn SetTextColor(dc: *mut c_void, colour: u32) -> u32;
    fn SetBkMode(dc: *mut c_void, mode: i32) -> i32;
}

/// Window state, owned by run and reached from the window procedure through GWLP_USERDATA. Rectangles are client pixels.
struct State {
    /// Message as UTF-16 without a terminator, for DrawTextW.
    wide: Vec<u16>,
    /// Message as given, for the clipboard.
    text: String,
    accent: u32,
    title_font: HANDLE,
    ui_font: HANDLE,
    text_font: HANDLE,
    strip: i32,
    line: i32,
    inset: i32,
    title: RECT,
    panel: RECT,
    copy: RECT,
    close: RECT,
    /// Button under the pointer and button that received the press: nought, COPY or CLOSE.
    hover: usize,
    pressed: usize,
    copied: bool,
    tracking: bool,
    done: bool,
}

/// Shows the message and returns after the operator closes the window.
pub fn show(message: &str) {
    if unsafe { run(message) }.is_none() {
        let (text, caption) = (wide(message), wide("Bitwhistle"));
        // Error icon, foreground, topmost.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), 0x10 | 0x0001_0000 | 0x0004_0000); }
    }
}

/// Creates a font of the given pixel height. A null result is tolerated: selection then fails and GDI keeps its stock font.
unsafe fn font(face: &str, height: i32, weight: i32) -> HANDLE {
    let face = wide(face);
    // Negative height selects character height; charset 1 is the default set, quality 5 is ClearType.
    CreateFontW(-height, 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr())
}

unsafe fn fill(dc: *mut c_void, rect: RECT, colour: u32) {
    let brush = CreateSolidBrush(colour);
    FillRect(dc, &rect, brush);
    DeleteObject(brush);
}

/// Draws a border of the given thickness inside the rectangle.
unsafe fn outline(dc: *mut c_void, r: RECT, colour: u32, t: i32) {
    fill(dc, RECT { bottom: r.top + t, ..r }, colour);
    fill(dc, RECT { top: r.bottom - t, ..r }, colour);
    fill(dc, RECT { right: r.left + t, ..r }, colour);
    fill(dc, RECT { left: r.right - t, ..r }, colour);
}

fn contains(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn hit(state: &State, x: i32, y: i32) -> usize {
    if contains(&state.copy, x, y) { COPY } else if contains(&state.close, x, y) { CLOSE } else { 0 }
}

/// Creates fonts, measures the message and places every rectangle. Returns the client size in pixels.
/// No call here dispatches a message to the window procedure, so the exclusive borrow of the state is not aliased.
unsafe fn layout(state: &mut State, hwnd: HWND) -> (i32, i32) {
    let dpi = GetDpiForWindow(hwnd).max(USER_DEFAULT_SCREEN_DPI) as i32;
    let m = |logical: i32| (logical * dpi + 48) / 96;

    state.title_font = font("Segoe UI", m(16), 600);
    state.ui_font = font("Segoe UI", m(13), 400);
    state.text_font = font("Consolas", m(13), 400);
    (state.strip, state.line, state.inset) = (m(3), m(1).max(1), m(12));

    let (pad, width) = (m(16), m(580));
    let dc = GetDC(hwnd);
    let previous = SelectObject(dc, state.text_font);
    let mut measured = RECT { left: 0, top: 0, right: width - pad * 2 - state.inset * 2, bottom: 0 };
    DrawTextW(dc, state.wide.as_ptr(), state.wide.len() as i32, &mut measured, TEXT_FORMAT | DT_CALCRECT);
    SelectObject(dc, previous);
    ReleaseDC(hwnd, dc);
    // Taller text is clipped by the panel; the clipboard copy stays complete.
    let text_height = (measured.bottom - measured.top).clamp(m(20), m(300));

    let top = state.strip + pad;
    state.title = RECT { left: pad, top, right: width - pad, bottom: top + m(24) };
    let panel_top = state.title.bottom + m(10);
    state.panel = RECT { left: pad, top: panel_top, right: width - pad, bottom: panel_top + text_height + state.inset * 2 };

    let (button_width, button_top) = (m(96), state.panel.bottom + pad);
    let button_bottom = button_top + m(28);
    state.close = RECT { left: width - pad - button_width, top: button_top, right: width - pad, bottom: button_bottom };
    let copy_right = state.close.left - m(8);
    state.copy = RECT { left: copy_right - button_width, top: button_top, right: copy_right, bottom: button_bottom };
    (width, button_bottom + pad)
}

unsafe fn paint(state: &State, hwnd: HWND) {
    let mut paint: PaintStruct = std::mem::zeroed();
    let dc = BeginPaint(hwnd, &mut paint);
    if dc.is_null() {
        return;
    }
    let mut client = RECT::default();
    GetClientRect(hwnd, &mut client);
    fill(dc, client, BACKGROUND);
    fill(dc, RECT { bottom: state.strip, ..client }, state.accent);

    SetBkMode(dc, 1);
    SetTextColor(dc, TEXT);
    let previous = SelectObject(dc, state.title_font);
    let heading: Vec<u16> = "Bitwhistle could not start".encode_utf16().collect();
    let mut rect = state.title;
    DrawTextW(dc, heading.as_ptr(), heading.len() as i32, &mut rect, CAPTION_FORMAT);

    fill(dc, state.panel, SURFACE);
    outline(dc, state.panel, BORDER, state.line);
    SelectObject(dc, state.text_font);
    let p = state.panel;
    let mut rect = RECT { left: p.left + state.inset, top: p.top + state.inset, right: p.right - state.inset, bottom: p.bottom - state.inset };
    DrawTextW(dc, state.wide.as_ptr(), state.wide.len() as i32, &mut rect, TEXT_FORMAT);

    SelectObject(dc, state.ui_font);
    let copy_caption = if state.copied { "Copied" } else { "Copy" };
    for (index, rect, caption) in [(COPY, state.copy, copy_caption), (CLOSE, state.close, "Close")] {
        let hovered = state.hover == index;
        let surface = if hovered && state.pressed == index { CONTROL_ACTIVE } else if hovered { CONTROL_HOVER } else { CONTROL };
        fill(dc, rect, surface);
        // Close is the default action and always carries the accent.
        outline(dc, rect, if hovered || index == CLOSE { state.accent } else { BORDER_STRONG }, state.line);
        let caption: Vec<u16> = caption.encode_utf16().collect();
        let mut rect = rect;
        DrawTextW(dc, caption.as_ptr(), caption.len() as i32, &mut rect, CAPTION_FORMAT | DT_CENTER);
    }

    SelectObject(dc, previous);
    EndPaint(hwnd, &paint);
}

/// Performs a button action. The state is reached through the raw pointer only, because DestroyWindow and the clipboard calls re-enter the window procedure.
unsafe fn act(state: *mut State, hwnd: HWND, index: usize) {
    if index == COPY {
        let text = (*state).text.clone();
        (*state).copied = desktop::copy_text(hwnd, &text).is_ok();
        InvalidateRect(hwnd, std::ptr::null(), 0);
    } else if index == CLOSE {
        DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: UINT, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = lparam as *const CREATESTRUCTW;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*create).lpCreateParams as LONG_PTR);
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }
    let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
    if state.is_null() {
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }
    // Client coordinates are signed sixteen-bit halves of lparam.
    let (x, y) = ((lparam & 0xFFFF) as i16 as i32, ((lparam >> 16) & 0xFFFF) as i16 as i32);

    match message {
        WM_PAINT => paint(&*state, hwnd),
        WM_ERASEBKGND => return 1,
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            let hover = if message == WM_MOUSELEAVE {
                (*state).tracking = false;
                0
            } else {
                if !(*state).tracking {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: HOVER_DEFAULT,
                    };
                    (*state).tracking = TrackMouseEvent(&mut track) != 0;
                }
                hit(&*state, x, y)
            };
            if (*state).hover != hover {
                (*state).hover = hover;
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
        }
        WM_LBUTTONDOWN => {
            (*state).pressed = hit(&*state, x, y);
            SetCapture(hwnd);
            InvalidateRect(hwnd, std::ptr::null(), 0);
        }
        WM_LBUTTONUP => {
            let pressed = (*state).pressed;
            (*state).pressed = 0;
            ReleaseCapture();
            InvalidateRect(hwnd, std::ptr::null(), 0);
            // The release must land on the button that took the press.
            if pressed != 0 && pressed == hit(&*state, x, y) {
                act(state, hwnd, pressed);
            }
        }
        WM_KEYDOWN => {
            if wparam == VK_RETURN as usize || wparam == VK_ESCAPE as usize {
                DestroyWindow(hwnd);
            } else if wparam == KEY_C && GetKeyState(VK_CONTROL) < 0 {
                act(state, hwnd, COPY);
            }
        }
        WM_DESTROY => (*state).done = true,
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        _ => return DefWindowProcW(hwnd, message, wparam, lparam),
    }
    0
}

/// Runs the window to completion. None means the class or the window could not be created and nothing was shown.
unsafe fn run(message: &str) -> Option<()> {
    // Fails harmlessly when the main window already established the awareness.
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    // A quit request left by an earlier loop would end GetMessageW at once.
    let mut queued: MSG = std::mem::zeroed();
    PeekMessageW(&mut queued, std::ptr::null_mut(), WM_QUIT, WM_QUIT, PM_REMOVE);

    let instance = GetModuleHandleW(std::ptr::null());
    let class_name = wide("bitwhistle.fatal");
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(window_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        // Icon group one is the one build.rs embeds; null leaves the system default.
        hIcon: LoadIconW(instance, 1 as *const u16),
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW as *const u16),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: std::ptr::null_mut(),
    };
    if RegisterClassExW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return None;
    }

    let empty = RECT::default();
    let state = Box::into_raw(Box::new(State {
        wide: message.encode_utf16().collect(),
        text: message.to_string(),
        accent: colour(ACCENT.load(Ordering::Relaxed)),
        title_font: std::ptr::null_mut(),
        ui_font: std::ptr::null_mut(),
        text_font: std::ptr::null_mut(),
        strip: 0, line: 1, inset: 0,
        title: empty, panel: empty, copy: empty, close: empty,
        hover: 0, pressed: 0, copied: false, tracking: false, done: false,
    }));

    let title = wide("Bitwhistle");
    let hwnd = CreateWindowExW(
        0, class_name.as_ptr(), title.as_ptr(), WS_CAPTION | WS_SYSMENU,
        CW_USEDEFAULT, CW_USEDEFAULT, 640, 360,
        std::ptr::null_mut(), std::ptr::null_mut(), instance, state as *mut c_void,
    );
    if hwnd.is_null() {
        drop(Box::from_raw(state));
        return None;
    }
    // Dark system caption; ignored where the attribute is unknown.
    let dark = TRUE;
    DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);

    let (width, height) = layout(&mut *state, hwnd);
    // The frame extents of the created window turn the wanted client size into an outer size at its own DPI.
    let (mut outer, mut client) = (RECT::default(), RECT::default());
    GetWindowRect(hwnd, &mut outer);
    GetClientRect(hwnd, &mut client);
    let w = width + (outer.right - outer.left) - client.right;
    let h = height + (outer.bottom - outer.top) - client.bottom;
    let (mut x, mut y) = (outer.left, outer.top);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        rcMonitor: empty, rcWork: empty, dwFlags: 0,
    };
    if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) != 0 {
        x = info.rcWork.left + (info.rcWork.right - info.rcWork.left - w) / 2;
        y = info.rcWork.top + (info.rcWork.bottom - info.rcWork.top - h) / 2;
    }
    SetWindowPos(hwnd, std::ptr::null_mut(), x, y, w, h, SWP_NOZORDER);
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    // 0x10 selects the sound the system message box plays for its error icon. Playback is asynchronous and follows the user's sound scheme.
    MessageBeep(0x10);

    let mut message: MSG = std::mem::zeroed();
    while !(*state).done && GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
        TranslateMessage(&message);
        DispatchMessageW(&message);
    }
    // A quit message can end the loop while the window still exists.
    if !(*state).done {
        DestroyWindow(hwnd);
    }

    let state = Box::from_raw(state);
    for object in [state.title_font, state.ui_font, state.text_font] {
        DeleteObject(object);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_record_matches_64_bit_windows() {
        assert_eq!(std::mem::size_of::<PaintStruct>(), 72);
    }

    #[test]
    fn colours_are_reordered_for_gdi() {
        assert_eq!(colour(0x4A9EFF), 0x00FF9E4A);
        assert_eq!(colour(0xFF0000), 0x000000FF);
        assert_eq!(colour(0x141414), 0x00141414);
    }
}