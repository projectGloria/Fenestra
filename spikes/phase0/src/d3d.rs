//! D3D11 device creation per DXGI adapter, plus the BGRA -> NV12
//! VideoProcessor used to feed the encoder entirely in VRAM.

use windows::core::{Interface, Result};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

pub struct AdapterInfo {
    pub index: u32,
    pub name: String,
    pub luid: i64,
    pub vendor_id: u32,
    pub dedicated_vram_mb: usize,
    pub adapter: IDXGIAdapter1,
}

pub fn enumerate_adapters() -> Result<Vec<AdapterInfo>> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut out = Vec::new();
    for i in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        let desc = unsafe { adapter.GetDesc1()? };
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
            continue;
        }
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        out.push(AdapterInfo {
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

pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub luid: i64,
}

pub fn create_device(adapter: &IDXGIAdapter1, luid: i64) -> Result<Gpu> {
    let mut device = None;
    let mut context = None;
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    unsafe {
        D3D11CreateDevice(
            &adapter.cast::<IDXGIAdapter>()?,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device: ID3D11Device = device.unwrap();
    // Media Foundation touches the immediate context from its own threads.
    let mt: ID3D11Multithread = device.cast()?;
    unsafe {
        let _ = mt.SetMultithreadProtected(true);
    }
    Ok(Gpu { device, context: context.unwrap(), luid })
}

pub fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
) -> Result<ID3D11Texture2D> {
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
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
    Ok(tex.unwrap())
}

/// GPU colour conversion + scale/letterbox: BGRA (any size) -> NV12 (fixed).
pub struct Converter {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    out_w: u32,
    out_h: u32,
    in_w: u32,
    in_h: u32,
}

impl Converter {
    pub fn new(gpu: &Gpu, in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> Result<Self> {
        let vdev: ID3D11VideoDevice = gpu.device.cast()?;
        let vctx: ID3D11VideoContext = gpu.context.cast()?;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { vdev.CreateVideoProcessorEnumerator(&desc)? };
        let processor = unsafe { vdev.CreateVideoProcessor(&enumerator, 0)? };
        let this = Self { vdev, vctx, enumerator, processor, out_w, out_h, in_w, in_h };
        this.configure()?;
        Ok(this)
    }

    fn configure(&self) -> Result<()> {
        unsafe {
            // Disable auto-processing (denoise etc.) for determinism + speed.
            self.vctx.VideoProcessorSetStreamAutoProcessingMode(&self.processor, 0, false);
            self.vctx.VideoProcessorSetStreamFrameFormat(&self.processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            let full = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 }; // RGB full range in
            self.vctx.VideoProcessorSetStreamColorSpace(&self.processor, 0, &full);
            // Output: YCbCr BT.709 (YCbCr_Matrix bit 2), Nominal_Range bits 4-5 = 16-235.
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
            self.vctx.VideoProcessorSetOutputColorSpace(&self.processor, &out_cs);
            // Letterbox: fit source aspect inside the fixed output.
            let dst = letterbox(self.in_w, self.in_h, self.out_w, self.out_h);
            let src = RECT { left: 0, top: 0, right: self.in_w as i32, bottom: self.in_h as i32 };
            self.vctx.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src));
            self.vctx.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst));
            let target = RECT { left: 0, top: 0, right: self.out_w as i32, bottom: self.out_h as i32 };
            self.vctx.VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&target));
            // Black bars: YCbCr black.
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    YCbCr: D3D11_VIDEO_COLOR_YCbCrA { Y: 0.0625, Cb: 0.5, Cr: 0.5, A: 1.0 },
                },
            };
            self.vctx.VideoProcessorSetOutputBackgroundColor(&self.processor, true, &black);
        }
        Ok(())
    }

    pub fn supports_bgra_to_nv12(&self) -> Result<bool> {
        let in_ok = unsafe { self.enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)? };
        let out_ok = unsafe { self.enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)? };
        Ok(in_ok & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 != 0
            && out_ok & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 != 0)
    }

    /// Blit `src` (BGRA) into `dst` (NV12). Both stay in VRAM.
    pub fn blit(&self, src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                },
            };
            let mut in_view = None;
            self.vdev.CreateVideoProcessorInputView(src, &self.enumerator, &in_desc, Some(&mut in_view))?;
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view = None;
            self.vdev.CreateVideoProcessorOutputView(dst, &self.enumerator, &out_desc, Some(&mut out_view))?;
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(in_view),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let streams = [stream];
            let r = self.vctx.VideoProcessorBlt(&self.processor, out_view.as_ref().unwrap(), 0, &streams);
            let [mut s] = streams;
            std::mem::ManuallyDrop::drop(&mut s.pInputSurface);
            r
        }
    }
}

/// Largest rect with the source aspect ratio centred in the output.
pub fn letterbox(in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> RECT {
    let (iw, ih, ow, oh) = (in_w as u64, in_h as u64, out_w as u64, out_h as u64);
    let (w, h) = if iw * oh > ih * ow { (ow, ih * ow / iw) } else { (iw * oh / ih, oh) };
    let (w, h) = (w & !1, h & !1);
    let x = ((ow - w) / 2) & !1;
    let y = ((oh - h) / 2) & !1;
    RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 }
}
