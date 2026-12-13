//! A small Steam-style overlay notification: a dark, rounded, click-through
//! window near the top-right corner of the screen with an icon, a muted title
//! and a white detail line. Shown for a few seconds after a clip is saved,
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
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_NORMAL, HBRUSH, HDC, HFONT, HGDIOBJ,
    InvalidateRect, PAINTSTRUCT, PathToRegion, RoundRect, SelectObject, SetBkMode, SetPolyFillMode,
    SetTextColor, TextOutW, TRANSPARENT,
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
    icon: HICON,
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
            if !self.icon.0.is_null() {
                let _ = DestroyIcon(self.icon);
            }
        }
    }
}

/// Show a toast, replacing any toast currently on screen. The click plays only
/// when `sound` is set (clip saved), not for warnings.
pub fn show(tray: HWND, title: &str, detail: &str, sound: bool) {
    if register_class().is_err() {
        return;
    }
    let instance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => HINSTANCE(h.0),
        Err(_) => return,
    };
    unsafe {
        // A toast already on screen is faded out first.
        if let Ok(old) = FindWindowW(w!("ClipsmithToast"), PCWSTR::null()) {
            if !old.0.is_null() {
                let _ = PostMessageW(Some(tray), WM_APP_TOAST_FADE, WPARAM(0), LPARAM(0));
            }
        }

        let style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT;
        let hwnd = match CreateWindowExW(
            style,
            w!("ClipsmithToast"),
            w!("Clipsmith"),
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
        let icon = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        let toast = Box::new(Toast {
            title: title.to_string(),
            detail: detail.to_string(),
            icon,
            font_title: create_font(11.0, true),
            font_detail: create_font(13.5, false),
            closing: false,
        });
        let ptr = Box::into_raw(toast);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        position(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), FULL_ALPHA, LWA_ALPHA);
        let _ = InvalidateRect(Some(hwnd), None, true);

        // Close timer: posts back to the tray window, which owns everything.
        let (tx, rx) = mpsc::channel::<()>();
        let tray_thread = tray;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(LIFETIME_MS));
            let _ = tx.send(());
            if rx.recv().is_ok() {
                let _ = PostMessageW(Some(tray_thread), WM_APP_TOAST_CLOSED, WPARAM(1), LPARAM(0));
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
        std::thread::spawn(move || {
            for i in 1..=FADE_STEPS {
                std::thread::sleep(std::time::Duration::from_millis(FADE_MS / FADE_STEPS as u64));
                let alpha = FULL_ALPHA.saturating_mul((FADE_STEPS - i) as u8) / FADE_STEPS as u8;
                unsafe {
                    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
                }
            }
            let _ = tx.send(());
        });
        let tray_thread = tray;
        std::thread::spawn(move || {
            if rx.recv().is_ok() {
                let _ = PostMessageW(Some(tray_thread), WM_APP_TOAST_CLOSED, WPARAM(1), LPARAM(0));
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
    unsafe { FindWindowW(w!("ClipsmithToast"), PCWSTR::null()).unwrap_or_default() }
}

unsafe fn position(hwnd: HWND) {
    let mut rect = RECT::default();
    if GetClientRect(GetDesktopWindow(), &mut rect).is_err() {
        return;
    }
    let x = rect.right - W - MARGIN;
    let y = MARGIN;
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
    // The window is exactly W x H; use the constants directly.
    let w = W;
    let h = H;

    // Rounded dark body.
    let bg = CreateSolidBrush(rgb(24, 26, 29));
    let old_brush = SelectObject(hdc, HGDIOBJ::from(bg));
    let _ = SetPolyFillMode(hdc, CREATE_POLYGON_RGN_MODE(2)); // ALTERNATE
    BeginPath(hdc);
    let _ = RoundRect(hdc, 0, 0, w, h, 12, 12);
    EndPath(hdc);
    let region = PathToRegion(hdc);
    if !region.0.is_null() {
        let _ = FillPath(hdc);
        let _ = DeleteObject(HGDIOBJ(region.0));
    }
    let _ = SelectObject(hdc, old_brush);
    let _ = DeleteObject(HBRUSH(bg.0));

    // Icon on the left.
    let has_icon = !toast.icon.0.is_null();
    if has_icon {
        let _ = DrawIconEx(
            hdc,
            10,
            (h / 2 - 24) as i32,
            toast.icon,
            48,
            48,
            0,
            None,
            DI_NORMAL,
        );
    }
    let text_x = if has_icon { 66 } else { 12 };

    // Title line, muted grey.
    let old_font = SelectObject(hdc, HGDIOBJ(toast.font_title.0));
    let _ = SetBkMode(hdc, TRANSPARENT);
    let _ = SetTextColor(hdc, rgb(158, 163, 170));
    let title_wide: Vec<u16> = toast.title.encode_utf16().collect();
    let _ = TextOutW(hdc, text_x, 10, &title_wide);

    // Detail line, white, slightly larger.
    let old_font2 = SelectObject(hdc, HGDIOBJ(toast.font_detail.0));
    let _ = SetTextColor(hdc, rgb(240, 242, 245));
    let detail_wide: Vec<u16> = toast.detail.encode_utf16().collect();
    let _ = TextOutW(hdc, text_x, 32, &detail_wide);
    let _ = SelectObject(hdc, old_font2);
    let _ = SelectObject(hdc, old_font);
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
            lpszClassName: w!("ClipsmithToast"),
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