//! `fenestra.exe`: the launcher (spec §3.E).
//!
//! Pure Win32 with a blocking `GetMessageW` loop: tray icon, a small frameless
//! window (preset, Share, Watch, last room link), settings and the host token.
//! It never loads D3D11, Media Foundation, WASAPI or str0m, and never changes
//! the timer resolution. Each Share or Watch runs in a `fenestra-session.exe`
//! child (IPC: `docs/IPC.md`); while no child runs the launcher has one thread,
//! no timers and no wakeups.
//!
//! Command line (development / verification):
//!   --signal <url>     signaling endpoint override (session only, not saved)
//!   --viewer <url>     web viewer base URL override
//!   --target <spec>    share target: pick | primary | monitor:<n> | hwnd:<hex> | title:<text>
//!   --settings <path>  settings file (default %APPDATA%\Fenestra\settings.json)
//!   --child-log <path> send the child's stderr to a file (default: discarded)
//!   --hidden           start in the tray only

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod settings;

use std::cell::{Cell, RefCell};
use std::io::BufReader;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::thread::JoinHandle;

use fenestra_ipc::{self as ipc, EndReason, Mode, PresetId, Start, Target, ToChild, ToLauncher};
use settings::Settings;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

// ---- Command ids. The verification harness posts these as WM_COMMAND to the
// window of class "FenestraLauncher" (docs/IPC.md, "Test hooks").
const ID_SHARE: u16 = 101;
const ID_WATCH: u16 = 102;
const ID_STOP: u16 = 103;
const ID_QUIT: u16 = 104;
const ID_COPY: u16 = 105;
const ID_OPEN: u16 = 106;
const ID_LAN: u16 = 110;
const ID_WAN: u16 = 111;
/// Test hook (no control): forward `ice-restart` to the session child.
const ID_ICE_RESTART: u16 = 112;
const ID_EDIT: u16 = 120;
const ID_STATUS: u16 = 130;
const ID_LINK: u16 = 131;

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_IPC: u32 = WM_APP + 2;
const WM_APP_EXITED: u32 = WM_APP + 3;
const TIMER_FORCE_STOP: usize = 1;
const STOP_GRACE_MS: u32 = 5000;

const SS_NOPREFIX: u32 = 0x80;
const SS_ENDELLIPSIS: u32 = 0x4000;
const CAPTION: i32 = 32;
const BG: COLORREF = COLORREF(0x00f3f3f3);
const FG: COLORREF = COLORREF(0x001a1a1a);
const MUTED: COLORREF = COLORREF(0x00606060);

struct Session {
    stdin: Option<ChildStdin>,
    job: HANDLE,
    reader: Option<JoinHandle<()>>,
    mode: Mode,
    ended: Option<(EndReason, String)>,
    stopping: bool,
}

struct Ui {
    hwnd: HWND,
    edit: HWND,
    lan: HWND,
    wan: HWND,
    status: HWND,
    link: HWND,
    copy: HWND,
    share: HWND,
    watch: HWND,
    _font: HFONT,
    caption_font: HFONT,
    scale: f32,
}

struct App {
    settings: Settings,
    settings_path: PathBuf,
    signal_override: Option<String>,
    viewer_override: Option<String>,
    target: Target,
    child_log: Option<PathBuf>,
    session: Option<Session>,
    quitting: bool,
    ui: Option<Ui>,
    taskbar_created: u32,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static BG_BRUSH: Cell<HBRUSH> = const { Cell::new(HBRUSH(std::ptr::null_mut())) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn arg(args: &[String], key: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == key).map(|w| w[1].clone())
}

fn parse_target(s: &str) -> Target {
    let (k, v) = s.split_once(':').unwrap_or((s, ""));
    match k {
        "primary" => Target::Monitor { index: None },
        "monitor" => Target::Monitor { index: v.parse().ok() },
        "hwnd" => Target::Window { hwnd: u64::from_str_radix(v.trim_start_matches("0x"), 16).unwrap_or(0) },
        "title" => Target::Title { contains: v.to_string() },
        _ => Target::Pick,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let settings_path = arg(&args, "--settings").map(PathBuf::from).unwrap_or_else(Settings::default_path);
    let settings = Settings::load(&settings_path);
    settings.save(&settings_path);
    let app = App {
        settings,
        settings_path,
        signal_override: arg(&args, "--signal"),
        viewer_override: arg(&args, "--viewer"),
        target: arg(&args, "--target").map(|t| parse_target(&t)).unwrap_or(Target::Pick),
        child_log: arg(&args, "--child-log").map(PathBuf::from),
        session: None,
        quitting: false,
        ui: None,
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
    };
    APP.with(|a| *a.borrow_mut() = Some(app));

    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        BG_BRUSH.with(|b| b.set(CreateSolidBrush(BG)));
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            hbrBackground: BG_BRUSH.with(|b| b.get()),
            lpszClassName: w!("FenestraLauncher"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let scale = GetDpiForSystem() as f32 / 96.0;
        let s = |v: i32| (v as f32 * scale).round() as i32;
        let (w_, h_) = (s(360), s(300));
        let sx = GetSystemMetrics(SM_CXSCREEN);
        let sy = GetSystemMetrics(SM_CYSCREEN);
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            w!("FenestraLauncher"),
            w!("Fenestra"),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN,
            (sx - w_) / 2,
            (sy - h_) / 2,
            w_,
            h_,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("CreateWindowExW");
        let pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, 4);
        build_ui(hwnd, hinst, scale);
        tray(hwnd, NIM_ADD, "Fenestra");
        if !args.iter().any(|a| a == "--hidden") {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        refresh();

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        tray(hwnd, NIM_DELETE, "");
    }
}

unsafe fn build_ui(hwnd: HWND, hinst: HINSTANCE, scale: f32) {
    let s = |v: i32| (v as f32 * scale).round() as i32;
    let font = CreateFontW(-s(14), 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
    let caption_font = CreateFontW(-s(14), 0, 0, 0, FW_SEMIBOLD.0 as i32, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
    let mk = |class: PCWSTR, text: &str, style: u32, ex: WINDOW_EX_STYLE, x: i32, y: i32, w_: i32, h_: i32, id: u16| -> HWND {
        let t = wide(text);
        let c = CreateWindowExW(ex, class, PCWSTR(t.as_ptr()), WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style), s(x), s(y), s(w_), s(h_), Some(hwnd), Some(HMENU(id as usize as *mut _)), Some(hinst), None).unwrap_or_default();
        SendMessageW(c, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        c
    };
    let btn = BS_PUSHBUTTON as u32 | WS_TABSTOP.0;
    mk(w!("STATIC"), "Quality", 0, WINDOW_EX_STYLE(0), 16, 52, 60, 20, 0);
    let lan = mk(w!("BUTTON"), "LAN 1080p60", BS_AUTORADIOBUTTON as u32 | WS_GROUP.0 | WS_TABSTOP.0, WINDOW_EX_STYLE(0), 84, 50, 120, 24, ID_LAN);
    let wan = mk(w!("BUTTON"), "WAN 720p60", BS_AUTORADIOBUTTON as u32, WINDOW_EX_STYLE(0), 212, 50, 120, 24, ID_WAN);
    let share = mk(w!("BUTTON"), "Share a screen or window\u{2026}", btn | BS_DEFPUSHBUTTON as u32, WINDOW_EX_STYLE(0), 16, 86, 328, 34, ID_SHARE);
    let edit = mk(w!("EDIT"), "", ES_AUTOHSCROLL as u32 | WS_TABSTOP.0, WS_EX_CLIENTEDGE, 16, 136, 212, 30, ID_EDIT);
    let watch = mk(w!("BUTTON"), "Watch", btn, WINDOW_EX_STYLE(0), 236, 136, 108, 30, ID_WATCH);
    let status = mk(w!("STATIC"), "", SS_NOPREFIX, WINDOW_EX_STYLE(0), 16, 182, 328, 40, ID_STATUS);
    let link = mk(w!("STATIC"), "", SS_NOPREFIX | SS_ENDELLIPSIS, WINDOW_EX_STYLE(0), 16, 238, 230, 40, ID_LINK);
    let copy = mk(w!("BUTTON"), "Copy link", btn, WINDOW_EX_STYLE(0), 254, 240, 90, 30, ID_COPY);
    let cue = wide("Room code or link");
    SendMessageW(edit, 0x1501 /* EM_SETCUEBANNER */, Some(WPARAM(1)), Some(LPARAM(cue.as_ptr() as isize)));
    with_app(|a| {
        a.ui = Some(Ui { hwnd, edit, lan, wan, status, link, copy, share, watch, _font: font, caption_font, scale });
    });
}

/// Sync the controls with the app state. Never called while APP is borrowed.
fn refresh() {
    let Some((ui, preset, room, running, link)) = with_app(|a| {
        let ui = a.ui.as_ref().map(|u| (u.hwnd, u.lan, u.wan, u.link, u.copy, u.share, u.watch, u.edit));
        let link = a.settings.room_code.as_ref().map(|c| format!("{}{}", a.viewer_url(), c));
        (ui, a.settings.preset, a.settings.room_code.clone(), a.session.is_some(), link)
    }) else {
        return;
    };
    let Some((hwnd, lan, wan, link_h, copy, share, watch, edit)) = ui else { return };
    unsafe {
        SendMessageW(lan, BM_SETCHECK, Some(WPARAM((preset == PresetId::Lan) as usize)), None);
        SendMessageW(wan, BM_SETCHECK, Some(WPARAM((preset == PresetId::Wan) as usize)), None);
        let text = match (&room, &link) {
            (Some(c), Some(l)) => format!("Your room: {c}\n{l}"),
            _ => String::new(),
        };
        let t = wide(&text);
        let _ = SetWindowTextW(link_h, PCWSTR(t.as_ptr()));
        let _ = ShowWindow(copy, if room.is_some() { SW_SHOW } else { SW_HIDE });
        for h in [share, watch, edit, lan, wan] {
            let _ = EnableWindow(h, !running);
        }
        let tip = match (running, &room) {
            (true, Some(c)) => format!("Fenestra \u{2014} session running (room {c})"),
            (true, None) => "Fenestra \u{2014} session running".to_string(),
            _ => "Fenestra".to_string(),
        };
        tray(hwnd, NIM_MODIFY, &tip);
    }
}

fn set_status(text: &str) {
    if let Some(Some(h)) = with_app(|a| a.ui.as_ref().map(|u| u.status)) {
        let t = wide(text);
        unsafe {
            let _ = SetWindowTextW(h, PCWSTR(t.as_ptr()));
        }
    }
}

unsafe fn tray(hwnd: HWND, op: NOTIFY_ICON_MESSAGE, tip: &str) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        ..Default::default()
    };
    for (d, s) in nid.szTip.iter_mut().zip(tip.encode_utf16().take(127)) {
        *d = s;
    }
    let _ = Shell_NotifyIconW(op, &nid);
}

impl App {
    fn signaling_url(&self) -> String {
        self.signal_override.clone().unwrap_or_else(|| self.settings.signaling_url.clone())
    }
    fn viewer_url(&self) -> String {
        self.viewer_override.clone().unwrap_or_else(|| self.settings.viewer_url.clone())
    }

    fn spawn(&mut self, hwnd: HWND, mode: Mode, room: Option<String>) -> Result<(), String> {
        if self.session.is_some() {
            return Err("a session is already running".into());
        }
        let (room_code, host_token, peer_id, target) = match mode {
            Mode::Share => {
                let token = self.settings.host_token();
                let room = if token.is_some() { self.settings.room_code.clone() } else { None };
                (room, token, self.settings.peer_id.clone(), Some(self.target.clone()))
            }
            Mode::Watch => (room, None, format!("v-{}", settings::random_hex(8)), None),
        };
        let start = Start {
            v: ipc::VERSION,
            mode,
            signaling_url: self.signaling_url(),
            viewer_url: self.viewer_url(),
            peer_id,
            preset: self.settings.preset,
            room_code,
            host_token,
            target,
        };
        let exe = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("fenestra-session.exe");
        let stderr = match &self.child_log {
            Some(p) => std::fs::OpenOptions::new().create(true).append(true).open(p).map(Stdio::from).unwrap_or(Stdio::null()),
            None => Stdio::null(),
        };
        let mut child = Command::new(&exe).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr).spawn().map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
        // Kill-on-close job: the child never outlives the launcher.
        let job = unsafe {
            let job = CreateJobObjectW(None, None).map_err(|e| e.to_string())?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let _ = SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const _, std::mem::size_of_val(&info) as u32);
            let _ = AssignProcessToJobObject(job, HANDLE(child.as_raw_handle()));
            job
        };
        let mut stdin = child.stdin.take();
        if let Some(w) = stdin.as_mut() {
            ipc::write_line(w, &ToChild::Start(start)).map_err(|e| e.to_string())?;
        }
        let stdout = child.stdout.take().ok_or("no child stdout")?;
        let raw = hwnd.0 as isize;
        let reader = std::thread::Builder::new()
            .name("fenestra-ipc".into())
            .spawn(move || {
                let hwnd = HWND(raw as *mut _);
                let mut r = BufReader::new(stdout);
                let mut ended = false;
                while let Ok(Some(m)) = ipc::read_line::<ToLauncher>(&mut r) {
                    ended |= matches!(m, ToLauncher::Ended { .. });
                    let p = Box::into_raw(Box::new(m));
                    if unsafe { PostMessageW(Some(hwnd), WM_APP_IPC, WPARAM(0), LPARAM(p as isize)) }.is_err() {
                        drop(unsafe { Box::from_raw(p) });
                    }
                }
                let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
                let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_EXITED, WPARAM(code as u32 as usize), LPARAM(ended as isize)) };
            })
            .map_err(|e| e.to_string())?;
        self.session = Some(Session { stdin, job, reader: Some(reader), mode, ended: None, stopping: false });
        Ok(())
    }

    /// Ask the child to stop; force-kill after a grace period.
    fn stop(&mut self, hwnd: HWND) {
        if let Some(s) = self.session.as_mut() {
            if !s.stopping {
                s.stopping = true;
                if let Some(w) = s.stdin.as_mut() {
                    let _ = ipc::write_line(w, &ToChild::Stop);
                }
                unsafe { SetTimer(Some(hwnd), TIMER_FORCE_STOP, STOP_GRACE_MS, None) };
            }
        }
    }
}

fn on_command(hwnd: HWND, id: u16) {
    match id {
        ID_SHARE | ID_WATCH => {
            let room = if id == ID_WATCH {
                let edit = with_app(|a| a.ui.as_ref().map(|u| u.edit)).flatten();
                let mut buf = [0u16; 256];
                let n = edit.map(|e| unsafe { GetWindowTextW(e, &mut buf) }).unwrap_or(0);
                let text = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
                let code = text.trim().rsplit(['#', '/']).next().unwrap_or("").to_ascii_lowercase();
                if code.len() != 6 || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
                    set_status("Enter a 6-character room code or a share link.");
                    return;
                }
                Some(code)
            } else {
                None
            };
            let mode = if id == ID_SHARE { Mode::Share } else { Mode::Watch };
            match with_app(|a| a.spawn(hwnd, mode, room)) {
                Some(Ok(())) => {
                    set_status(if mode == Mode::Share { "Session running." } else { "Watching." });
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                }
                Some(Err(e)) => set_status(&e),
                None => {}
            }
            refresh();
        }
        ID_STOP => {
            with_app(|a| a.stop(hwnd));
        }
        ID_ICE_RESTART => {
            with_app(|a| {
                if let Some(w) = a.session.as_mut().and_then(|s| s.stdin.as_mut()) {
                    let _ = ipc::write_line(w, &ToChild::IceRestart);
                }
            });
        }
        ID_QUIT => {
            let running = with_app(|a| {
                a.quitting = true;
                a.stop(hwnd);
                a.session.is_some()
            })
            .unwrap_or(false);
            if !running {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
        ID_COPY => {
            if let Some(Some(link)) = with_app(|a| a.settings.room_code.as_ref().map(|c| format!("{}{}", a.viewer_url(), c))) {
                copy_text(hwnd, &link);
                set_status("Link copied.");
            }
        }
        ID_OPEN => unsafe {
            let running = with_app(|a| a.session.is_some()).unwrap_or(false);
            if !running {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
        },
        ID_LAN | ID_WAN => {
            with_app(|a| {
                a.settings.preset = if id == ID_LAN { PresetId::Lan } else { PresetId::Wan };
                a.settings.save(&a.settings_path);
            });
        }
        _ => {}
    }
}

fn on_ipc(msg: ToLauncher) {
    match msg {
        ToLauncher::Room { room_code, host_token, .. } => {
            with_app(|a| {
                a.settings.set_room(&room_code, &host_token);
                a.settings.save(&a.settings_path);
            });
            refresh();
        }
        ToLauncher::Ended { reason, message } => {
            with_app(|a| {
                if let Some(s) = a.session.as_mut() {
                    s.ended = Some((reason, message));
                }
            });
        }
        ToLauncher::Viewers { count } => {
            if let Some(Some((hwnd, room))) = with_app(|a| a.ui.as_ref().map(|u| (u.hwnd, a.settings.room_code.clone()))) {
                let tip = format!("Fenestra \u{2014} room {} \u{2014} {count} viewer{}", room.unwrap_or_default(), if count == 1 { "" } else { "s" });
                unsafe { tray(hwnd, NIM_MODIFY, &tip) };
            }
        }
        ToLauncher::Hello { .. } | ToLauncher::Status { .. } => {}
    }
}

fn on_exited(hwnd: HWND, code: i32, graceful: bool) {
    let Some(Some(mut s)) = with_app(|a| a.session.take()) else { return };
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_FORCE_STOP);
        drop(s.stdin.take());
        if let Some(t) = s.reader.take() {
            let _ = t.join();
        }
        let _ = CloseHandle(s.job);
    }
    let text = match (&s.ended, graceful) {
        (Some((EndReason::Stopped, _)), true) => "Session ended.".to_string(),
        (Some((EndReason::SourceClosed, _)), true) => "Session ended: the shared window closed.".to_string(),
        (Some((EndReason::Kicked, m)), true) => format!("You were removed by the host{}", if m.is_empty() { ".".into() } else { format!(": {m}") }),
        (Some((EndReason::Error, m)), true) => format!("Session ended: {m}"),
        _ => format!("Session ended unexpectedly (exit code {code})."),
    };
    let _ = s.mode;
    set_status(&text);
    refresh();
    if with_app(|a| a.quitting).unwrap_or(false) {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return;
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn copy_text(hwnd: HWND, text: &str) {
    let w = wide(text);
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                let _ = GlobalUnlock(h);
                let _ = SetClipboardData(13 /* CF_UNICODETEXT */, Some(HANDLE(h.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

fn tray_menu(hwnd: HWND) {
    let running = with_app(|a| a.session.is_some()).unwrap_or(false);
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        if running {
            let _ = AppendMenuW(m, MF_STRING, ID_STOP as usize, w!("Stop session"));
        } else {
            let _ = AppendMenuW(m, MF_STRING, ID_OPEN as usize, w!("Open Fenestra"));
            let _ = AppendMenuW(m, MF_STRING, ID_SHARE as usize, w!("Share\u{2026}"));
        }
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(m, MF_STRING, ID_QUIT as usize, w!("Quit"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(m);
    }
}

fn caption_buttons(hwnd: HWND, scale: f32) -> (RECT, RECT) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let b = (CAPTION as f32 * scale) as i32;
    let close = RECT { left: rc.right - b - 4, top: 0, right: rc.right, bottom: b };
    let min = RECT { left: close.left - b, top: 0, right: close.left, bottom: b };
    (min, close)
}

fn in_rect(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let Some(Some((scale, cf))) = with_app(|a| a.ui.as_ref().map(|u| (u.scale, u.caption_font))) else {
        let _ = EndPaint(hwnd, &ps);
        return;
    };
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    FillRect(hdc, &rc, BG_BRUSH.with(|b| b.get()));
    let border = CreateSolidBrush(COLORREF(0x00c8c8c8));
    FrameRect(hdc, &rc, border);
    let _ = DeleteObject(border.into());
    SetBkMode(hdc, TRANSPARENT);
    let old = SelectObject(hdc, cf.into());
    SetTextColor(hdc, FG);
    let cap = (CAPTION as f32 * scale) as i32;
    let mut t = wide("Fenestra");
    let mut r = RECT { left: (16.0 * scale) as i32, top: 0, right: rc.right, bottom: cap };
    DrawTextW(hdc, &mut t[..8], &mut r, DT_SINGLELINE | DT_VCENTER | DT_LEFT);
    SetTextColor(hdc, MUTED);
    let (mut min, mut close) = caption_buttons(hwnd, scale);
    let mut g = wide("\u{2013}");
    DrawTextW(hdc, &mut g[..1], &mut min, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    let mut g = wide("\u{2715}");
    DrawTextW(hdc, &mut g[..1], &mut close, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
    SelectObject(hdc, old);
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let (x, y) = ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32);
            let mut pt = POINT { x, y };
            let _ = ScreenToClient(hwnd, &mut pt);
            let scale = with_app(|a| a.ui.as_ref().map(|u| u.scale)).flatten().unwrap_or(1.0);
            let (min, close) = caption_buttons(hwnd, scale);
            if pt.y < (CAPTION as f32 * scale) as i32 && !in_rect(&min, pt.x, pt.y) && !in_rect(&close, pt.x, pt.y) {
                return LRESULT(HTCAPTION as isize);
            }
            LRESULT(HTCLIENT as isize)
        }
        WM_LBUTTONUP => {
            let (x, y) = ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32);
            let scale = with_app(|a| a.ui.as_ref().map(|u| u.scale)).flatten().unwrap_or(1.0);
            let (min, close) = caption_buttons(hwnd, scale);
            if in_rect(&close, x, y) {
                let _ = ShowWindow(hwnd, SW_HIDE); // close = back to the tray
            } else if in_rect(&min, x, y) {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wp.0 as *mut _);
            SetBkColor(hdc, BG);
            SetTextColor(hdc, FG);
            LRESULT(BG_BRUSH.with(|b| b.get()).0 as isize)
        }
        WM_COMMAND => {
            on_command(hwnd, (wp.0 & 0xffff) as u16);
            LRESULT(0)
        }
        WM_APP_TRAY => {
            match (lp.0 & 0xffff) as u32 {
                WM_LBUTTONUP => on_command(hwnd, ID_OPEN),
                WM_RBUTTONUP | WM_CONTEXTMENU => tray_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_IPC => {
            let m = Box::from_raw(lp.0 as *mut ToLauncher);
            on_ipc(*m);
            LRESULT(0)
        }
        WM_APP_EXITED => {
            on_exited(hwnd, wp.0 as u32 as i32, lp.0 != 0);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_FORCE_STOP => {
            let _ = KillTimer(Some(hwnd), TIMER_FORCE_STOP);
            if let Some(Some(job)) = with_app(|a| a.session.as_ref().map(|s| s.job)) {
                let _ = TerminateJobObject(job, 1);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            on_command(hwnd, ID_QUIT);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => {
            if msg != 0 && Some(msg) == with_app(|a| a.taskbar_created) {
                tray(hwnd, NIM_ADD, "Fenestra");
                refresh();
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}
