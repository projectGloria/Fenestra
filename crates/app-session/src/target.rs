//! Resolve a share [`Target`] to a capture source and the adapter that
//! composes it.

use core_capture::{gpu, picker, CaptureSource};
use fenestra_ipc::Target;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};

#[derive(Clone, Debug)]
pub struct Resolved {
    pub source: CaptureSource,
    pub label: String,
    pub adapter_luid: i64,
    pub adapter_name: String,
    pub pid: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Choice {
    pub label: String,
    pub target: Target,
}

pub fn monitors() -> Vec<(HMONITOR, RECT)> {
    unsafe extern "system" fn cb(m: HMONITOR, _: HDC, rc: *mut RECT, lp: LPARAM) -> windows::core::BOOL {
        (*(lp.0 as *mut Vec<(HMONITOR, RECT)>)).push((m, *rc));
        true.into()
    }
    let mut v: Vec<(HMONITOR, RECT)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

/// Picker entries: every display, then every eligible window not owned by
/// this process.
pub fn choices() -> Vec<Choice> {
    let me = std::process::id();
    let mut v: Vec<Choice> = monitors()
        .iter()
        .enumerate()
        .map(|(i, (_, r))| Choice {
            label: format!("Entire display {} \u{2014} {}\u{00d7}{}", i + 1, r.right - r.left, r.bottom - r.top),
            target: Target::Monitor { index: Some(i as u32) },
        })
        .collect();
    v.extend(picker::windows().into_iter().filter(|w| w.pid != me).map(|w| Choice { label: w.title, target: Target::Window { hwnd: w.hwnd.0 as u64 } }));
    v
}

pub fn resolve(t: &Target) -> Result<Resolved, String> {
    let (source, label) = match t {
        Target::Pick => return Err("no target picked".into()),
        Target::Monitor { index: None } => (CaptureSource::primary_monitor(), "primary display".to_string()),
        Target::Monitor { index: Some(i) } => {
            let m = monitors();
            let (h, _) = m.get(*i as usize).ok_or_else(|| format!("display {} not found", i + 1))?;
            (CaptureSource::Monitor(*h), format!("display {}", i + 1))
        }
        Target::Window { hwnd } => {
            let h = HWND(*hwnd as usize as *mut _);
            if !unsafe { IsWindow(Some(h)) }.as_bool() {
                return Err("that window no longer exists".into());
            }
            let title = picker::windows().into_iter().find(|w| w.hwnd == h).map(|w| w.title).unwrap_or_else(|| "window".into());
            (CaptureSource::Window(h), title)
        }
        Target::Title { contains } => {
            let w = picker::windows()
                .into_iter()
                .find(|w| w.pid != std::process::id() && w.title.contains(contains.as_str()))
                .ok_or_else(|| format!("no window titled like \"{contains}\""))?;
            (CaptureSource::Window(w.hwnd), w.title)
        }
    };
    let (monitor, pid) = match source {
        CaptureSource::Monitor(m) => (m, None),
        CaptureSource::Window(h) => {
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
            (unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) }, (pid != 0).then_some(pid))
        }
    };
    let adapter = match gpu::adapter_for_monitor(monitor).map_err(|e| e.to_string())? {
        Some(a) => a,
        None => gpu::adapters().map_err(|e| e.to_string())?.into_iter().next().ok_or("no hardware GPU adapter")?,
    };
    Ok(Resolved { source, label, adapter_luid: adapter.luid, adapter_name: adapter.name, pid })
}
