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
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BeginPath, CLEARTYPE_QUALITY, CREATE_POLYGON_RGN_MODE, CreateFontW,
    CreateSolidBrush, DeleteObject, DEFAULT_CHARSET, DEFAULT_PITCH, EndPaint, EndPath, FillPath,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_NORMAL, HDC, HFONT, HGDIOBJ, InvalidateRect,
    PAINTSTRUCT, PathToRegion, RoundRect, SelectObject,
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
const H: i32 = 70;
const MARGIN: i32 = 16;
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
    detail: String,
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

        let style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT;
        let hwnd = match CreateWindowExW(
            style,
            w!("VidyaClipsToast"),
            w!("VidyaClips"),
            WS_POPUP,
            0,
            0,
            W,
            H,
            None,
            None,
            Some(instance),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        let toast = Box::new(Toast {
            title: title.to_string(),
            detail: detail.to_string(),
            font_title: create_font(11.0, false),
            font_detail: create_font(13.5, true),
            closing: false,
        });
        let ptr = Box::into_raw(toast);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        position(hwnd, location, custom_x, custom_y);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), FULL_ALPHA, LWA_ALPHA);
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

unsafe fn position(hwnd: HWND, location: &str, custom_x: i32, custom_y: i32) {
    let mut rect = RECT::default();
    if GetClientRect(GetDesktopWindow(), &mut rect).is_err() {
        return;
    }
    let max_x = (rect.right - W).max(0);
    let max_y = (rect.bottom - H).max(0);
    let (x, y) = match location {
        "top_left" => (MARGIN.min(max_x), MARGIN.min(max_y)),
        "bottom_left" => (MARGIN.min(max_x), (rect.bottom - H - MARGIN).max(0)),
        "bottom_right" => ((rect.right - W - MARGIN).max(0), (rect.bottom - H - MARGIN).max(0)),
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
    let _ = RoundRect(hdc, 0, 0, W, H, 12, 12);
    EndPath(hdc);
    let region = PathToRegion(hdc);
    if !region.0.is_null() {
        let _ = FillPath(hdc);
        let _ = DeleteObject(HGDIOBJ(region.0));
    }
    let _ = SelectObject(hdc, old_brush);
    let _ = DeleteObject(bg.into());

    // Text-only layout: remove the artwork and capture glyph, and use the
    // freed space for a wider detail line.
    let text_x = 16;

    // Muted category/title line and the brighter, slightly heavier detail.
    let old_font = SelectObject(hdc, HGDIOBJ(toast.font_title.0));
    let _ = SetBkMode(hdc, TRANSPARENT);
    let _ = SetTextColor(hdc, rgb(148, 157, 168));
    let title_wide = fit_line(&toast.title, 36);
    let _ = TextOutW(hdc, text_x, 17, &title_wide);

    let old_font2 = SelectObject(hdc, HGDIOBJ(toast.font_detail.0));
    let _ = SetTextColor(hdc, rgb(239, 241, 245));
    let detail_wide = fit_line(&toast.detail, 34);
    let _ = TextOutW(hdc, text_x, 37, &detail_wide);
    let _ = SelectObject(hdc, old_font2);
    let _ = SelectObject(hdc, old_font);
}

/// Keep both lines inside the compact toast without cutting a UTF-16 surrogate
/// pair when a long filename or warning needs to be shortened.
fn fit_line(text: &str, max_chars: usize) -> Vec<u16> {
    let mut chars = text.chars();
    let mut fitted: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        fitted.pop();
        fitted.push('…');
    }
    fitted.encode_utf16().collect()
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