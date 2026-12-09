//! The session window: frameless (spec §2.C), GDI-drawn, no OS scrollbars.
//!
//! Share: window picker (when no target was given), then room code / link,
//! live viewer list with one-click Kick, and Stop. Watch: room status.
//!
//! The engine thread mutates [`View`] through [`update`]; the UI thread
//! repaints on `WM_APP_REFRESH`. Clicks become [`UiCmd`]s for the engine.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use fenestra_ipc::{Mode, Target};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::target::Choice;

pub enum UiCmd {
    Stop,
    Pick(Target),
    Kick(String),
    ToggleAudioMode,
    ToggleMute,
}

#[derive(Default)]
pub struct View {
    pub mode: Option<Mode>,
    pub status: String,
    pub detail: String,
    pub audio_label: String,
    pub muted: bool,
    pub live_video: bool,
    pub room: Option<String>,
    pub share_url: Option<String>,
    pub viewers: Vec<String>,
    /// Per-viewer note shown after the id (e.g. "needs Chrome or Edge").
    pub notes: std::collections::HashMap<String, String>,
    pub max_viewers: usize,
    pub picker: Option<Vec<Choice>>,
    scroll: usize,
    hover: Option<usize>,
    hits: Vec<(RECT, Hit)>,
}

#[derive(Clone)]
enum Hit {
    Close,
    Minimize,
    Stop,
    Copy,
    ToggleAudio,
    ToggleMute,
    Kick(String),
    Pick(usize),
}

const WM_APP_REFRESH: u32 = WM_APP + 10;
const WM_APP_QUIT: u32 = WM_APP + 11;
const CAPTION: i32 = 36;
const PICK_ROWS: usize = 12;

static VIEW: Mutex<Option<View>> = Mutex::new(None);
static HWND_UI: AtomicIsize = AtomicIsize::new(0);
static HWND_VIDEO: AtomicIsize = AtomicIsize::new(0);
type Sink = Box<dyn Fn(UiCmd) + Send + Sync>;
static TX: OnceLock<Sink> = OnceLock::new();
static QUIT: AtomicBool = AtomicBool::new(false);

fn hwnd() -> Option<HWND> {
    match HWND_UI.load(Ordering::Acquire) {
        0 => None,
        h => Some(HWND(h as *mut _)),
    }
}

pub fn video_hwnd() -> Option<HWND> {
    match HWND_VIDEO.load(Ordering::Acquire) {
        0 => None,
        h => Some(HWND(h as *mut _)),
    }
}

pub fn video_size() -> (u32, u32) {
    let Some(vh) = video_hwnd() else { return (1280, 720) };
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(vh, &mut rc);
    }
    ((rc.right - rc.left).max(2) as u32, (rc.bottom - rc.top).max(2) as u32)
}

/// Mutate the view from any thread and schedule a repaint.
pub fn update(f: impl FnOnce(&mut View)) {
    if let Some(v) = VIEW.lock().unwrap().as_mut() {
        f(v);
    }
    if let Some(h) = hwnd() {
        unsafe {
            let _ = PostMessageW(Some(h), WM_APP_REFRESH, WPARAM(0), LPARAM(0));
        }
    }
}

/// Close the window (ends [`run`]).
pub fn quit() {
    QUIT.store(true, Ordering::Release);
    if let Some(h) = hwnd() {
        unsafe {
            let _ = PostMessageW(Some(h), WM_APP_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn send(c: UiCmd) {
    if let Some(tx) = TX.get() {
        tx(c);
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Create the window and pump messages until [`quit`].
pub fn run(mode: Mode, sink: impl Fn(UiCmd) + Send + Sync + 'static) {
    let _ = TX.set(Box::new(sink));
    *VIEW.lock().unwrap() = Some(View { mode: Some(mode), max_viewers: 5, ..Default::default() });
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            lpszClassName: w!("FenestraSession"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let title = wide(if mode == Mode::Share { "Fenestra \u{2014} Sharing" } else { "Fenestra \u{2014} Watching" });
        let style = if mode == Mode::Watch {
            WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_SYSMENU
        } else {
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU
        };
        let (init_w, init_h) = if mode == Mode::Watch { (1080, 640) } else { (440, 300) };
        let Ok(h) = CreateWindowExW(
            WS_EX_APPWINDOW,
            w!("FenestraSession"),
            PCWSTR(title.as_ptr()),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            init_w,
            init_h,
            None,
            None,
            Some(hinst),
            None,
        ) else {
            return;
        };
        HWND_UI.store(h.0 as isize, Ordering::Release);
        if mode == Mode::Watch {
            if let Ok(vh) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_CHILD,
                0,
                CAPTION,
                init_w,
                init_h - CAPTION,
                Some(h),
                None,
                Some(hinst),
                None,
            ) {
                HWND_VIDEO.store(vh.0 as isize, Ordering::Release);
            }
        }
        if QUIT.load(Ordering::Acquire) {
            let _ = DestroyWindow(h);
        }
        let pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, 4);
        // Never appear in our own (or anyone's) capture.
        let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
        relayout(h, true);
        let _ = ShowWindow(h, SW_SHOW);
        let _ = SetForegroundWindow(h);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        HWND_UI.store(0, Ordering::Release);
    }
}

fn scale(h: HWND) -> f32 {
    unsafe { GetDpiForWindow(h) as f32 / 96.0 }
}

/// Size the window for the current content; centre it on first layout.
unsafe fn relayout(h: HWND, center: bool) {
    let s = scale(h);
    let (w_, h_) = {
        let g = VIEW.lock().unwrap();
        let v = g.as_ref().unwrap();
        match (&v.picker, v.mode) {
            (Some(p), _) => (520, 84 + PICK_ROWS.min(p.len().max(1)) as i32 * 34 + 20),
            (None, Some(Mode::Share)) => (440, 236 + v.viewers.len().max(1) as i32 * 34 + 64),
            _ => (440, 180),
        }
    };
    let (w_, h_) = ((w_ as f32 * s) as i32, (h_ as f32 * s) as i32);
    let mut rc = RECT::default();
    let _ = GetWindowRect(h, &mut rc);
    if center {
        let mi = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mi, &mut info);
        let wa = info.rcWork;
        let _ = SetWindowPos(h, None, wa.left + (wa.right - wa.left - w_) / 2, wa.top + (wa.bottom - wa.top - h_) / 2, w_, h_, SWP_NOZORDER | SWP_NOACTIVATE);
    } else if rc.right - rc.left != w_ || rc.bottom - rc.top != h_ {
        let _ = SetWindowPos(h, None, 0, 0, w_, h_, SWP_NOZORDER | SWP_NOMOVE | SWP_NOACTIVATE);
    }
    let _ = InvalidateRect(Some(h), None, false);
}

fn rect(x: i32, y: i32, w_: i32, h_: i32, s: f32) -> RECT {
    let f = |v: i32| (v as f32 * s).round() as i32;
    RECT { left: f(x), top: f(y), right: f(x + w_), bottom: f(y + h_) }
}

struct Painter {
    hdc: HDC,
    s: f32,
    regular: HFONT,
    bold: HFONT,
    big: HFONT,
}

impl Painter {
    unsafe fn text(&self, t: &str, r: RECT, font: HFONT, color: u32, flags: DRAW_TEXT_FORMAT) {
        SelectObject(self.hdc, font.into());
        SetTextColor(self.hdc, COLORREF(color));
        let mut w = wide(t);
        let n = w.len() - 1;
        let mut r = r;
        DrawTextW(self.hdc, &mut w[..n], &mut r, flags | DT_NOPREFIX);
    }
    unsafe fn button(&self, label: &str, r: RECT, hover: bool, primary: bool) {
        let (fill, border, fg) = match (primary, hover) {
            (true, false) => (0x00c06000, 0x00c06000, 0x00ffffff),
            (true, true) => (0x00a85400, 0x00a85400, 0x00ffffff),
            (false, false) => (0x00fbfbfb, 0x00d0d0d0, 0x001a1a1a),
            (false, true) => (0x00f0f0f0, 0x00b0b0b0, 0x001a1a1a),
        };
        let b = CreateSolidBrush(COLORREF(fill));
        let p = CreatePen(PS_SOLID, 1, COLORREF(border));
        let ob = SelectObject(self.hdc, b.into());
        let op = SelectObject(self.hdc, p.into());
        let rr = (6.0 * self.s) as i32;
        let _ = RoundRect(self.hdc, r.left, r.top, r.right, r.bottom, rr, rr);
        SelectObject(self.hdc, ob);
        SelectObject(self.hdc, op);
        let _ = DeleteObject(b.into());
        let _ = DeleteObject(p.into());
        self.text(label, r, self.regular, fg, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    }
}

unsafe fn paint(h: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let wdc = BeginPaint(h, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(h, &mut rc);
    // Double-buffer to avoid flicker.
    let hdc = CreateCompatibleDC(Some(wdc));
    let bmp = CreateCompatibleBitmap(wdc, rc.right, rc.bottom);
    let obmp = SelectObject(hdc, bmp.into());
    let s = scale(h);
    let font = |px: i32, weight: i32| CreateFontW(-(px as f32 * s) as i32, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
    let p = Painter { hdc, s, regular: font(14, 400), bold: font(14, 600), big: font(22, 600) };
    let bg = CreateSolidBrush(COLORREF(0x00f3f3f3));
    FillRect(hdc, &rc, bg);
    let _ = DeleteObject(bg.into());
    let border = CreateSolidBrush(COLORREF(0x00c8c8c8));
    FrameRect(hdc, &rc, border);
    let _ = DeleteObject(border.into());
    SetBkMode(hdc, TRANSPARENT);

    let mut g = VIEW.lock().unwrap();
    let v = g.as_mut().unwrap();
    let mut hits: Vec<(RECT, Hit)> = Vec::new();
    let wl = (rc.right as f32 / s) as i32; // logical width
    let title = match v.mode {
        Some(Mode::Watch) => "Fenestra \u{2014} Watching",
        _ => "Fenestra \u{2014} Sharing",
    };
    p.text(title, rect(16, 0, wl - 200, CAPTION, s), p.bold, 0x1a1a1a, DT_SINGLELINE | DT_VCENTER);
    if v.mode == Some(Mode::Watch) {
        let mr = rect(wl - 180, 4, 80, CAPTION - 8, s);
        let idx = hits.len();
        p.button(if v.muted { "Unmute" } else { "Mute" }, mr, v.hover == Some(idx), false);
        hits.push((mr, Hit::ToggleMute));
    }
    let close = rect(wl - 46, 0, 46, CAPTION, s);
    let min = rect(wl - 92, 0, 46, CAPTION, s);
    hits.push((min, Hit::Minimize));
    hits.push((close, Hit::Close));
    p.text("\u{2013}", min, p.regular, 0x606060, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    p.text("\u{2715}", close, p.regular, 0x606060, DT_SINGLELINE | DT_VCENTER | DT_CENTER);

    if let Some(list) = &v.picker {
        p.text("Choose what to share", rect(16, 44, wl - 32, 28, s), p.bold, 0x1a1a1a, DT_SINGLELINE | DT_VCENTER);
        let first = v.scroll.min(list.len().saturating_sub(PICK_ROWS));
        for (row, (i, c)) in list.iter().enumerate().skip(first).take(PICK_ROWS).enumerate() {
            let r = rect(12, 80 + row as i32 * 34, wl - 24, 30, s);
            let idx = hits.len();
            if v.hover == Some(idx) {
                let b = CreateSolidBrush(COLORREF(0x00e6e6e6));
                FillRect(hdc, &r, b);
                let _ = DeleteObject(b.into());
            }
            let mut tr = r;
            tr.left += (10.0 * s) as i32;
            p.text(&c.label, tr, p.regular, 0x1a1a1a, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            hits.push((r, Hit::Pick(i)));
        }
        if list.len() > PICK_ROWS {
            let more = format!("{}\u{2013}{} of {} (scroll for more)", first + 1, first + PICK_ROWS, list.len());
            p.text(&more, rect(16, 80 + PICK_ROWS as i32 * 34, wl - 32, 20, s), p.regular, 0x808080, DT_SINGLELINE | DT_VCENTER);
        }
    } else {
        p.text(&v.status, rect(16, 46, wl - 32, 24, s), p.bold, 0x1a1a1a, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        p.text(&v.detail, rect(16, 70, wl - 32, 36, s), p.regular, 0x606060, DT_WORDBREAK | DT_END_ELLIPSIS);
        if v.mode == Some(Mode::Share) {
            p.text("Room", rect(16, 112, 80, 20, s), p.regular, 0x606060, DT_SINGLELINE | DT_VCENTER);
            p.text(v.room.as_deref().unwrap_or("\u{2026}"), rect(16, 132, 200, 34, s), p.big, 0x1a1a1a, DT_SINGLELINE | DT_VCENTER);
            if v.share_url.is_some() {
                let r = rect(wl - 126, 132, 110, 32, s);
                let idx = hits.len();
                p.button("Copy link", r, v.hover == Some(idx), false);
                hits.push((r, Hit::Copy));
                p.text(v.share_url.as_deref().unwrap_or(""), rect(16, 168, wl - 32, 20, s), p.regular, 0x808080, DT_SINGLELINE | DT_VCENTER | DT_PATH_ELLIPSIS);
            }
            let head = format!("Viewers ({}/{})", v.viewers.len(), v.max_viewers);
            p.text(&head, rect(16, 200, wl - 160, 24, s), p.bold, 0x1a1a1a, DT_SINGLELINE | DT_VCENTER);
            if !v.audio_label.is_empty() {
                let r = rect(wl - 140, 198, 124, 26, s);
                let idx = hits.len();
                p.button(&v.audio_label, r, v.hover == Some(idx), false);
                hits.push((r, Hit::ToggleAudio));
            }
            if v.viewers.is_empty() {
                p.text("No one is watching yet.", rect(16, 230, wl - 32, 30, s), p.regular, 0x808080, DT_SINGLELINE | DT_VCENTER);
            }
            for (i, id) in v.viewers.iter().enumerate() {
                let y = 230 + i as i32 * 34;
                let label = match v.notes.get(id) {
                    Some(n) => format!("{id} \u{00b7} {n}"),
                    None => id.clone(),
                };
                let color = if v.notes.contains_key(id) { 0x2020b0 } else { 0x1a1a1a };
                p.text(&label, rect(16, y, wl - 140, 30, s), p.regular, color, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                let r = rect(wl - 96, y, 80, 30, s);
                let idx = hits.len();
                p.button("Kick", r, v.hover == Some(idx), false);
                hits.push((r, Hit::Kick(id.clone())));
            }
        }
        let hl = (rc.bottom as f32 / s) as i32;
        let r = rect(16, hl - 52, wl - 32, 36, s);
        let idx = hits.len();
        let label = if v.mode == Some(Mode::Share) { "Stop sharing" } else { "Leave" };
        p.button(label, r, v.hover == Some(idx), true);
        hits.push((r, Hit::Stop));
    }
    v.hits = hits;
    drop(g);

    let _ = BitBlt(wdc, 0, 0, rc.right, rc.bottom, Some(hdc), 0, 0, SRCCOPY);
    SelectObject(hdc, obmp);
    let _ = DeleteObject(bmp.into());
    for f in [p.regular, p.bold, p.big] {
        let _ = DeleteObject(f.into());
    }
    let _ = DeleteDC(hdc);
    let _ = EndPaint(h, &ps);
}

fn hit_at(x: i32, y: i32) -> Option<(usize, Hit)> {
    let g = VIEW.lock().unwrap();
    g.as_ref()?.hits.iter().enumerate().find(|(_, (r, _))| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(i, (_, h))| (i, h.clone()))
}

fn copy_text(h: HWND, text: &str) {
    let w = wide(text);
    unsafe {
        if OpenClipboard(Some(h)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(m) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) {
            let p = GlobalLock(m) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                let _ = GlobalUnlock(m);
                let _ = SetClipboardData(13 /* CF_UNICODETEXT */, Some(HANDLE(m.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

fn xy(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32)
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(h);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => {
            let (x, y) = xy(lp);
            let mut pt = POINT { x, y };
            let _ = ScreenToClient(h, &mut pt);
            let s = scale(h);
            if pt.y < (CAPTION as f32 * s) as i32 && hit_at(pt.x, pt.y).is_none() {
                return LRESULT(HTCAPTION as isize);
            }
            LRESULT(HTCLIENT as isize)
        }
        WM_MOUSEMOVE => {
            let (x, y) = xy(lp);
            let hv = hit_at(x, y).map(|(i, _)| i);
            let changed = {
                let mut g = VIEW.lock().unwrap();
                let v = g.as_mut().unwrap();
                let c = v.hover != hv;
                v.hover = hv;
                c
            };
            if changed {
                let _ = InvalidateRect(Some(h), None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xffff) as i16 as i32;
            update(|v| {
                let n = v.picker.as_ref().map_or(0, |p| p.len());
                let max = n.saturating_sub(PICK_ROWS);
                v.scroll = if delta < 0 { (v.scroll + 3).min(max) } else { v.scroll.saturating_sub(3) };
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = xy(lp);
            match hit_at(x, y).map(|(_, h)| h) {
                Some(Hit::Close) | Some(Hit::Stop) => send(UiCmd::Stop),
                Some(Hit::ToggleAudio) => send(UiCmd::ToggleAudioMode),
                Some(Hit::ToggleMute) => send(UiCmd::ToggleMute),
                Some(Hit::Minimize) => {
                    let _ = ShowWindow(h, SW_MINIMIZE);
                }
                Some(Hit::Copy) => {
                    let url = VIEW.lock().unwrap().as_ref().and_then(|v| v.share_url.clone());
                    if let Some(u) = url {
                        copy_text(h, &u);
                        update(|v| v.detail = "Link copied to the clipboard.".into());
                    }
                }
                Some(Hit::Kick(id)) => send(UiCmd::Kick(id)),
                Some(Hit::Pick(i)) => {
                    let t = VIEW.lock().unwrap().as_mut().and_then(|v| v.picker.take().and_then(|p| p.get(i).map(|c| c.target.clone())));
                    if let Some(t) = t {
                        send(UiCmd::Pick(t));
                    }
                    relayout(h, false);
                }
                None => {}
            }
            LRESULT(0)
        }
        WM_APP_REFRESH => {
            if let Some(vh) = video_hwnd() {
                let live = VIEW.lock().unwrap().as_ref().is_some_and(|v| v.live_video);
                let mut rc = RECT::default();
                let _ = GetClientRect(h, &mut rc);
                let top = (CAPTION as f32 * scale(h)) as i32;
                let _ = SetWindowPos(vh, None, 1, top, (rc.right - 2).max(2), (rc.bottom - top - 1).max(2), SWP_NOZORDER | SWP_NOACTIVATE);
                let _ = ShowWindow(vh, if live { SW_SHOW } else { SW_HIDE });
            }
            relayout(h, false);
            LRESULT(0)
        }
        WM_SIZE => {
            if let Some(vh) = video_hwnd() {
                let mut rc = RECT::default();
                let _ = GetClientRect(h, &mut rc);
                let top = (CAPTION as f32 * scale(h)) as i32;
                let _ = SetWindowPos(vh, None, 1, top, (rc.right - 2).max(2), (rc.bottom - top - 1).max(2), SWP_NOZORDER | SWP_NOACTIVATE);
            }
            let _ = InvalidateRect(Some(h), None, false);
            LRESULT(0)
        }
        WM_APP_QUIT => {
            let _ = DestroyWindow(h);
            LRESULT(0)
        }
        WM_CLOSE => {
            send(UiCmd::Stop);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let r = &*(lp.0 as *const RECT);
            let _ = SetWindowPos(h, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            relayout(h, false);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}
