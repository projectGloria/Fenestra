//! Windows Graphics Capture probe: monitor + HWND capture items,
//! borderless support, and the BGRA/HDR surface policy.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::core::{factory, HSTRING, Interface, Result};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, HMONITOR, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct CaptureProbe {
    pub supported: bool,
    pub border_property_present: bool,
    pub borderless_access: String,
    pub border_disabled: Result<()>,
}

pub fn probe() -> CaptureProbe {
    let supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
    let border_property_present = ApiInformation::IsPropertyPresent(
        &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
        &HSTRING::from("IsBorderRequired"),
    )
    .unwrap_or(false);
    let borderless_access = match GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        .and_then(|op| op.get())
    {
        Ok(s) => match s.0 {
            0 => "DeniedBySystem".into(),
            1 => "NotDeclaredByApp".into(),
            2 => "DeniedByUser".into(),
            3 => "UserPromptRequired".into(),
            4 => "Allowed".into(),
            n => format!("status {n}"),
        },
        Err(e) => format!("unavailable ({})", e.message()),
    };
    CaptureProbe { supported, border_property_present, borderless_access, border_disabled: Ok(()) }
}

pub fn primary_monitor() -> HMONITOR {
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

pub fn item_for_monitor(mon: HMONITOR) -> Result<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe { interop.CreateForMonitor(mon) }
}

pub fn item_for_window(hwnd: HWND) -> Result<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe { interop.CreateForWindow(hwnd) }
}

/// The custom picker's enumeration rule (spec §2.C): visible, titled,
/// top-level, non-tool, non-cloaked windows with a non-empty client area.
pub fn enumerate_windows() -> Vec<(HWND, String)> {
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let out = &mut *(lparam.0 as *mut Vec<(HWND, String)>);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true.into();
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 || !GetWindow(hwnd, GW_OWNER).unwrap_or_default().is_invalid() {
            return true.into();
        }
        let mut cloaked = 0u32;
        let _ = windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            4,
        );
        if cloaked != 0 {
            return true.into();
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        if rc.right - rc.left < 32 || rc.bottom - rc.top < 32 {
            return true.into();
        }
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, &mut buf);
        if n > 0 {
            out.push((hwnd, String::from_utf16_lossy(&buf[..n as usize])));
        }
        true.into()
    }
    let mut out: Vec<(HWND, String)> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

pub fn winrt_device(device: &ID3D11Device) -> Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast()?;
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast() }
}

/// A running capture that forwards frame textures over a channel. The
/// textures live in the frame pool (VRAM); nothing is ever mapped.
pub struct Capture {
    pub session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    pub rx: mpsc::Receiver<CapturedFrame>,
    pub width: u32,
    pub height: u32,
    pub border_result: Result<()>,
}

pub struct CapturedFrame {
    pub texture: ID3D11Texture2D,
    pub format: DXGI_FORMAT,
    pub width: u32,
    pub height: u32,
    pub arrived: Instant,
    /// Keep the frame alive until the GPU work referencing it is submitted.
    _frame: Direct3D11CaptureFrame,
}

impl Capture {
    pub fn start(device: &ID3D11Device, item: &GraphicsCaptureItem, cursor: bool) -> Result<Self> {
        let size = item.Size()?;
        let rt = winrt_device(device)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&rt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
        let session = pool.CreateCaptureSession(item)?;
        let border_result = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        let (tx, rx) = mpsc::sync_channel::<CapturedFrame>(1);
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, windows::core::IInspectable>::new(
            move |pool, _| {
                let Some(pool) = pool.as_ref() else { return Ok(()) };
                let frame = pool.TryGetNextFrame()?;
                let surface = frame.Surface()?;
                let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
                let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { texture.GetDesc(&mut desc) };
                // try_send: if the consumer is busy, drop the frame at the
                // capture boundary instead of queueing (backpressure rule).
                let _ = tx.try_send(CapturedFrame {
                    texture,
                    format: desc.Format,
                    width: desc.Width,
                    height: desc.Height,
                    arrived: Instant::now(),
                    _frame: frame,
                });
                Ok(())
            },
        ))?;
        session.StartCapture()?;
        Ok(Self { session, pool, rx, width: size.Width as u32, height: size.Height as u32, border_result })
    }

    pub fn next(&self, timeout: Duration) -> Option<CapturedFrame> {
        self.rx.recv_timeout(timeout).ok()
    }

    pub fn stop(self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub fn is_hdr_format(f: DXGI_FORMAT) -> bool {
    f == DXGI_FORMAT_R16G16B16A16_FLOAT || f == DXGI_FORMAT_R10G10B10A2_UNORM
}
