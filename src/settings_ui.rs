//! The settings window.
//!
//! Plain Win32 controls, no toolkit and no webview: the whole window is a few
//! hundred lines and opens instantly. It edits a copy of [`Settings`]; nothing
//! touches the live recorder until Save is pressed.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, COLOR_BTNFACE, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH, DeleteObject,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_NORMAL, HBRUSH, HDC, HFONT, HGDIOBJ, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
use windows::Win32::UI::Shell::{
    BIF_EDITBOX, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW,
    SHGetPathFromIDListW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, w};

use crate::app::App;
use crate::capture::monitors;
use crate::config::{
    DEFAULT_FILENAME, Hotkey, MAX_AUDIO_KBPS, MAX_BITRATE_MBPS, MAX_CLIP_SECS, MIN_AUDIO_KBPS,
    MIN_BITRATE_MBPS, MIN_CLIP_SECS, MIN_SHORT_CLIP_SECS, Settings, preview_filename,
};

const ID_SAVE: i32 = 1; // IDOK, so Enter works through IsDialogMessage
const ID_CANCEL: i32 = 2; // IDCANCEL, same for Escape

const ID_CLIP: i32 = 100;
const ID_SHORT: i32 = 101;
const ID_HOTKEY_FULL: i32 = 102;
const ID_HOTKEY_SHORT: i32 = 103;
const ID_AUTOSTART: i32 = 104;
const ID_CODEC: i32 = 110;
const ID_FPS: i32 = 111;
const ID_BITRATE: i32 = 112;
const ID_RATE_CONTROL: i32 = 113;
const ID_MONITOR: i32 = 114;
const ID_CAPTURE: i32 = 115;
const ID_GAME: i32 = 120;
const ID_MIC: i32 = 121;
const ID_GAME_GAIN: i32 = 122;
const ID_MIC_GAIN: i32 = 123;
const ID_AUDIO_KBPS: i32 = 124;
const ID_OUT: i32 = 130;
const ID_BROWSE: i32 = 131;
const ID_TOAST_POSITION: i32 = 132;
const ID_TOAST_X: i32 = 133;
const ID_TOAST_Y: i32 = 134;
const ID_FILENAME: i32 = 135;
const ID_TOAST_ENABLED: i32 = 136;
const ID_TOAST_SOUND: i32 = 137;
const ID_TOAST_TEST: i32 = 138;
const ID_GITHUB: i32 = 139;
const ID_FILENAME_DEFAULT: i32 = 140;
const ID_FILENAME_HELP: i32 = 141;

const CLIENT_W: i32 = 486;
const CLIENT_H: i32 = 696;

/// Shown (and opened) at the bottom left of the window. Static link: the app
/// itself never touches the network.
const REPO_URL: &str = "https://github.com/maxwhackem/vidyaclips";
const REPO_LABEL: &str = "github.com/maxwhackem/vidyaclips";

// Tooltip messages and styles from commctrl.h. Spelled out here so the balloon
// needs nothing beyond the window APIs this file already uses.
const TTM_ADDTOOLW: u32 = WM_USER + 50;
const TTM_SETMAXTIPWIDTH: u32 = WM_USER + 24;
const TTM_SETDELAYTIME: u32 = WM_USER + 3;
/// TTDT_AUTOPOP: how long the balloon stays up once it appears.
const TTDT_AUTOPOP: usize = 2;
const TTS_ALWAYSTIP: u32 = 0x0001;
const TTS_BALLOON: u32 = 0x0040;
const TTF_IDISHWND: u32 = 0x0001;
const TTF_SUBCLASS: u32 = 0x0010;
/// Width limit that lets the balloon wrap onto several lines.
const TOOLTIP_WIDTH: i32 = 330;

/// Shown in the balloon behind the filename "?". One token per line, so the
/// list stays readable without a paragraph of help text in the window.
const TOKEN_HELP: &str = "Tokens are plain text, replaced when you save:\r\n\
%vidyaclips% = vidyaclips\r\n\
%fulldate% = 2026-12-13\r\n\
%time% = 20-01-44\r\n\
%year% = 2026   %month% = 12   %day% = 13\r\n\
%hour% = 20   %minute% = 01   %second% = 44\r\n\
%windowname% = title of the window in front\r\n\
%process% = its program, e.g. SonsOfTheForest\r\n\
Anything else is kept exactly as typed.";

/// `TTTOOLINFOW` from commctrl.h, declared by hand because windows-rs only
/// exposes it behind a feature this app otherwise does not need. comctl32 reads
/// most of these fields, so the compiler cannot see them used.
#[repr(C)]
#[allow(dead_code)]
struct ToolInfoW {
    cb_size: u32,
    flags: u32,
    hwnd: HWND,
    /// With TTF_IDISHWND this is the control the balloon points at.
    id: usize,
    rect: RECT,
    hinst: HINSTANCE,
    text: PWSTR,
    lparam: LPARAM,
    reserved: *mut c_void,
    /// comctl32 keeps internal state here; the struct has to include it.
    scratch: [u16; 80],
}

/// Posted to the tray window when this window goes away. Sending a message
/// instead of calling back into `App` keeps the two window procedures from
/// re-entering each other while a window is being destroyed.
pub const WM_APP_SETTINGS_CLOSED: u32 = WM_APP + 3;

#[derive(Clone, Copy, Default)]
struct Controls {
    clip: HWND,
    short: HWND,
    hotkey_full: HWND,
    hotkey_short: HWND,
    codec: HWND,
    fps: HWND,
    bitrate: HWND,
    rate_control: HWND,
    monitor: HWND,
    capture: HWND,
    game: HWND,
    mic: HWND,
    game_gain: HWND,
    mic_gain: HWND,
    audio_kbps: HWND,
    out: HWND,
    toast_position: HWND,
    toast_x: HWND,
    toast_y: HWND,
    toast_enabled: HWND,
    toast_sound: HWND,
    filename: HWND,
    link: HWND,
    autostart: HWND,
}

pub struct Form {
    app: *mut App,
    /// Tray window, notified when this window closes.
    tray: HWND,
    settings: Settings,
    hwnd: HWND,
    font: HFONT,
    c: Controls,
    monitors: Vec<(String, String)>,
    /// Text buffer the tooltip points at; owned here so it outlives the window.
    help: Vec<u16>,
}

impl Drop for Form {
    fn drop(&mut self) {
        if !self.font.0.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.font.0));
            }
        }
    }
}

/// Open (or create) the settings window. The caller keeps ownership of `app`
/// for the lifetime of the window, which is guaranteed to be shorter than the
/// tray window's.
pub unsafe fn open(app: *mut App, settings: Settings) -> Result<()> {
    register_class()?;
    let form = Box::new(Form {
        app,
        tray: (*app).hwnd,
        monitors: monitor_entries(),
        settings,
        hwnd: HWND::default(),
        font: create_font(),
        c: Controls::default(),
        help: Vec::new(),
    });
    let form_ptr = Box::into_raw(form);

    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: CLIENT_W,
        bottom: CLIENT_H,
    };
    AdjustWindowRect(&mut rect, style, false).ok();
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let x = (GetSystemMetrics(SM_CXSCREEN) - width) / 2;
    let y = (GetSystemMetrics(SM_CYSCREEN) - height) / 2;

    let instance = HINSTANCE(GetModuleHandleW(None)?.0);
    let hwnd = match CreateWindowExW(
        WS_EX_CONTROLPARENT,
        w!("VidyaClipsSettings"),
        w!("VidyaClips settings"),
        style,
        x.max(0),
        y.max(0),
        width,
        height,
        None,
        None,
        Some(instance),
        Some(form_ptr as *const c_void),
    ) {
        Ok(hwnd) => hwnd,
        Err(e) => {
            // WM_CREATE never ran, so reclaim the allocation (and font) here.
            drop(Box::from_raw(form_ptr));
            return Err(e).context("create settings window");
        }
    };

    (*app).settings_hwnd = Some(hwnd);
    let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
    let _ = SetForegroundWindow(hwnd);
    Ok(())
}

fn register_class() -> Result<()> {
    static READY: AtomicBool = AtomicBool::new(false);
    if READY.load(Ordering::Relaxed) {
        return Ok(());
    }
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hIcon: LoadIconW(Some(instance), PCWSTR(1 as *const u16)).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            // COLOR_BTNFACE + 1 asks Windows for the dialog-face brush.
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 as isize + 1) as *mut c_void),
            lpszClassName: w!("VidyaClipsSettings"),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            bail!("RegisterClassW(VidyaClipsSettings) failed");
        }
    }
    READY.store(true, Ordering::Relaxed);
    Ok(())
}

fn create_font() -> HFONT {
    unsafe {
        CreateFontW(
            -13,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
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

// ---------------------------------------------------------------------------
// Control creation / reading
// ---------------------------------------------------------------------------

unsafe fn child(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: WINDOW_STYLE,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    font: HFONT,
) -> HWND {
    let text = wide(text);
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        class,
        PCWSTR(text.as_ptr()),
        style,
        x,
        y,
        w,
        h,
        Some(parent),
        Some(HMENU(id as isize as *mut c_void)),
        None,
        None,
    )
    .unwrap_or_default();
    if !font.0.is_null() {
        SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    }
    hwnd
}

unsafe fn label(p: HWND, text: &str, x: i32, y: i32, w: i32, h: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("STATIC"),
        text,
        WS_CHILD | WS_VISIBLE,
        0,
        x,
        y,
        w,
        h,
        font,
    )
}

unsafe fn group(p: HWND, text: &str, x: i32, y: i32, w: i32, h: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("BUTTON"),
        text,
        WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_GROUPBOX as u32),
        0,
        x,
        y,
        w,
        h,
        font,
    )
}

unsafe fn edit(p: HWND, text: &str, id: i32, x: i32, y: i32, w: i32, h: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("EDIT"),
        text,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        id,
        x,
        y,
        w,
        h,
        font,
    )
}

/// A read-only edit control that captures the next key combination instead of
/// requiring users to type a hotkey string.
unsafe fn hotkey_edit(
    parent: HWND,
    text: &str,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    font: HFONT,
) -> HWND {
    let hwnd = child(
        parent,
        w!("EDIT"),
        text,
        WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | WS_BORDER
            | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_READONLY as u32),
        id,
        x,
        y,
        w,
        h,
        font,
    );
    if !hwnd.0.is_null() {
        let old_proc = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, old_proc);
        SetWindowLongPtrW(hwnd, GWLP_WNDPROC, hotkey_edit_proc as usize as isize);
    }
    hwnd
}

unsafe fn combo(p: HWND, id: i32, x: i32, y: i32, w: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("COMBOBOX"),
        "",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        id,
        x,
        y,
        w,
        200,
        font,
    )
}

unsafe fn check(p: HWND, text: &str, id: i32, x: i32, y: i32, w: i32, font: HFONT) -> HWND {
    child(
        p,
        w!("BUTTON"),
        text,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        id,
        x,
        y,
        w,
        20,
        font,
    )
}

unsafe fn button(
    p: HWND,
    text: &str,
    id: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    default: bool,
    font: HFONT,
) -> HWND {
    let style = if default {
        BS_DEFPUSHBUTTON
    } else {
        BS_PUSHBUTTON
    };
    child(
        p,
        w!("BUTTON"),
        text,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(style as u32),
        id,
        x,
        y,
        w,
        h,
        font,
    )
}

unsafe fn text_of(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd).max(0) as usize;
    let mut buf = vec![0u16; len + 1];
    let n = GetWindowTextW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe fn set_text(hwnd: HWND, text: &str) {
    let text = wide(text);
    let _ = SetWindowTextW(hwnd, PCWSTR(text.as_ptr()));
}

unsafe fn combo_add(hwnd: HWND, text: &str) {
    let text = wide(text);
    SendMessageW(
        hwnd,
        CB_ADDSTRING,
        Some(WPARAM(0)),
        Some(LPARAM(text.as_ptr() as isize)),
    );
}

unsafe fn combo_select(hwnd: HWND, index: i32) {
    SendMessageW(
        hwnd,
        CB_SETCURSEL,
        Some(WPARAM(index.max(0) as usize)),
        Some(LPARAM(0)),
    );
}

unsafe fn combo_index(hwnd: HWND) -> i32 {
    SendMessageW(hwnd, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 as i32
}

unsafe fn check_state(hwnd: HWND) -> bool {
    SendMessageW(hwnd, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 == 1
}

unsafe fn set_check(hwnd: HWND, on: bool) {
    SendMessageW(
        hwnd,
        BM_SETCHECK,
        Some(WPARAM(if on { 1 } else { 0 })),
        Some(LPARAM(0)),
    );
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn num(v: f32) -> String {
    if (v - v.round()).abs() < 0.001 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

unsafe fn build(form: &mut Form, hwnd: HWND) {
    form.hwnd = hwnd;
    let f = form.font;
    let s = form.settings.clone();

    group(hwnd, "Buffer", 12, 12, 462, 108, f);
    label(hwnd, "Clip length", 26, 36, 78, 18, f);
    form.c.clip = edit(hwnd, &num(s.clip_secs), ID_CLIP, 108, 33, 56, 23, f);
    label(hwnd, "seconds", 170, 36, 52, 18, f);
    label(hwnd, "Short clip", 246, 36, 64, 18, f);
    form.c.short = edit(hwnd, &num(s.short_clip_secs), ID_SHORT, 314, 33, 52, 23, f);
    label(hwnd, "seconds", 372, 36, 52, 18, f);

    label(hwnd, "Full hotkey", 26, 64, 82, 18, f);
    form.c.hotkey_full = hotkey_edit(hwnd, &s.hotkey_save, ID_HOTKEY_FULL, 112, 61, 96, 23, f);
    label(hwnd, "Short hotkey", 232, 64, 90, 18, f);
    form.c.hotkey_short = hotkey_edit(hwnd, &s.hotkey_short, ID_HOTKEY_SHORT, 326, 61, 96, 23, f);

    form.c.autostart = check(
        hwnd,
        "Start the buffer automatically when VidyaClips launches",
        ID_AUTOSTART,
        26,
        85,
        340,
        f,
    );
    label(
        hwnd,
        "Click a hotkey box, then press a key or combination.",
        26,
        105,
        420,
        14,
        f,
    );

    group(hwnd, "Video", 12, 128, 462, 174, f);
    label(hwnd, "Codec", 26, 152, 44, 18, f);
    form.c.codec = combo(hwnd, ID_CODEC, 76, 149, 130, f);
    label(hwnd, "Frame rate", 226, 152, 66, 18, f);
    form.c.fps = combo(hwnd, ID_FPS, 296, 149, 74, f);

    label(hwnd, "Bitrate", 26, 182, 44, 18, f);
    form.c.bitrate = edit(hwnd, &num(s.bitrate_mbps), ID_BITRATE, 76, 179, 56, 23, f);
    label(hwnd, "Mbps", 138, 182, 44, 18, f);
    label(hwnd, "Rate control", 226, 182, 72, 18, f);
    form.c.rate_control = combo(hwnd, ID_RATE_CONTROL, 304, 179, 150, f);

    label(hwnd, "Display", 26, 212, 44, 18, f);
    form.c.monitor = combo(hwnd, ID_MONITOR, 76, 209, 240, f);
    // One short line: the old wrapped sentence broke "1920x1080" in half.
    label(
        hwnd,
        &format!("Encodes at {}x{}", s.width, s.height),
        322,
        212,
        148,
        18,
        f,
    );

    label(hwnd, "Capture", 26, 242, 60, 18, f);
    form.c.capture = combo(hwnd, ID_CAPTURE, 90, 239, 340, f);

    group(hwnd, "Audio", 12, 310, 462, 126, f);
    form.c.game = check(hwnd, "System audio", ID_GAME, 26, 334, 130, f);
    label(hwnd, "Volume", 196, 334, 48, 18, f);
    form.c.game_gain = edit(
        hwnd,
        &format!("{:.2}", s.game_gain),
        ID_GAME_GAIN,
        250,
        331,
        50,
        23,
        f,
    );

    form.c.mic = check(hwnd, "Microphone", ID_MIC, 26, 358, 120, f);
    label(hwnd, "Volume", 196, 358, 48, 18, f);
    form.c.mic_gain = edit(
        hwnd,
        &format!("{:.2}", s.mic_gain),
        ID_MIC_GAIN,
        250,
        355,
        50,
        23,
        f,
    );

    label(hwnd, "Audio bitrate", 26, 386, 78, 18, f);
    form.c.audio_kbps = edit(
        hwnd,
        &s.audio_kbps.to_string(),
        ID_AUDIO_KBPS,
        110,
        383,
        56,
        23,
        f,
    );
    label(hwnd, "kbps", 172, 386, 40, 18, f);
    label(
        hwnd,
        "AAC-LC, 48 kHz stereo. Volume 1.00 leaves the source untouched.",
        26,
        410,
        430,
        16,
        f,
    );

    group(hwnd, "Output", 12, 444, 462, 96, f);
    label(hwnd, "Folder", 26, 468, 40, 18, f);
    form.c.out = edit(hwnd, &s.out_dir, ID_OUT, 70, 465, 298, 23, f);
    child(
        hwnd,
        w!("BUTTON"),
        "Browse...",
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
        ID_BROWSE,
        376,
        463,
        82,
        26,
        f,
    );

    label(hwnd, "Filename", 26, 496, 50, 18, f);
    // The token list lives in a balloon tooltip instead of a label, so it can be
    // as long as it needs to be without being clipped by the group box.
    let help_button = button(hwnd, "?", ID_FILENAME_HELP, 78, 491, 22, 26, false, f);
    form.c.filename = edit(hwnd, &s.filename, ID_FILENAME, 104, 493, 274, 23, f);
    button(
        hwnd,
        "Default",
        ID_FILENAME_DEFAULT,
        384,
        491,
        72,
        26,
        false,
        f,
    );
    token_tooltip(form, hwnd, help_button);

    group(hwnd, "Notifications", 12, 548, 462, 96, f);
    label(hwnd, "Toast position", 26, 570, 78, 18, f);
    form.c.toast_position = combo(hwnd, ID_TOAST_POSITION, 108, 567, 150, f);
    label(hwnd, "X", 270, 570, 16, 18, f);
    form.c.toast_x = edit(hwnd, &s.toast_x.to_string(), ID_TOAST_X, 288, 567, 54, 23, f);
    label(hwnd, "Y", 352, 570, 16, 18, f);
    form.c.toast_y = edit(hwnd, &s.toast_y.to_string(), ID_TOAST_Y, 370, 567, 54, 23, f);

    form.c.toast_enabled = check(hwnd, "Show toast", ID_TOAST_ENABLED, 26, 595, 110, f);
    form.c.toast_sound = check(hwnd, "Sound", ID_TOAST_SOUND, 150, 595, 90, f);
    button(hwnd, "Test toast", ID_TOAST_TEST, 376, 592, 82, 24, false, f);
    label(
        hwnd,
        "Custom X/Y are pixels from the screen's upper-left corner.",
        26,
        620,
        430,
        16,
        f,
    );

    button(hwnd, "Save", ID_SAVE, 274, 654, 90, 28, true, f);
    button(hwnd, "Cancel", ID_CANCEL, 374, 654, 90, 28, false, f);

    // Version and repository link hug the bottom-left corner. The link is a
    // static control with SS_NOTIFY (0x0100), so a click arrives as a command.
    label(
        hwnd,
        concat!("VidyaClips ", env!("CARGO_PKG_VERSION")),
        26,
        654,
        160,
        16,
        f,
    );
    form.c.link = child(
        hwnd,
        w!("STATIC"),
        REPO_LABEL,
        WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x0100),
        ID_GITHUB,
        26,
        670,
        246,
        16,
        f,
    );

    // --- populate ---------------------------------------------------------
    combo_add(form.c.codec, "HEVC (H.265)");
    combo_add(form.c.codec, "H.264");
    combo_select(form.c.codec, if s.codec == "h264" { 1 } else { 0 });

    for fps in [60u32, 120, 144, 240] {
        combo_add(form.c.fps, &format!("{fps} fps"));
    }
    let fps_index = match s.fps {
        0..=60 => 0,
        61..=120 => 1,
        121..=144 => 2,
        _ => 3,
    };
    combo_select(form.c.fps, fps_index);

    combo_add(form.c.rate_control, "Variable (peak capped)");
    combo_add(form.c.rate_control, "Constant quality");
    combo_add(form.c.rate_control, "Constant bitrate");
    let rc_index = match s.rate_control.as_str() {
        "quality" => 1,
        "cbr" => 2,
        _ => 0,
    };
    combo_select(form.c.rate_control, rc_index);

    for (label, _) in &form.monitors {
        combo_add(form.c.monitor, label);
    }
    let mon_index = form
        .monitors
        .iter()
        .position(|(_, value)| *value == s.monitor)
        .unwrap_or(0) as i32;
    combo_select(form.c.monitor, mon_index);

    combo_add(form.c.capture, "Automatic (borderless when possible)");
    combo_add(form.c.capture, "Desktop duplication (no border)");
    combo_add(form.c.capture, "Windows Graphics Capture (yellow border)");
    let capture_index = match s.capture.as_str() {
        "wgc" => 2,
        "desktop_dup" => 1,
        _ => 0,
    };
    combo_select(form.c.capture, capture_index);

    for position in [
        "Top right",
        "Top left",
        "Bottom right",
        "Bottom left",
        "Custom coordinates",
    ] {
        combo_add(form.c.toast_position, position);
    }
    let toast_position_index = match s.toast_position.as_str() {
        "top_left" => 1,
        "bottom_right" => 2,
        "bottom_left" => 3,
        "custom" => 4,
        _ => 0,
    };
    combo_select(form.c.toast_position, toast_position_index);

    set_check(form.c.game, s.audio_game);
    set_check(form.c.mic, s.audio_mic);
    set_check(form.c.autostart, s.autostart);
    set_check(form.c.toast_enabled, s.toast_enabled);
    set_check(form.c.toast_sound, s.toast_sound);
}

fn monitor_entries() -> Vec<(String, String)> {
    let mut out = vec![("Primary display".to_string(), "primary".to_string())];
    if let Ok(list) = monitors() {
        for (i, m) in list.iter().enumerate() {
            out.push((format!("Display {i}: {}", m.label()), i.to_string()));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Reading back
// ---------------------------------------------------------------------------

fn parse_num<T: std::str::FromStr>(text: String, what: &str) -> Result<T, String> {
    text.trim()
        .parse()
        .map_err(|_| format!("{what} is not a valid number: \"{}\"", text.trim()))
}

unsafe fn collect(form: &Form) -> Result<Settings, String> {
    let mut s = form.settings.clone();

    s.clip_secs = parse_num(text_of(form.c.clip), "Clip length")?;
    s.short_clip_secs = parse_num(text_of(form.c.short), "Short clip length")?;
    if !(MIN_CLIP_SECS..=MAX_CLIP_SECS).contains(&s.clip_secs) {
        return Err(format!(
            "Clip length must be between {} and {} seconds.",
            MIN_CLIP_SECS, MAX_CLIP_SECS
        ));
    }
    if s.short_clip_secs < MIN_SHORT_CLIP_SECS || s.short_clip_secs > s.clip_secs {
        return Err(format!(
            "Short clip length must be at least {} seconds and no longer than the full clip.",
            MIN_SHORT_CLIP_SECS
        ));
    }

    s.hotkey_save = text_of(form.c.hotkey_full).trim().to_string();
    s.hotkey_short = text_of(form.c.hotkey_short).trim().to_string();
    if Hotkey::parse(&s.hotkey_save).is_none() {
        return Err(format!(
            "\"{}\" is not a usable hotkey. Try a bare key like F8 or a combo like Ctrl+Alt+F10.",
            s.hotkey_save
        ));
    }
    if Hotkey::parse(&s.hotkey_short).is_none() {
        return Err(format!(
            "\"{}\" is not a usable hotkey. Try a bare key like F9 or a combo like Ctrl+Alt+F9.",
            s.hotkey_short
        ));
    }
    if s.hotkey_save == s.hotkey_short {
        return Err("The two hotkeys must be different.".into());
    }

    s.codec = match combo_index(form.c.codec) {
        1 => "h264".into(),
        _ => "hevc".into(),
    };
    s.fps = match combo_index(form.c.fps) {
        0 => 60,
        1 => 120,
        2 => 144,
        _ => 240,
    };
    s.bitrate_mbps = parse_num(text_of(form.c.bitrate), "Bitrate")?;
    if !(MIN_BITRATE_MBPS..=MAX_BITRATE_MBPS).contains(&s.bitrate_mbps) {
        return Err(format!(
            "Bitrate must be between {MIN_BITRATE_MBPS} and {MAX_BITRATE_MBPS} Mbps."
        ));
    }
    s.rate_control = match combo_index(form.c.rate_control) {
        1 => "quality".into(),
        2 => "cbr".into(),
        _ => "vbr".into(),
    };
    let mon = combo_index(form.c.monitor).max(0) as usize;
    s.monitor = form
        .monitors
        .get(mon)
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "primary".into());
    s.capture = match combo_index(form.c.capture) {
        1 => "desktop_dup".into(),
        2 => "wgc".into(),
        _ => "auto".into(),
    };

    s.audio_game = check_state(form.c.game);
    s.audio_mic = check_state(form.c.mic);
    s.game_gain = parse_num(text_of(form.c.game_gain), "System audio volume")?;
    s.mic_gain = parse_num(text_of(form.c.mic_gain), "Microphone volume")?;
    if !(0.0..=8.0).contains(&s.game_gain) || !(0.0..=8.0).contains(&s.mic_gain) {
        return Err("Volumes must be between 0 and 8.".into());
    }
    s.audio_kbps = parse_num(text_of(form.c.audio_kbps), "Audio bitrate")?;
    if !(MIN_AUDIO_KBPS..=MAX_AUDIO_KBPS).contains(&s.audio_kbps) {
        return Err(format!(
            "Audio bitrate must be between {MIN_AUDIO_KBPS} and {MAX_AUDIO_KBPS} kbps."
        ));
    }

    s.out_dir = text_of(form.c.out).trim().to_string();
    if s.out_dir.is_empty() {
        return Err("Choose a folder for clips.".into());
    }

    s.toast_position = toast_position_value(combo_index(form.c.toast_position)).into();
    s.toast_x = parse_num(text_of(form.c.toast_x), "Custom toast X")?;
    s.toast_y = parse_num(text_of(form.c.toast_y), "Custom toast Y")?;
    if !(0..=32_767).contains(&s.toast_x) || !(0..=32_767).contains(&s.toast_y) {
        return Err("Custom toast coordinates must be between 0 and 32767 pixels.".into());
    }

    s.filename = text_of(form.c.filename).trim().to_string();
    s.toast_enabled = check_state(form.c.toast_enabled);
    s.toast_sound = check_state(form.c.toast_sound);

    s.autostart = check_state(form.c.autostart);

    s.clamp();
    Ok(s)
}

/// Create the balloon that lists the filename tokens. It appears when the
/// pointer rests on the "?" button, like a Windows help bubble, and stays up
/// long enough to read.
unsafe fn token_tooltip(form: &mut Form, parent: HWND, anchor: HWND) {
    // The tool points at this buffer for as long as the window lives.
    form.help = TOKEN_HELP.encode_utf16().chain(std::iter::once(0)).collect();
    let tip = match CreateWindowExW(
        WINDOW_EX_STYLE(0),
        w!("tooltips_class32"),
        PCWSTR::null(),
        WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP | TTS_BALLOON),
        0,
        0,
        0,
        0,
        Some(parent),
        None,
        None,
        None,
    ) {
        Ok(hwnd) => hwnd,
        // No balloon just means the "?" does nothing; the field still works.
        Err(_) => return,
    };
    SendMessageW(
        tip,
        TTM_SETMAXTIPWIDTH,
        Some(WPARAM(0)),
        Some(LPARAM(TOOLTIP_WIDTH as isize)),
    );
    SendMessageW(
        tip,
        TTM_SETDELAYTIME,
        Some(WPARAM(TTDT_AUTOPOP)),
        Some(LPARAM(20_000)),
    );

    let mut info = ToolInfoW {
        cb_size: std::mem::size_of::<ToolInfoW>() as u32,
        flags: TTF_IDISHWND | TTF_SUBCLASS,
        hwnd: parent,
        id: anchor.0 as usize,
        rect: RECT::default(),
        hinst: HINSTANCE::default(),
        text: PWSTR(form.help.as_mut_ptr()),
        lparam: LPARAM(0),
        reserved: std::ptr::null_mut(),
        scratch: [0; 80],
    };
    SendMessageW(
        tip,
        TTM_ADDTOOLW,
        Some(WPARAM(0)),
        Some(LPARAM(&mut info as *mut ToolInfoW as isize)),
    );
}

fn toast_position_value(index: i32) -> &'static str {
    match index {
        1 => "top_left",
        2 => "bottom_right",
        3 => "bottom_left",
        4 => "custom",
        _ => "top_right",
    }
}

/// Draw a sample toast with the values currently in the window - before Save -
/// so custom X/Y coordinates can be checked against a real overlay. The
/// filename in the sample is the user's own template, expanded with "now".
unsafe fn test_toast(form: &Form) {
    let x = text_of(form.c.toast_x)
        .trim()
        .parse()
        .unwrap_or(form.settings.toast_x);
    let y = text_of(form.c.toast_y)
        .trim()
        .parse()
        .unwrap_or(form.settings.toast_y);
    let template = text_of(form.c.filename);
    let detail = preview_filename(&template);
    crate::toaster::show(
        form.tray,
        "Clip saved",
        &detail,
        check_state(form.c.toast_sound),
        toast_position_value(combo_index(form.c.toast_position)),
        x,
        y,
    );
}

/// Hand the repository URL to the shell. The app itself stays offline: this
/// only runs when the user clicks the link.
unsafe fn open_repo(owner: HWND) {
    let url = wide(REPO_URL);
    let _ = ShellExecuteW(
        Some(owner),
        w!("open"),
        PCWSTR(url.as_ptr()),
        PCWSTR::null(),
        PCWSTR::null(),
        SW_SHOWNORMAL,
    );
}

// ---------------------------------------------------------------------------
// Hotkey capture / window procedure
// ---------------------------------------------------------------------------

unsafe extern "system" fn hotkey_edit_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) {
        let vk = wparam.0 as u32;
        // Modifier keys are only part of a chord; wait for the non-modifier
        // key before updating the field.
        if matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C) {
            return LRESULT(0);
        }
        if vk == 0x0D || vk == 0x1B {
            // Preserve Enter = Save and Escape = Cancel dialog behavior.
        } else if let Some(key) = hotkey_key_name(vk) {
            let mut parts = Vec::with_capacity(4);
            if key_down(0x11) {
                parts.push("Ctrl");
            }
            if key_down(0x12) {
                parts.push("Alt");
            }
            if key_down(0x10) {
                parts.push("Shift");
            }
            if key_down(0x5B) || key_down(0x5C) {
                parts.push("Win");
            }
            parts.push(&key);
            let candidate = parts.join("+");
            if let Some(hotkey) = Hotkey::parse(&candidate) {
                let text = wide(&hotkey.pretty());
                let _ = SetWindowTextW(hwnd, PCWSTR(text.as_ptr()));
            }
            return LRESULT(0);
        } else {
            // Ignore unsupported keys rather than letting the edit control
            // insert arbitrary text into the binding.
            return LRESULT(0);
        }
    }

    if matches!(msg, WM_CHAR | WM_SYSCHAR) {
        return LRESULT(0);
    }
    if matches!(msg, WM_KEYUP | WM_SYSKEYUP)
        && matches!(wparam.0 as u32, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C)
    {
        return LRESULT(0);
    }

    let old_proc = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if old_proc == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    CallWindowProcW(
        Some(std::mem::transmute(old_proc)),
        hwnd,
        msg,
        wparam,
        lparam,
    )
}

fn key_down(vk: i32) -> bool {
    unsafe { GetKeyState(vk) as u16 & 0x8000 != 0 }
}

fn hotkey_key_name(vk: u32) -> Option<String> {
    if (0x41..=0x5A).contains(&vk) || (0x30..=0x39).contains(&vk) {
        return char::from_u32(vk).map(|key| key.to_string());
    }
    if (0x70..=0x87).contains(&vk) {
        return Some(format!("F{}", vk - 0x6F));
    }
    let name = match vk {
        0x09 => "Tab",
        0x13 => "Pause",
        0x20 => "Space",
        0x2C => "PrintScreen",
        0x2D => "Insert",
        0x2E => "Delete",
        0x21 => "PageUp",
        0x22 => "PageDown",
        0x23 => "End",
        0x24 => "Home",
        0xBD => "-",
        0xBB => "=",
        0xC0 => "`",
        _ => return None,
    };
    Some(name.to_string())
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = lparam.0 as *const CREATESTRUCTW;
        if !cs.is_null() {
            let form = (*cs).lpCreateParams as *mut Form;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, form as isize);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Form;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let form = &mut *ptr;

    match msg {
        WM_CREATE => {
            build(form, hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            match id {
                ID_SAVE => {
                    match collect(form) {
                        Ok(settings) => {
                            (*form.app).apply_settings(settings);
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(message) => {
                            let text = wide(&message);
                            MessageBoxW(
                                Some(hwnd),
                                PCWSTR(text.as_ptr()),
                                w!("Check these settings"),
                                MB_OK | MB_ICONWARNING,
                            );
                        }
                    }
                    LRESULT(0)
                }
                ID_CANCEL => {
                    let _ = DestroyWindow(hwnd);
                    LRESULT(0)
                }
                ID_BROWSE => {
                    browse(form);
                    LRESULT(0)
                }
                ID_FILENAME_DEFAULT => {
                    set_text(form.c.filename, DEFAULT_FILENAME);
                    LRESULT(0)
                }
                ID_TOAST_TEST => {
                    test_toast(form);
                    LRESULT(0)
                }
                ID_GITHUB => {
                    open_repo(hwnd);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
        WM_CTLCOLORSTATIC => {
            // Labels on a plain window otherwise paint on a white background.
            let hdc = HDC(wparam.0 as *mut c_void);
            SetBkMode(hdc, TRANSPARENT);
            // 0x00BBGGRR: the repository link reads as a link, everything else
            // keeps the default text colour.
            let color = if lparam.0 as *mut c_void == form.c.link.0 {
                COLORREF(0x00d4_6f1a)
            } else {
                COLORREF(0)
            };
            SetTextColor(hdc, color);
            LRESULT(COLOR_BTNFACE.0 as isize + 1)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let tray = form.tray;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            let _ = PostMessageW(Some(tray), WM_APP_SETTINGS_CLOSED, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn browse(form: &Form) {
    let mut display = [0u16; 260];
    let info = BROWSEINFOW {
        hwndOwner: form.hwnd,
        pszDisplayName: PWSTR(display.as_mut_ptr()),
        lpszTitle: w!("Choose where clips are saved"),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
        ..Default::default()
    };
    let pidl = SHBrowseForFolderW(&info);
    if pidl.is_null() {
        return;
    }
    let mut path = [0u16; 260];
    if SHGetPathFromIDListW(pidl, &mut path).as_bool() {
        let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        let text = String::from_utf16_lossy(&path[..end]);
        set_text(form.c.out, &text);
    }
    CoTaskMemFree(Some(pidl as *const c_void));
}
