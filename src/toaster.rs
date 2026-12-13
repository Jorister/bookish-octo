//! A compact, Steam-style overlay notification: a dark, rounded, click-through
//! window near the top-right corner of the screen, with a muted category line
//! and a bright detail line. Shown for a few seconds after a clip is saved,
//! with a quiet click sound.
//!
//! Plain Win32 with GDI painting, in the same spirit as `settings_ui.rs`:
//! no toolkit, no webview, opens instantly.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use anyhow::Result;
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BeginPath, CLEARTYPE_QUALITY, CREATE_POLYGON_RGN_MODE, CreateFontW,
    CreateSolidBrush, DeleteObject, DEFAULT_CHARSET, DEFAULT_PITCH, EndPaint, EndPath, FillPath,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_NORMAL, GetDC, GetTextExtentPoint32W, HDC,
    HFONT, HGDIOBJ, InvalidateRect, PAINTSTRUCT, PathToRegion, ReleaseDC, RoundRect, SelectObject,
    SetBkMode, SetPolyFillMode, SetTextColor, TextOutW, TRANSPARENT,
};
use windows::Win32::System::Diagnostics::Debug::Beep;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

/// Posted to the tray window when the toast should close (fade) or is gone
/// (destroy). `wParam` 0 = start fading, 1 = fade finished.
pub const WM_APP_TOAST_CLOSED: u32 = WM_APP + 5;
/// Posted to the tray window when a new toast replaces the old one.
pub const WM_APP_TOAST_FADE: u32 = WM_APP + 6;

const W: i32 = 283;
/// One-line toast (title + detail) and the taller variant used when the
/// filename needs a second line.
const H_ONE_LINE: i32 = 70;
const H_TWO_LINES: i32 = 92;
const MARGIN: i32 = 16;
/// Text starts 16 px from the left and stops the same distance from the right.
const TEXT_LEFT: i32 = 16;
const TEXT_WIDTH: i32 = W - TEXT_LEFT * 2;
/// Baseline distance between the two detail lines.
const LINE_HEIGHT: i32 = 21;
/// The detail never grows past two lines; older filenames stay readable and the
/// toast never covers the screen.
const MAX_DETAIL_LINES: usize = 2;
/// `WDA_EXCLUDEFROMCAPTURE` from winuser.h (Windows 10 2004 and later): the
/// window is left out of screen captures instead of being drawn into them.
const WDA_EXCLUDEFROMCAPTURE: WINDOW_DISPLAY_AFFINITY = WINDOW_DISPLAY_AFFINITY(0x0000_0011);
/// The pre-2004 value: supported everywhere, but it paints a black rectangle
/// into the capture instead of leaving nothing behind.
const WDA_MONITOR: WINDOW_DISPLAY_AFFINITY = WINDOW_DISPLAY_AFFINITY(0x0000_0001);
/// What Windows ended up doing is reported once per run: the answer cannot
/// change while the process lives, and this is the line a bug report needs.
static AFFINITY_REPORTED: AtomicBool = AtomicBool::new(false);
const LIFETIME_MS: u64 = 4000;
/// Fade-out duration before the window is destroyed.
const FADE_MS: u64 = 350;
const FADE_STEPS: u32 = 8;
const FULL_ALPHA: u8 = 235;

/// A quiet click: two short beeps, on a worker thread so the UI thread never
/// waits for the sound.
pub fn play_click() {
    std::thread::spawn(|| unsafe {
        let _ = Beep(1200, 25);
        std::thread::sleep(std::time::Duration::from_millis(35));
        let _ = Beep(900, 15);
    });
}

struct Toast {
    title: String,
    /// Pre-wrapped detail text: one entry per visible line.
    lines: Vec<String>,
    height: i32,
    font_title: HFONT,
    font_detail: HFONT,
    closing: bool,
}

impl Drop for Toast {
    fn drop(&mut self) {
        unsafe {
            if !self.font_title.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font_title.0));
            }
            if !self.font_detail.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font_detail.0));
            }
        }
    }
}

/// Show a toast, replacing any toast currently on screen. The click plays only
/// when `sound` is set (clip saved), not for warnings.
pub fn show(
    tray: HWND,
    title: &str,
    detail: &str,
    sound: bool,
    location: &str,
    custom_x: i32,
    custom_y: i32,
) {
    if register_class().is_err() {
        return;
    }
    let instance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => HINSTANCE(h.0),
        Err(_) => return,
    };
    unsafe {
        // A toast already on screen is faded out first.
        if let Ok(old) = FindWindowW(w!("VidyaClipsToast"), PCWSTR::null()) {
            if !old.0.is_null() {
                let _ = PostMessageW(Some(tray), WM_APP_TOAST_FADE, WPARAM(0), LPARAM(0));
            }
        }

        // Measure the detail line before the window exists: a long filename has
        // to wrap onto a second line instead of being cut at the edge.
        let font_title = create_font(11.0, false);
        let font_detail = create_font(13.5, true);
        let lines = wrap_detail(detail, font_detail);
        let height = if lines.len() > 1 {
            H_TWO_LINES
        } else {
            H_ONE_LINE
        };

        let style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT;
        let hwnd = match CreateWindowExW(
            style,
            w!("VidyaClipsToast"),
            w!("VidyaClips"),
            WS_POPUP,
            0,
            0,
            W,
            height,
            None,
            None,
            Some(instance),
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                // No window means no Toast owner, so release the fonts here.
                release_fonts(font_title, font_detail);
                return;
            }
        };
        // The recorder reads the desktop back through Desktop Duplication, so
        // anything on screen ends up in the buffer and shows up in a clip taken
        // a few seconds later. Display affinity is the only way to keep this
        // window out of it, and only WDA_EXCLUDEFROMCAPTURE leaves no trace.
        // A clean clip is worth more than the notification, so a toast that
        // Windows cannot fully hide is not shown at all.
        let (affinity, failure) = hide_from_capture(hwnd);
        if affinity != WDA_EXCLUDEFROMCAPTURE.0 {
            release_fonts(font_title, font_detail);
            let _ = DestroyWindow(hwnd);
            report_affinity(affinity, failure.as_deref());
            if sound {
                play_click();
            }
            return;
        }
        report_affinity(affinity, None);

        let toast = Box::new(Toast {
            title: title.to_string(),
            lines,
            height,
            font_title,
            font_detail,
            closing: false,
        });
        let ptr = Box::into_raw(toast);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        position(hwnd, location, custom_x, custom_y, height);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), FULL_ALPHA, LWA_ALPHA);
        // Showing a layered window can drop the affinity again on some builds;
        // it was verified above, so this is just putting it back.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let _ = InvalidateRect(Some(hwnd), None, true);

        // Close timer: posts back to the tray window, which owns everything.
        let (tx, rx) = mpsc::channel::<()>();
        // HWND wraps a raw pointer and isn't Send; pass its opaque numeric
        // value to the timer thread and reconstruct it only for the Win32 call.
        let tray_token = tray.0 as usize;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(LIFETIME_MS));
            let _ = tx.send(());
            if rx.recv().is_ok() {
                let tray_hwnd = HWND(tray_token as *mut _);
                let _ = PostMessageW(Some(tray_hwnd), WM_APP_TOAST_CLOSED, WPARAM(1), LPARAM(0));
            }
        });
        if sound {
            play_click();
        }
    }
}

/// Keep a window out of every screen capture and report what actually stuck.
/// The return value is the affinity Windows read back (0 when neither value
/// could be applied), plus the error from the first attempt, if any.
fn hide_from_capture(hwnd: HWND) -> (u32, Option<String>) {
    unsafe {
        let mut failure = None;
        for affinity in [WDA_EXCLUDEFROMCAPTURE, WDA_MONITOR] {
            match SetWindowDisplayAffinity(hwnd, affinity) {
                Ok(()) => {
                    // The call can report success and still not stick, so ask
                    // Windows what the window is actually protected with. The
                    // out-parameter is a plain DWORD, not the newtype above.
                    let mut applied = 0u32;
                    if GetWindowDisplayAffinity(hwnd, &mut applied).is_ok()
                        && applied == affinity.0
                    {
                        return (applied, None);
                    }
                }
                Err(e) => failure = failure.or_else(|| Some(format!("{e}"))),
            }
        }
        (0, failure)
    }
}

fn report_affinity(affinity: u32, failure: Option<&str>) {
    if AFFINITY_REPORTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let line = if affinity == WDA_EXCLUDEFROMCAPTURE.0 {
        "toast: excluded from screen capture (affinity 0x11)".to_string()
    } else {
        let detail = failure.map(|e| format!(", {e}")).unwrap_or_default();
        format!(
            "toast: not shown, this Windows cannot hide it from screen capture \
             (affinity 0x{affinity:02x}{detail})"
        )
    };
    crate::config::log_line(&line);
}

unsafe fn release_fonts(font_title: HFONT, font_detail: HFONT) {
    if !font_title.0.is_null() {
        let _ = DeleteObject(HGDIOBJ(font_title.0));
    }
    if !font_detail.0.is_null() {
        let _ = DeleteObject(HGDIOBJ(font_detail.0));
    }
}

/// Start the fade-out of the toast window. Called when the close timer fires
/// or a new toast replaces this one. `tray` receives the destroy message.
pub fn begin_close(hwnd: HWND, tray: HWND) {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Toast;
        if ptr.is_null() {
            let _ = DestroyWindow(hwnd);
            return;
        }
        if (*ptr).closing {
            return;
        }
        (*ptr).closing = true;
        let (tx, rx) = mpsc::channel::<()>();
        let toast_token = hwnd.0 as usize;
        std::thread::spawn(move || {
            for i in 1..=FADE_STEPS {
                std::thread::sleep(std::time::Duration::from_millis(FADE_MS / FADE_STEPS as u64));
                let alpha = FULL_ALPHA.saturating_mul((FADE_STEPS - i) as u8) / FADE_STEPS as u8;
                let toast_hwnd = HWND(toast_token as *mut _);
                unsafe {
                    let _ = SetLayeredWindowAttributes(toast_hwnd, COLORREF(0), alpha, LWA_ALPHA);
                }
            }
            let _ = tx.send(());
        });
        let tray_token = tray.0 as usize;
        std::thread::spawn(move || {
            if rx.recv().is_ok() {
                let tray_hwnd = HWND(tray_token as *mut _);
                let _ = PostMessageW(Some(tray_hwnd), WM_APP_TOAST_CLOSED, WPARAM(1), LPARAM(0));
            }
        });
    }
}



/// Destroy the toast window once the fade finished.
pub fn destroy(hwnd: HWND) {
    unsafe {
        if !hwnd.0.is_null() {
            let _ = DestroyWindow(hwnd);
        }
    }
}

/// Find the live toast window, if any.
pub fn find() -> HWND {
    unsafe { FindWindowW(w!("VidyaClipsToast"), PCWSTR::null()).unwrap_or_default() }
}

unsafe fn position(
    hwnd: HWND,
    location: &str,
    custom_x: i32,
    custom_y: i32,
    height: i32,
) {
    let mut rect = RECT::default();
    if GetClientRect(GetDesktopWindow(), &mut rect).is_err() {
        return;
    }
    let max_x = (rect.right - W).max(0);
    let max_y = (rect.bottom - height).max(0);
    let (x, y) = match location {
        "top_left" => (MARGIN.min(max_x), MARGIN.min(max_y)),
        "bottom_left" => (MARGIN.min(max_x), (rect.bottom - height - MARGIN).max(0)),
        "bottom_right" => (
            (rect.right - W - MARGIN).max(0),
            (rect.bottom - height - MARGIN).max(0),
        ),
        "custom" => (custom_x.clamp(0, max_x), custom_y.clamp(0, max_y)),
        _ => ((rect.right - W - MARGIN).max(0), MARGIN.min(max_y)),
    };
    let _ = SetWindowPos(hwnd, Some(HWND_TOP), x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
}

fn create_font(size: f32, bold: bool) -> HFONT {
    unsafe {
        CreateFontW(
            -(size as i32),
            0,
            0,
            0,
            if bold { 700 } else { FW_NORMAL.0 as i32 },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Segoe UI"),
        )
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Toast;
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_invalid() && !ptr.is_null() {
                paint(hdc, &*ptr);
            }
            EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(-1),
        WM_DESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Toast;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 0x00BBGGRR packed colour, like Win32's RGB macro.
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

unsafe fn paint(hdc: HDC, toast: &Toast) {
    // Rounded dark body, close to the compact Steam notification treatment.
    let bg = CreateSolidBrush(rgb(20, 24, 31));
    let old_brush = SelectObject(hdc, HGDIOBJ::from(bg));
    let _ = SetPolyFillMode(hdc, CREATE_POLYGON_RGN_MODE(2)); // ALTERNATE
    BeginPath(hdc);
    let _ = RoundRect(hdc, 0, 0, W, toast.height, 12, 12);
    EndPath(hdc);
    let region = PathToRegion(hdc);
    if !region.0.is_null() {
        let _ = FillPath(hdc);
        let _ = DeleteObject(HGDIOBJ(region.0));
    }
    let _ = SelectObject(hdc, old_brush);
    let _ = DeleteObject(bg.into());

    // Text-only layout: no artwork, so the detail line can use the full width.
    let text_x = TEXT_LEFT;

    // Muted category/title line and the brighter, slightly heavier detail.
    let old_font = SelectObject(hdc, HGDIOBJ(toast.font_title.0));
    let _ = SetBkMode(hdc, TRANSPARENT);
    let _ = SetTextColor(hdc, rgb(148, 157, 168));
    let title: Vec<char> = toast.title.chars().collect();
    let title_wide: Vec<u16> = truncate_to_width(hdc, &title).encode_utf16().collect();
    let _ = TextOutW(hdc, text_x, 17, &title_wide);

    let old_font2 = SelectObject(hdc, HGDIOBJ(toast.font_detail.0));
    let _ = SetTextColor(hdc, rgb(239, 241, 245));
    for (i, line) in toast.lines.iter().enumerate() {
        let y = 37 + i as i32 * LINE_HEIGHT;
        let wide: Vec<u16> = line.encode_utf16().collect();
        let _ = TextOutW(hdc, text_x, y, &wide);
    }
    let _ = SelectObject(hdc, old_font2);
    let _ = SelectObject(hdc, old_font);
}

/// Split the detail text into at most [`MAX_DETAIL_LINES`] lines that fit the
/// toast width. Breaking after `_`, `-` or `.` keeps timestamps and filenames
/// readable; a single word that is still too long is cut with an ellipsis.
unsafe fn wrap_detail(text: &str, font: HFONT) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let hdc = GetDC(None);
    if hdc.is_invalid() {
        return vec![text.to_string()];
    }
    let old_font = SelectObject(hdc, HGDIOBJ(font.0));

    let mut lines: Vec<String> = Vec::new();
    let mut rest: Vec<char> = text.chars().collect();
    loop {
        let fits = text_width(hdc, &rest) <= TEXT_WIDTH;
        let last_allowed = lines.len() + 1 >= MAX_DETAIL_LINES;
        if fits {
            lines.push(rest.iter().collect());
            break;
        }
        if last_allowed {
            lines.push(truncate_to_width(hdc, &rest));
            break;
        }
        let fit = largest_prefix(hdc, &rest);
        if fit == 0 {
            lines.push("…".to_string());
            break;
        }
        // Prefer a break at a separator, but only when it does not leave a
        // stub of a first line. The separator itself is dropped below, so
        // "vidyaclips_2026-12-13_20-01-44.mp4" breaks into two clean halves.
        let cut = rest[..fit]
            .iter()
            .rposition(|c| matches!(c, '_' | '-' | '.' | ' '))
            .filter(|pos| *pos > fit / 2)
            .unwrap_or(fit);
        lines.push(rest[..cut].iter().collect());
        rest = rest[cut..].to_vec();
        // The separator already ended the previous line, so a leading one here
        // would only look broken.
        while rest.first().is_some_and(|c| matches!(c, '_' | '-' | '.' | ' ')) {
            rest.remove(0);
        }
        if rest.is_empty() {
            break;
        }
    }

    let _ = SelectObject(hdc, old_font);
    let _ = ReleaseDC(None, hdc);
    lines
}

/// Cut `chars` down to `TEXT_WIDTH`, ending with an ellipsis when text was
/// dropped. Never splits a `char`, so UTF-16 pairs stay intact.
unsafe fn truncate_to_width(hdc: HDC, chars: &[char]) -> String {
    if text_width(hdc, chars) <= TEXT_WIDTH {
        return chars.iter().collect();
    }
    let mut fit = largest_prefix(hdc, chars);
    loop {
        if fit == 0 {
            return "…".to_string();
        }
        // "…" is wider than an average character, so dropping one character is
        // not always enough to stay inside the toast.
        let mut text: String = chars.iter().take(fit).collect();
        text.pop();
        text.push('…');
        let wide: Vec<char> = text.chars().collect();
        if text_width(hdc, &wide) <= TEXT_WIDTH {
            return text;
        }
        fit -= 1;
    }
}

/// Number of leading `chars` that fit in one line. Binary search over a handful
/// of widths is plenty for a filename.
unsafe fn largest_prefix(hdc: HDC, chars: &[char]) -> usize {
    let (mut low, mut high) = (0usize, chars.len());
    while low < high {
        let mid = (low + high).div_ceil(2);
        if text_width(hdc, &chars[..mid]) <= TEXT_WIDTH {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    low
}

unsafe fn text_width(hdc: HDC, chars: &[char]) -> i32 {
    if chars.is_empty() {
        return 0;
    }
    let wide: Vec<u16> = chars.iter().collect::<String>().encode_utf16().collect();
    let mut size = SIZE::default();
    let _ = GetTextExtentPoint32W(hdc, &wide, &mut size);
    size.cx
}

fn register_class() -> Result<()> {
    static ONCE: AtomicBool = AtomicBool::new(false);
    if ONCE.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: HINSTANCE(GetModuleHandleW(None)?.0),
            lpszClassName: w!("VidyaClipsToast"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        let atom = RegisterClassExW(&class);
        if atom == 0 {
            anyhow::bail!("RegisterClassExW(toast) failed");
        }
    }
    Ok(())
}