//! Windows Graphics Capture (WGC) for a monitor or a single window.
//!
//! Frames are delivered through a **single-slot mailbox**: the free-threaded
//! `FrameArrived` handler paces, validates and stores the newest frame,
//! replacing (dropping) any frame the consumer has not taken yet. Nothing ever
//! queues behind a slow encoder, so latency cannot build up (backpressure =
//! drop at the capture boundary).

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use windows::core::{factory, IInspectable, Interface, Result, HSTRING};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, HMONITOR, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use crate::convert::is_sdr_bgra;
use crate::gpu::Gpu;
use crate::pacer::FramePacer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureSource {
    Monitor(HMONITOR),
    Window(HWND),
}

// SAFETY: plain handle values.
unsafe impl Send for CaptureSource {}

impl CaptureSource {
    pub fn primary_monitor() -> Self {
        CaptureSource::Monitor(unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) })
    }

    pub fn item(&self) -> Result<GraphicsCaptureItem> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        unsafe {
            match *self {
                CaptureSource::Monitor(m) => interop.CreateForMonitor(m),
                CaptureSource::Window(h) => interop.CreateForWindow(h),
            }
        }
    }
}

pub struct CaptureOptions {
    pub fps: u32,
    pub cursor: bool,
    /// Pool pixel format. Fenestra always requests 8-bit BGRA; FP16 exists so
    /// the HDR-rejection path can be exercised end to end.
    pub pixel_format: DirectXPixelFormat,
    pub buffers: i32,
    /// `GraphicsCaptureSession.MinUpdateInterval` override. `None` derives it
    /// from `fps` (3/4 of the frame interval): the OS default throttles to
    /// ~20.8 ms (48 fps on a 144 Hz panel), measured on Win11 24H2.
    pub min_update_interval: Option<std::time::Duration>,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self { fps: 60, cursor: true, pixel_format: DirectXPixelFormat::B8G8R8A8UIntNormalized, buffers: 2, min_update_interval: None }
    }
}

/// A captured frame. The texture lives in the WGC frame pool (VRAM); holding
/// the `Frame` holds the pool buffer, so consumers convert and drop promptly.
pub struct Frame {
    pub texture: ID3D11Texture2D,
    pub format: DXGI_FORMAT,
    /// Texture size (may exceed the content after a resize).
    pub texture_size: (u32, u32),
    /// Valid region, anchored at the top-left of the texture.
    pub content_size: (u32, u32),
    /// QPC-based capture time in 100 ns units (`SystemRelativeTime`).
    pub time_100ns: i64,
    pub arrived: Instant,
    _frame: Direct3D11CaptureFrame,
}

// SAFETY: WGC frames from a free-threaded pool and D3D11 textures are agile.
unsafe impl Send for Frame {}

#[derive(Debug, Default, Clone, Copy)]
pub struct CaptureStats {
    pub arrived: u64,
    /// Dropped by the pacer (source faster than target fps).
    pub paced_out: u64,
    /// Replaced in the mailbox before the consumer took them (backpressure).
    pub overwritten: u64,
    /// Rejected because the surface is not 8-bit BGRA (HDR / FP16 / 10-bit).
    pub hdr_rejected: u64,
    pub last_rejected_format: i32,
    pub delivered: u64,
    pub resizes: u64,
}

struct Shared {
    slot: Mutex<Option<Frame>>,
    pacer: Mutex<FramePacer>,
    notify: Box<dyn Fn() + Send + Sync>,
    closed: AtomicBool,
    arrived: AtomicU64,
    paced_out: AtomicU64,
    overwritten: AtomicU64,
    hdr_rejected: AtomicU64,
    last_rejected_format: AtomicI32,
    delivered: AtomicU64,
    resizes: AtomicU64,
}

pub struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    item: GraphicsCaptureItem,
    shared: Arc<Shared>,
    pub initial_size: (u32, u32),
    /// Result of `IsBorderRequired = false` (needs Win11 + capability).
    pub border_result: Result<()>,
    started: bool,
}

unsafe impl Send for Capture {}

pub fn is_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

pub fn border_toggle_present() -> bool {
    ApiInformation::IsPropertyPresent(
        &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
        &HSTRING::from("IsBorderRequired"),
    )
    .unwrap_or(false)
}

/// Ask WGC for frames a bit faster than the target rate so the pacer can
/// pick evenly; asking for exactly the interval lands on every 3rd vsync at
/// 144 Hz (48 fps).
fn min_interval_for(fps: u32) -> std::time::Duration {
    std::time::Duration::from_secs(1) * 3 / (4 * fps.max(1))
}

fn set_min_interval(session: &GraphicsCaptureSession, d: std::time::Duration) {
    // Absent before Win11 24H2: ignore (older builds deliver per DWM frame).
    let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: (d.as_nanos() / 100) as i64 });
}

fn winrt_device(gpu: &Gpu) -> Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = gpu.device.cast()?;
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast() }
}

impl Capture {
    /// Create the item, frame pool and session (the "warm" state) without
    /// starting frame delivery. `notify` is called (from a WGC thread) when a
    /// new frame lands in an empty mailbox.
    pub fn new(gpu: &Gpu, source: CaptureSource, opts: CaptureOptions, notify: impl Fn() + Send + Sync + 'static) -> Result<Self> {
        let ctx = |step: &'static str| move |e: windows::core::Error| windows::core::Error::new(e.code(), format!("{step}: {}", e.message()));
        let item = source.item().map_err(ctx("item"))?;
        let size = item.Size().map_err(ctx("size"))?;
        let rt = winrt_device(gpu).map_err(ctx("winrt_device"))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&rt, opts.pixel_format, opts.buffers, size)
            .map_err(|e| windows::core::Error::new(e.code(), format!("pool ({}x{}): {}", size.Width, size.Height, e.message())))?;
        let session = pool.CreateCaptureSession(&item).map_err(ctx("session"))?;
        let border_result = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(opts.cursor);
        set_min_interval(&session, opts.min_update_interval.unwrap_or_else(|| min_interval_for(opts.fps)));
        let shared = Arc::new(Shared {
            slot: Mutex::new(None),
            pacer: Mutex::new(FramePacer::new(opts.fps)),
            notify: Box::new(notify),
            closed: AtomicBool::new(false),
            arrived: AtomicU64::new(0),
            paced_out: AtomicU64::new(0),
            overwritten: AtomicU64::new(0),
            hdr_rejected: AtomicU64::new(0),
            last_rejected_format: AtomicI32::new(0),
            delivered: AtomicU64::new(0),
            resizes: AtomicU64::new(0),
        });

        struct Agile(IDirect3DDevice);
        // SAFETY: the WinRT Direct3D device wrapper is agile.
        unsafe impl Send for Agile {}
        unsafe impl Sync for Agile {}
        let rt = Agile(rt);
        let sh = shared.clone();
        let (fmt, buffers) = (opts.pixel_format, opts.buffers);
        let mut pool_size = size;
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
            let Some(pool) = pool.as_ref() else { return Ok(()) };
            let Ok(frame) = pool.TryGetNextFrame() else { return Ok(()) };
            let now = Instant::now();
            sh.arrived.fetch_add(1, Ordering::Relaxed);
            let content = frame.ContentSize()?;
            if content.Width > 0 && content.Height > 0 && (content.Width != pool_size.Width || content.Height != pool_size.Height) {
                // Source resized: new buffers take effect from the next frame.
                pool_size = SizeInt32 { Width: content.Width, Height: content.Height };
                let dev = &rt;
                pool.Recreate(&dev.0, fmt, buffers, pool_size)?;
                sh.resizes.fetch_add(1, Ordering::Relaxed);
            }
            if !sh.pacer.lock().unwrap().admit(now) {
                sh.paced_out.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut d) };
            if !is_sdr_bgra(d.Format) {
                // HDR policy (spec §2.C): never let a non-SDR surface reach
                // the converter or encoder.
                sh.hdr_rejected.fetch_add(1, Ordering::Relaxed);
                sh.last_rejected_format.store(d.Format.0, Ordering::Relaxed);
                return Ok(());
            }
            let f = Frame {
                texture,
                format: d.Format,
                texture_size: (d.Width, d.Height),
                content_size: (content.Width.max(0) as u32, content.Height.max(0) as u32),
                time_100ns: frame.SystemRelativeTime().map(|t| t.Duration).unwrap_or(0),
                arrived: now,
                _frame: frame,
            };
            let was_empty = {
                let mut slot = sh.slot.lock().unwrap();
                let prev = slot.replace(f);
                if prev.is_some() {
                    sh.overwritten.fetch_add(1, Ordering::Relaxed);
                }
                prev.is_none()
            };
            if was_empty {
                (sh.notify)();
            }
            Ok(())
        }))?;

        let sh = shared.clone();
        item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            sh.closed.store(true, Ordering::SeqCst);
            (sh.notify)();
            Ok(())
        }))?;

        Ok(Self {
            session,
            pool,
            item,
            shared,
            initial_size: (size.Width as u32, size.Height as u32),
            border_result,
            started: false,
        })
    }

    pub fn start(&mut self) -> Result<()> {
        if !self.started {
            self.session.StartCapture()?;
            self.started = true;
        }
        Ok(())
    }

    /// Take the newest frame, if any (non-blocking).
    pub fn take(&self) -> Option<Frame> {
        let f = self.shared.slot.lock().unwrap().take();
        if f.is_some() {
            self.shared.delivered.fetch_add(1, Ordering::Relaxed);
        }
        f
    }

    /// The captured window was closed (or the monitor went away).
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    pub fn set_fps(&self, fps: u32) {
        set_min_interval(&self.session, min_interval_for(fps));
        *self.shared.pacer.lock().unwrap() = FramePacer::new(fps);
    }

    pub fn display_name(&self) -> String {
        self.item.DisplayName().map(|s| s.to_string()).unwrap_or_default()
    }

    pub fn stats(&self) -> CaptureStats {
        let s = &self.shared;
        CaptureStats {
            arrived: s.arrived.load(Ordering::Relaxed),
            paced_out: s.paced_out.load(Ordering::Relaxed),
            overwritten: s.overwritten.load(Ordering::Relaxed),
            hdr_rejected: s.hdr_rejected.load(Ordering::Relaxed),
            last_rejected_format: s.last_rejected_format.load(Ordering::Relaxed),
            delivered: s.delivered.load(Ordering::Relaxed),
            resizes: s.resizes.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        self.shared.slot.lock().unwrap().take();
    }
}
