//! DXGI adapter enumeration and D3D11 device creation.

use windows::core::{Interface, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

pub const VENDOR_NVIDIA: u32 = 0x10de;
pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_INTEL: u32 = 0x8086;

#[derive(Clone)]
pub struct Adapter {
    pub index: u32,
    pub name: String,
    pub luid: i64,
    pub vendor_id: u32,
    pub dedicated_vram_mb: usize,
    pub adapter: IDXGIAdapter1,
}

impl std::fmt::Debug for Adapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (vendor {:#06x}, {} MB, LUID {:#x})", self.name, self.vendor_id, self.dedicated_vram_mb, self.luid)
    }
}

/// Hardware adapters (software rasterisers excluded), in DXGI order.
pub fn adapters() -> Result<Vec<Adapter>> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut out = Vec::new();
    for i in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        let desc = unsafe { adapter.GetDesc1()? };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        out.push(Adapter {
            index: i,
            name: String::from_utf16_lossy(&desc.Description[..len]),
            luid: ((desc.AdapterLuid.HighPart as i64) << 32) | desc.AdapterLuid.LowPart as i64,
            vendor_id: desc.VendorId,
            dedicated_vram_mb: desc.DedicatedVideoMemory / (1024 * 1024),
            adapter,
        });
    }
    Ok(out)
}

/// A D3D11 device with video support, multithread-protected because Media
/// Foundation touches the immediate context from its own worker threads.
#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub luid: i64,
    pub vendor_id: u32,
}

// SAFETY: the device is free-threaded and the immediate context is protected
// by ID3D11Multithread::SetMultithreadProtected(true).
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

impl Gpu {
    pub fn new(adapter: &Adapter) -> Result<Self> {
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                &adapter.adapter.cast::<IDXGIAdapter>()?,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device: ID3D11Device = device.unwrap();
        let mt: ID3D11Multithread = device.cast()?;
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok(Self { device, context: context.unwrap(), luid: adapter.luid, vendor_id: adapter.vendor_id })
    }

    pub fn texture(&self, width: u32, height: u32, format: DXGI_FORMAT, bind: D3D11_BIND_FLAG) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
        Ok(tex.unwrap())
    }
}

/// The adapter that scans out `monitor` (on hybrid laptops this is the GPU
/// whose display the shared content is composed on).
pub fn adapter_for_monitor(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> Result<Option<Adapter>> {
    for a in adapters()? {
        for i in 0.. {
            let Ok(o) = (unsafe { a.adapter.EnumOutputs(i) }) else { break };
            if unsafe { o.GetDesc()? }.Monitor == monitor {
                return Ok(Some(a));
            }
        }
    }
    Ok(None)
}

/// One display output and whether Windows HDR is currently enabled on it.
#[derive(Debug, Clone)]
pub struct OutputInfo {
    pub adapter: String,
    pub device_name: String,
    pub hdr_enabled: bool,
    pub bits_per_color: u32,
    pub max_luminance: f32,
}

/// Enumerate outputs on all adapters (IDXGIOutput6::GetDesc1). HDR is "on"
/// when the output colour space is ST.2084 / BT.2020.
pub fn outputs() -> Result<Vec<OutputInfo>> {
    let mut out = Vec::new();
    for a in adapters()? {
        for i in 0.. {
            let Ok(o) = (unsafe { a.adapter.EnumOutputs(i) }) else { break };
            let Ok(o6) = o.cast::<IDXGIOutput6>() else { continue };
            let d = unsafe { o6.GetDesc1()? };
            let len = d.DeviceName.iter().position(|&c| c == 0).unwrap_or(d.DeviceName.len());
            out.push(OutputInfo {
                adapter: a.name.clone(),
                device_name: String::from_utf16_lossy(&d.DeviceName[..len]),
                hdr_enabled: d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                bits_per_color: d.BitsPerColor,
                max_luminance: d.MaxLuminance,
            });
        }
    }
    Ok(out)
}
