//! Floating variant-picker menu shown near the text caret / mouse cursor.
//!
//! A small Win32 popup window (its own GUI thread + message loop) lists the
//! AI variants. The user picks by clicking, pressing 1-5, or arrow keys +
//! Enter. Esc / clicking away cancels. The choice is reported back to the
//! daemon thread, which pastes it into the app the text came from.

use crate::ai::Variant;
use crate::AppEvent;
use std::sync::{mpsc, Mutex, OnceLock};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::core::PCWSTR;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, SetFocus, VK_CONTROL,
};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// Custom messages sent to the hidden message-only window.
const WM_APP_SHOW: u32 = 0x8001;
const WM_APP_CLOSE: u32 = 0x8002;
const WM_APP_TRAY_ADD: u32 = 0x8003;
// System-tray callback message (NOTIFYICON_VERSION_4: lParam = mouse msg).
const WM_TRAY_CALLBACK: u32 = 0x8000 + 100;
const TRAY_ID: u32 = 1;
const MENU_ID_FIX: i32 = 1001;
const MENU_ID_CONSOLE: i32 = 1002;
const MENU_ID_STOP: i32 = 1003;

const TIMER_CANCEL_ID: usize = 1;
const TIMER_CANCEL_MS: u32 = 30_000;
const HEADER_H: i32 = 28;
const LINE_H: i32 = 18;

struct Shared {
    result_tx: Option<mpsc::Sender<AppEvent>>,
    msg_hwnd: usize,
    popup_hwnd: usize,
    variants: Vec<Variant>,
    target: usize,
    wrapped: Vec<Vec<String>>,
    item_rects: Vec<RECT>,
    width: i32,
    selected: usize,
    hover: Option<usize>,
    open: bool,
    finished: bool, // a result (pick/cancel/dismiss) has already been decided
    font: usize,
    bold_font: usize,
    tray_added: bool,
    tray_hwnd: usize, // hidden top-level window receiving tray click callbacks
    tray_last_target: usize, // foreground window when the tray menu was opened
}

static SHARED: OnceLock<Mutex<Shared>> = OnceLock::new();

fn shared() -> &'static Mutex<Shared> {
    SHARED.get_or_init(|| {
        Mutex::new(Shared {
            result_tx: None,
            msg_hwnd: 0,
            popup_hwnd: 0,
            variants: Vec::new(),
            target: 0,
            wrapped: Vec::new(),
            item_rects: Vec::new(),
            width: 520,
            selected: 0,
            hover: None,
            open: false,
            finished: true,
            font: 0,
            bold_font: 0,
            tray_added: false,
            tray_hwnd: 0,
            tray_last_target: 0,
        })
    })
}

fn with_shared<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    let mut guard = shared().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_ptr(s: &str) -> PCWSTR {
    Box::leak(wide(s).into_boxed_slice()).as_ptr()
}

// ---------------------------------------------------------------------------
// Word wrapping (pure logic, unit-tested with a fake measure function)
// ---------------------------------------------------------------------------
pub fn wrap_with<F: Fn(&str) -> i32>(text: &str, max_width: i32, measure: F) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for para in text.split('\n') {
        let para = para.trim_end_matches('\r');
        let words: Vec<&str> = para.split_whitespace().collect();
        if words.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in words {
            let candidate = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{} {}", cur, word)
            };
            if measure(&candidate) <= max_width || cur.is_empty() {
                if cur.is_empty() && measure(word) > max_width {
                    // Single very long word: split by characters.
                    let mut chunk = String::new();
                    for ch in word.chars() {
                        let trial = format!("{}{}", chunk, ch);
                        if measure(&trial) > max_width && !chunk.is_empty() {
                            out.push(chunk);
                            chunk = String::new();
                        }
                        chunk.push(ch);
                    }
                    cur = chunk;
                } else {
                    cur = candidate;
                }
            } else {
                out.push(cur);
                if measure(word) > max_width {
                    let mut chunk = String::new();
                    for ch in word.chars() {
                        let trial = format!("{}{}", chunk, ch);
                        if measure(&trial) > max_width && !chunk.is_empty() {
                            out.push(chunk);
                            chunk = String::new();
                        }
                        chunk.push(ch);
                    }
                    cur = chunk;
                } else {
                    cur = word.to_string();
                }
            }
        }
        if !cur.is_empty() || out.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure(s: &str) -> i32 {
        s.chars().count() as i32 * 10
    }

    #[test]
    fn wraps_words() {
        let lines = wrap_with("hello world from rust", 110, measure);
        assert_eq!(lines, vec!["hello world", "from rust"]);
    }

    #[test]
    fn keeps_paragraphs() {
        let lines = wrap_with("one two\nthree", 1000, measure);
        assert_eq!(lines, vec!["one two", "three"]);
    }

    #[test]
    fn splits_long_word() {
        let lines = wrap_with("abcdefghij", 35, measure);
        assert!(lines.iter().all(|l| l.chars().count() <= 3));
        assert_eq!(lines.concat(), "abcdefghij");
    }
}

// ---------------------------------------------------------------------------
// Fonts / measuring (GUI thread)
// ---------------------------------------------------------------------------
unsafe fn create_font(height: i32, bold: bool) -> usize {
    let face = wide("Segoe UI");
    let font = CreateFontW(
        height,
        0,
        0,
        0,
        if bold { 700 } else { 400 },
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        face.as_ptr() as PCWSTR,
    );
    font as usize
}

unsafe fn text_width(hdc: HDC, s: &str) -> i32 {
    let w: Vec<u16> = s.encode_utf16().collect();
    let mut size = SIZE { cx: 0, cy: 0 };
    if GetTextExtentPoint32W(hdc, w.as_ptr(), w.len() as i32, &mut size) == 0 {
        return w.len() as i32 * 7;
    }
    size.cx
}

unsafe fn draw_text(hdc: HDC, x: i32, y: i32, s: &str) {
    let w: Vec<u16> = s.encode_utf16().collect();
    if !w.is_empty() {
        TextOutW(hdc, x, y, w.as_ptr(), w.len() as i32);
    }
}

// ---------------------------------------------------------------------------
// Layout / positioning
// ---------------------------------------------------------------------------
unsafe fn compute_layout(variants: &[Variant], font: usize) -> (i32, Vec<RECT>, Vec<Vec<String>>) {
    let hdc = GetDC(0 as HWND);
    let old = SelectObject(hdc, font as HFONT);
    let desired: i32 = if variants.iter().any(|v| v.text.chars().count() > 280) {
        660
    } else {
        520
    };
    let width = desired.clamp(300, 680);
    let text_w = width - 54;
    let mut wrapped: Vec<Vec<String>> = Vec::new();
    let mut rects: Vec<RECT> = Vec::new();
    let mut y = HEADER_H;
    for v in variants {
        let lines = wrap_with(&v.text, text_w, |s| text_width(hdc, s));
        let item_h = 28 + (lines.len() as i32) * LINE_H + 12;
        rects.push(RECT {
            left: 4,
            top: y,
            right: width - 4,
            bottom: y + item_h,
        });
        y += item_h;
        wrapped.push(lines);
    }
    SelectObject(hdc, old);
    ReleaseDC(0 as HWND, hdc);
    (width, rects, wrapped)
}

unsafe fn caret_point(target: usize) -> Option<(i32, i32)> {
    if target == 0 {
        return None;
    }
    let mut result: Option<(i32, i32)> = None;
    let fg_tid = GetWindowThreadProcessId(target as HWND, std::ptr::null_mut());
    let cur_tid = GetCurrentThreadId();
    let mut attached = false;
    if fg_tid != 0 && fg_tid != cur_tid {
        attached = AttachThreadInput(cur_tid, fg_tid, 1) != 0;
    }
    let focus = GetFocus();
    if !focus.is_null() {
        let mut pt = POINT { x: 0, y: 0 };
        if GetCaretPos(&mut pt) != 0 {
            result = Some((pt.x, pt.y));
        }
    }
    if attached {
        AttachThreadInput(cur_tid, fg_tid, 0);
    }
    result
}

unsafe fn choose_position(target: usize, w: i32, h: i32) -> (i32, i32) {
    let (mut x, mut y) = match caret_point(target) {
        Some((cx, cy)) => (cx, cy + 24),
        None => {
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            (pt.x + 14, pt.y + 18)
        }
    };
    // Clamp into the work area of the nearest monitor.
    let mon = MonitorFromPoint(POINT { x, y }, 2); // MONITOR_DEFAULTTONEAREST
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        rcMonitor: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        rcWork: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        dwFlags: 0,
    };
    if GetMonitorInfoW(mon, &mut info) != 0 {
        let work = info.rcWork;
        if x + w > work.right {
            x = work.right - w - 4;
        }
        if x < work.left {
            x = work.left + 4;
        }
        if y + h > work.bottom {
            y = y - h - 30;
            if y < work.top {
                y = work.bottom - h - 4;
            }
        }
        if y < work.top {
            y = work.top + 4;
        }
    }
    (x, y)
}

unsafe fn activate_window(hwnd: HWND) -> bool {
    let fg = GetForegroundWindow();
    let fg_tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
    let cur_tid = GetCurrentThreadId();
    let mut attached = false;
    if fg_tid != 0 && fg_tid != cur_tid {
        attached = AttachThreadInput(cur_tid, fg_tid, 1) != 0;
    }
    let ok = SetForegroundWindow(hwnd) != 0;
    SetFocus(hwnd);
    if attached {
        AttachThreadInput(cur_tid, fg_tid, 0);
    }
    ok
}

// ---------------------------------------------------------------------------
// Popup show / pick / cancel (GUI thread only)
// ---------------------------------------------------------------------------
unsafe fn show_popup() {
    let (variants, target, font) = with_shared(|s| {
        (s.variants.clone(), s.target, s.font)
    });
    if variants.is_empty() || font == 0 {
        return;
    }
    // Dismiss any previous popup without reporting a cancel for it.
    let old = with_shared(|s| s.popup_hwnd);
    if old != 0 {
        with_shared(|s| s.finished = true);
        DestroyWindow(old as HWND);
    }

    let (width, rects, wrapped) = compute_layout(&variants, font);
    let total_h = rects.last().map(|r| r.bottom).unwrap_or(HEADER_H) + 6;
    // Cap height to most of the screen; keyboard selection still reaches
    // every variant even if the bottom ones are clipped.
    let work_h = {
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, 2);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT { left: 0, top: 0, right: 0, bottom: 0 },
            rcWork: RECT { left: 0, top: 0, right: 0, bottom: 0 },
            dwFlags: 0,
        };
        if GetMonitorInfoW(mon, &mut info) != 0 {
            (info.rcWork.bottom - info.rcWork.top).max(200)
        } else {
            900
        }
    };
    let height = total_h.min((work_h as f32 * 0.92) as i32).max(80);
    let (x, y) = choose_position(target, width, height);

    with_shared(|s| {
        s.width = width;
        s.item_rects = rects;
        s.wrapped = wrapped;
        s.selected = 0;
        s.hover = None;
        s.open = true;
        s.finished = false;
    });

    let instance = GetModuleHandleW(std::ptr::null());
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        wide_ptr("GrammarAnywherePopup"),
        wide_ptr("Grammar Anywhere AI"),
        WS_POPUP | WS_VISIBLE,
        x,
        y,
        width,
        height,
        0 as HWND,
        0 as HMENU,
        instance,
        std::ptr::null(),
    );
    if hwnd.is_null() {
        with_shared(|s| {
            s.open = false;
            s.finished = true;
        });
        return;
    }
    with_shared(|s| s.popup_hwnd = hwnd as usize);
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
    );
    activate_window(hwnd);
    SetTimer(hwnd, TIMER_CANCEL_ID, TIMER_CANCEL_MS, None);
    InvalidateRect(hwnd, std::ptr::null(), 1);
}

unsafe fn pick(hwnd: HWND, idx: usize) {
    let tx = with_shared(|s| {
        s.finished = true;
        s.open = false;
        s.result_tx.clone()
    });
    KillTimer(hwnd, TIMER_CANCEL_ID);
    DestroyWindow(hwnd);
    if let Some(tx) = tx {
        let _ = tx.send(AppEvent::GuiPick(idx));
    }
}

unsafe fn cancel_popup(hwnd: HWND) {
    // WM_DESTROY decides to send GuiCancel (unless already finished).
    DestroyWindow(hwnd);
}

unsafe fn close_dismissed() {
    let hwnd = with_shared(|s| s.popup_hwnd);
    if hwnd != 0 {
        with_shared(|s| s.finished = true);
        KillTimer(hwnd as HWND, TIMER_CANCEL_ID);
        DestroyWindow(hwnd as HWND);
    }
}

fn hit_test(x: i32, y: i32) -> Option<usize> {
    with_shared(|s| {
        s.item_rects
            .iter()
            .position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
    })
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT {
        hdc: 0 as HDC,
        fErase: 0,
        rcPaint: RECT { left: 0, top: 0, right: 0, bottom: 0 },
        fRestore: 0,
        fIncUpdate: 0,
        rgbReserved: [0; 32],
    };
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.is_null() {
        return;
    }
    let (variants, rects, wrapped, selected, hover, font, bold) = with_shared(|s| {
        (
            s.variants.clone(),
            s.item_rects.clone(),
            s.wrapped.clone(),
            s.selected,
            s.hover,
            s.font,
            s.bold_font,
        )
    });

    let mut client = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    GetClientRect(hwnd, &mut client);

    // Background.
    let bg = CreateSolidBrush(rgb(255, 255, 255));
    FillRect(hdc, &client, bg);
    DeleteObject(bg as HGDIOBJ);

    SetBkMode(hdc, 1); // TRANSPARENT

    // Header.
    let old_bold = SelectObject(hdc, bold as HFONT);
    SetTextColor(hdc, rgb(95, 99, 104));
    draw_text(
        hdc,
        14,
        6,
        "AI suggestions - click, press 1-5, or arrows + Enter - Esc cancels",
    );
    SelectObject(hdc, old_bold);

    // Header separator.
    let sep_pen = CreatePen(0, 1, rgb(218, 220, 224));
    let old_pen = SelectObject(hdc, sep_pen as HGDIOBJ);
    let mut pt = POINT { x: 0, y: 0 };
    MoveToEx(hdc, 8, HEADER_H - 2, &mut pt);
    LineTo(hdc, client.right - 8, HEADER_H - 2);
    SelectObject(hdc, old_pen);
    DeleteObject(sep_pen as HGDIOBJ);

    let old_font = SelectObject(hdc, font as HFONT);
    for (i, variant) in variants.iter().enumerate() {
        let Some(rect) = rects.get(i) else { continue };
        let is_selected = i == selected;
        let is_hover = hover == Some(i);
        if is_selected || is_hover {
            let brush = CreateSolidBrush(if is_selected {
                rgb(232, 240, 253)
            } else {
                rgb(245, 248, 255)
            });
            FillRect(hdc, rect, brush);
            DeleteObject(brush as HGDIOBJ);
        }
        if is_selected {
            let brush = CreateSolidBrush(rgb(26, 86, 219));
            let accent = RECT {
                left: rect.left,
                top: rect.top,
                right: rect.left + 4,
                bottom: rect.bottom,
            };
            FillRect(hdc, &accent, brush);
            DeleteObject(brush as HGDIOBJ);
        }

        // Number badge.
        let badge_brush = CreateSolidBrush(if is_selected {
            rgb(26, 86, 219)
        } else {
            rgb(128, 140, 160)
        });
        let badge_pen = CreatePen(0, 1, if is_selected {
            rgb(26, 86, 219)
        } else {
            rgb(128, 140, 160)
        });
        let old_b = SelectObject(hdc, badge_brush as HGDIOBJ);
        let old_p = SelectObject(hdc, badge_pen as HGDIOBJ);
        RoundRect(hdc, 10, rect.top + 6, 30, rect.top + 26, 10, 10);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        DeleteObject(badge_brush as HGDIOBJ);
        DeleteObject(badge_pen as HGDIOBJ);

        let num = format!("{}", i + 1);
        let nw = text_width(hdc, &num);
        SetTextColor(hdc, rgb(255, 255, 255));
        draw_text(hdc, 20 - nw / 2, rect.top + 7, &num);

        // Label (bold, blue).
        SelectObject(hdc, bold as HFONT);
        SetTextColor(hdc, rgb(26, 86, 219));
        draw_text(hdc, 40, rect.top + 6, &variant.label);
        SelectObject(hdc, font as HFONT);

        // Wrapped text lines.
        SetTextColor(hdc, rgb(32, 33, 36));
        let mut ty = rect.top + 27;
        if let Some(lines) = wrapped.get(i) {
            for line in lines {
                draw_text(hdc, 40, ty, line);
                ty += LINE_H;
            }
        }
    }
    SelectObject(hdc, old_font);

    // Border.
    let pen = CreatePen(0, 1, rgb(190, 196, 205));
    let old_pen2 = SelectObject(hdc, pen as HGDIOBJ);
    let null_brush = GetStockObject(5); // NULL_BRUSH
    let old_brush = SelectObject(hdc, null_brush);
    Rectangle(hdc, 0, 0, client.right, client.bottom);
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen2);
    DeleteObject(pen as HGDIOBJ);

    EndPaint(hwnd, &ps);
}

// ---------------------------------------------------------------------------
// Window procedures
// ---------------------------------------------------------------------------
unsafe extern "system" fn popup_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_MOUSEACTIVATE => {
            SetFocus(hwnd);
            1 // MA_ACTIVATE
        }
        WM_MOUSEMOVE => {
            let x = (lparam as i32) as i16 as i32;
            let y = ((lparam >> 16) as i32) as i16 as i32;
            if let Some(idx) = hit_test(x, y) {
                let changed = with_shared(|s| {
                    if s.hover != Some(idx) || s.selected != idx {
                        s.hover = Some(idx);
                        s.selected = idx;
                        true
                    } else {
                        false
                    }
                });
                if changed {
                    InvalidateRect(hwnd, std::ptr::null(), 1);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            SetFocus(hwnd);
            let x = (lparam as i32) as i16 as i32;
            let y = ((lparam >> 16) as i32) as i16 as i32;
            if let Some(idx) = hit_test(x, y) {
                pick(hwnd, idx);
            }
            0
        }
        WM_KEYDOWN => {
            if GetKeyState(VK_CONTROL as i32) < 0 {
                return 0; // Ctrl+... belongs to the daemon's global hotkeys
            }
            match wparam as u32 {
                0x26 | 0x25 => {
                    // Up / Left
                    with_shared(|s| {
                        if !s.variants.is_empty() {
                            s.selected = (s.selected + s.variants.len() - 1) % s.variants.len();
                            s.hover = None;
                        }
                    });
                    InvalidateRect(hwnd, std::ptr::null(), 1);
                }
                0x28 | 0x27 | 0x09 => {
                    // Down / Right / Tab
                    with_shared(|s| {
                        if !s.variants.is_empty() {
                            s.selected = (s.selected + 1) % s.variants.len();
                            s.hover = None;
                        }
                    });
                    InvalidateRect(hwnd, std::ptr::null(), 1);
                }
                0x0D => {
                    let idx = with_shared(|s| s.selected);
                    pick(hwnd, idx);
                }
                0x1B => cancel_popup(hwnd),
                0x31..=0x35 => {
                    let idx = (wparam as u32 - 0x31) as usize;
                    let count = with_shared(|s| s.variants.len());
                    if idx < count {
                        pick(hwnd, idx);
                    }
                }
                _ => {}
            }
            0
        }
        WM_CHAR => {
            if GetKeyState(VK_CONTROL as i32) < 0 {
                return 0;
            }
            let ch = wparam as u32;
            if (b'1' as u32) <= ch && ch <= (b'5' as u32) {
                let idx = (ch - b'1' as u32) as usize;
                let count = with_shared(|s| s.variants.len());
                if idx < count {
                    pick(hwnd, idx);
                }
            }
            0
        }
        WM_ACTIVATE => {
            if (wparam & 0xFFFF) == 0 {
                // WA_INACTIVE: user clicked/tabbed away.
                cancel_popup(hwnd);
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_CANCEL_ID {
                cancel_popup(hwnd);
            }
            0
        }
        WM_CLOSE => {
            cancel_popup(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_CANCEL_ID);
            let (tx, should_send) = with_shared(|s| {
                s.popup_hwnd = 0;
                let send = s.open && !s.finished;
                s.open = false;
                s.finished = true;
                (s.result_tx.clone(), send)
            });
            if should_send {
                if let Some(tx) = tx {
                    let _ = tx.send(AppEvent::GuiCancel);
                }
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_CALLBACK => {
            tray_callback(hwnd, wparam, lparam);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn msg_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_SHOW => {
            show_popup();
            0
        }
        WM_APP_CLOSE => {
            close_dismissed();
            0
        }
        WM_APP_TRAY_ADD => {
            tray_add_inner();
            0
        }
        WM_TRAY_CALLBACK => {
            tray_callback(hwnd, wparam, lparam);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ---------------------------------------------------------------------------
// System tray icon + menu (runs on the GUI thread, like the popup window)
// ---------------------------------------------------------------------------
/// Append a line to tray-debug.log next to the exe (diagnostics for
/// tray icon registration / callback delivery / menu display).
fn tray_log(msg: &str) {
    use std::io::Write as _;
    let path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("tray-debug.log")))
        .unwrap_or_else(|| std::env::temp_dir().join("grammar-anywhere-tray.log"));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{}] {}", secs, msg);
    }
}

fn set_wchar_array(dst: &mut [u16], s: &str) {
    for (i, ch) in s.encode_utf16().take(dst.len().saturating_sub(1)).enumerate() {
        dst[i] = ch;
    }
}

unsafe fn tray_add_inner() {
    if with_shared(|s| s.tray_added) {
        return;
    }
    // The icon's callback window must be a normal (hidden) top-level
    // window: Explorer cannot deliver click messages to a message-only
    // window owned by another process, which made right-clicks vanish.
    let hwnd = with_shared(|s| s.tray_hwnd) as HWND;
    if hwnd.is_null() {
        return;
    }
    let mut data: NOTIFYICONDATAW = std::mem::zeroed();
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = TRAY_ID;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_INFO;
    data.uCallbackMessage = WM_TRAY_CALLBACK;
    data.hIcon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
    set_wchar_array(&mut data.szTip, "Grammar Anywhere - AI Grammar Correction (running)");
    set_wchar_array(
        &mut data.szInfo,
        "Grammar Anywhere is running in the system tray.\nSelect text anywhere and press Ctrl+Shift+F.\nRight-click this icon for options.",
    );
    set_wchar_array(&mut data.szInfoTitle, "Grammar Anywhere");
    data.dwInfoFlags = NIIF_INFO;
    let add_ok = Shell_NotifyIconW(NIM_ADD, &data);
    let add_err = GetLastError();
    tray_log(&format!(
        "tray_add_inner: NIM_ADD={} err={} hwnd={:p} icon={:p}",
        add_ok, add_err, hwnd, data.hIcon
    ));
    if add_ok != 0 {
        data.Anonymous.uVersion = 4; // NOTIFYICON_VERSION_4: callback lParam = mouse msg
        let ver_ok = Shell_NotifyIconW(NIM_SETVERSION, &data);
        tray_log(&format!("tray_add_inner: NIM_SETVERSION={} err={}", ver_ok, GetLastError()));
        with_shared(|s| s.tray_added = true);
    }
}

unsafe fn show_tray_menu(owner_hwnd: HWND) {
    // Remember the app the user was in, so "Fix Selected Text" can refocus it.
    with_shared(|s| s.tray_last_target = GetForegroundWindow() as usize);
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    AppendMenuW(menu, MF_GRAYED, 1000, wide_ptr("Running - AI grammar correction"));
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, MENU_ID_FIX as usize, wide_ptr("Fix Selected Text (AI)  [Ctrl+Shift+F]"));
    AppendMenuW(menu, MF_STRING, MENU_ID_CONSOLE as usize, wide_ptr("Show Console"));
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, MENU_ID_STOP as usize, wide_ptr("Stop"));
    // The menu owner must be the foreground window or the menu dismisses
    // instantly on a real right-click. Plain SetForegroundWindow is often
    // denied here (we only received a posted callback, not an input
    // event), so use the AttachThreadInput trick via activate_window().
    let activated = activate_window(owner_hwnd);
    tray_log(&format!("show_tray_menu: activate_fg={}", activated));
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    let cmd = TrackPopupMenu(
        menu,
        TPM_LEFTBUTTON | TPM_RETURNCMD,
        pt.x,
        pt.y,
        0,
        owner_hwnd,
        std::ptr::null(),
    );
    let menu_err = GetLastError();
    tray_log(&format!("show_tray_menu: TrackPopupMenu cmd={} err={}", cmd, menu_err));
    DestroyMenu(menu);
    // Standard trick: posting WM_NULL lets the system restore the
    // previously-foreground window after our hidden owner was activated.
    let _ = PostMessageW(owner_hwnd, WM_NULL, 0, 0);
    let event = match cmd {
        x if x == MENU_ID_FIX => Some(AppEvent::TrayFix),
        x if x == MENU_ID_CONSOLE => Some(AppEvent::TrayShowConsole),
        x if x == MENU_ID_STOP => Some(AppEvent::TrayStop),
        _ => None,
    };
    if let Some(event) = event {
        if let Some(tx) = with_shared(|s| s.result_tx.clone()) {
            let _ = tx.send(event);
        }
    }
}

unsafe fn tray_callback(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
    tray_log(&format!(
        "tray_callback: wparam={} lparam=0x{:04X} (RBUTTONUP=0x0205 CONTEXTMENU=0x007B LBUTTONUP=0x0202)",
        wparam, lparam as u32
    ));
    // NOTIFYICON_VERSION_4 packs the icon id into lParam's high word
    // (wParam carries the cursor coordinates), so compare only the low
    // word: a real right-click arrives as 0x00010205, WM_CONTEXTMENU
    // as 0x0001007B, left-click up as 0x00010202.
    match (lparam as u32) & 0xFFFF {
        WM_LBUTTONUP => {
            if let Some(tx) = with_shared(|s| s.result_tx.clone()) {
                let _ = tx.send(AppEvent::TrayShowConsole);
            }
        }
        // Explorer sends WM_RBUTTONDOWN, WM_RBUTTONUP and finally
        // WM_CONTEXTMENU for one right-click. Opening the menu on
        // WM_CONTEXTMENU only avoids showing it twice.
        WM_CONTEXTMENU => show_tray_menu(hwnd),
        _ => {}
    }
}

fn register_class(name: &str, proc: WNDPROC) -> bool {
    let class_name = wide_ptr(name);
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: proc,
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: unsafe { GetModuleHandleW(std::ptr::null()) },
        hIcon: 0 as HICON,
        hCursor: 0 as HCURSOR,
        hbrBackground: 0 as HBRUSH,
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name,
    };
    unsafe { RegisterClassW(&wc) != 0 }
}

/// Start the GUI thread. Returns false if the window could not be created
/// (the caller then falls back to the console picker).
pub fn spawn(result_tx: mpsc::Sender<AppEvent>) -> bool {
    with_shared(|s| s.result_tx = Some(result_tx));
    let (ready_tx, ready_rx) = mpsc::channel::<bool>();
    std::thread::spawn(move || unsafe {
        if !register_class("GrammarAnywherePopup", Some(popup_wndproc))
            || !register_class("GrammarAnywhereMsg", Some(msg_wndproc))
        {
            let _ = ready_tx.send(false);
            return;
        }
        let instance = GetModuleHandleW(std::ptr::null());
        // Tray callback window: hidden top-level window (not message-only,
        // so Explorer can deliver tray click messages to it).
        let tray_class_ok = register_class("GrammarAnywhereTray", Some(tray_wndproc));
        let msg_hwnd = CreateWindowExW(
            0,
            wide_ptr("GrammarAnywhereMsg"),
            wide_ptr("GrammarAnywhereMsgWindow"),
            0,
            0,
            0,
            0,
            0,
            (-3isize) as HWND, // HWND_MESSAGE
            0 as HMENU,
            instance,
            std::ptr::null(),
        );
        if msg_hwnd.is_null() {
            let _ = ready_tx.send(false);
            return;
        }
        with_shared(|s| {
            s.msg_hwnd = msg_hwnd as usize;
            s.font = create_font(-15, false);
            s.bold_font = create_font(-15, true);
        });
        if tray_class_ok {
            let tray_hwnd = CreateWindowExW(
                0,
                wide_ptr("GrammarAnywhereTray"),
                wide_ptr("GrammarAnywhereTray"),
                WS_POPUP, // hidden: no WS_VISIBLE
                0,
                0,
                0,
                0,
                0 as HWND,
                0 as HMENU,
                instance,
                std::ptr::null(),
            );
            with_shared(|s| s.tray_hwnd = tray_hwnd as usize);
        }
        let _ = ready_tx.send(true);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, 0 as HWND, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    matches!(ready_rx.recv_timeout(Duration::from_secs(3)), Ok(true))
}

fn post_to_gui(message: u32) -> bool {
    let hwnd = with_shared(|s| s.msg_hwnd);
    if hwnd == 0 {
        return false;
    }
    unsafe { PostMessageW(hwnd as HWND, message, 0, 0) != 0 }
}

/// Show the variant menu near the caret/cursor. `target_hwnd` is the window
/// the text was selected in (kept for caret lookup; the daemon refocuses it
/// and pastes when a variant is picked).
pub fn show(variants: Vec<Variant>, target_hwnd: usize) -> bool {
    with_shared(|s| {
        s.variants = variants;
        s.target = target_hwnd;
    });
    post_to_gui(WM_APP_SHOW)
}

/// Dismiss the menu without reporting pick/cancel (used when the daemon
/// itself applies a pick, e.g. via Ctrl+Alt+1-5).
pub fn close() {
    let _ = post_to_gui(WM_APP_CLOSE);
}

/// Add the system-tray icon (created on the GUI thread). Also shows a
/// one-time balloon: "Grammar Anywhere is running...".
pub fn tray_add() -> bool {
    post_to_gui(WM_APP_TRAY_ADD)
}

/// Remove the system-tray icon. Safe to call from any thread (quit path).
pub fn tray_remove() {
    let hwnd = with_shared(|s| {
        if s.tray_added {
            s.tray_hwnd
        } else {
            0
        }
    });
    if hwnd != 0 {
        unsafe {
            let mut data: NOTIFYICONDATAW = std::mem::zeroed();
            data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd as HWND;
            data.uID = TRAY_ID;
            Shell_NotifyIconW(NIM_DELETE, &data);
        }
        with_shared(|s| s.tray_added = false);
    }
}

/// Foreground window captured when the tray menu was last opened.
pub fn last_target() -> usize {
    with_shared(|s| s.tray_last_target)
}

use std::time::Duration;
