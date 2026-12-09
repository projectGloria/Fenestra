//! GPU colour conversion: BGRA (any size) -> NV12 (fixed encoder size) with
//! aspect-preserving letterbox, via the D3D11 VideoProcessor. Everything stays
//! in VRAM.
//!
//! Colour contract (spec §2.C): input is full-range sRGB/BT.709 RGB; output is
//! **BT.709 matrix, studio (16-235) range**. The encoder signals the same in
//! the SPS VUI so browsers decode without washed-out or crushed levels.

use std::fmt;

use windows::core::{Interface, Result};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::gpu::Gpu;

/// D3D11_VIDEO_PROCESSOR_COLOR_SPACE bitfield layout:
/// bit0 Usage (0 = playback), bit1 RGB_Range (0 = full 0-255),
/// bit2 YCbCr_Matrix (1 = BT.709), bit3 YCbCr_xvYCC, bits4-5 Nominal_Range
/// (1 = 16-235 studio, 2 = 0-255 full).
pub mod colorspace {
    pub const RGB_FULL: u32 = 0;
    pub const YCBCR_BT709: u32 = 1 << 2;
    pub const NOMINAL_RANGE_16_235: u32 = 1 << 4;
    pub const NOMINAL_RANGE_MASK: u32 = 0b11 << 4;
    /// The output colour space Fenestra requests: BT.709, studio range.
    pub const OUTPUT_BT709_STUDIO: u32 = YCBCR_BT709 | NOMINAL_RANGE_16_235;
}

#[derive(Debug)]
pub enum ConvertError {
    /// The capture surface is not 8-bit BGRA (e.g. FP16 scRGB or 10-bit from
    /// an HDR pipeline). Rejected before the encoder ever sees it.
    NotSdr(DXGI_FORMAT),
    Win(windows::core::Error),
}

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConvertError::NotSdr(fmt_) => write!(f, "non-SDR capture surface rejected (DXGI_FORMAT {})", fmt_.0),
            ConvertError::Win(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for ConvertError {}
impl From<windows::core::Error> for ConvertError {
    fn from(e: windows::core::Error) -> Self {
        ConvertError::Win(e)
    }
}

/// Only 8-bit BGRA surfaces may enter the SDR pipeline.
pub fn is_sdr_bgra(f: DXGI_FORMAT) -> bool {
    f == DXGI_FORMAT_B8G8R8A8_UNORM || f == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
}

/// Largest even-aligned rect with the source aspect ratio, centred in the output.
pub fn letterbox(in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> RECT {
    let (iw, ih, ow, oh) = (in_w.max(1) as u64, in_h.max(1) as u64, out_w as u64, out_h as u64);
    let (w, h) = if iw * oh > ih * ow { (ow, ih * ow / iw) } else { (iw * oh / ih, oh) };
    let (w, h) = ((w & !1).max(2), (h & !1).max(2));
    let x = ((ow - w) / 2) & !1;
    let y = ((oh - h) / 2) & !1;
    RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 }
}

struct Processor {
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    tex_w: u32,
    tex_h: u32,
}

pub struct Converter {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    out_w: u32,
    out_h: u32,
    proc: Option<Processor>,
    content: (u32, u32),
    /// Output views keyed by the destination texture's COM identity.
    out_views: Vec<(usize, ID3D11VideoProcessorOutputView)>,
    pub rebuilds: u32,
}

unsafe impl Send for Converter {}

impl Converter {
    pub fn new(gpu: &Gpu, out_w: u32, out_h: u32) -> Result<Self> {
        Ok(Self {
            vdev: gpu.device.cast()?,
            vctx: gpu.context.cast()?,
            out_w,
            out_h,
            proc: None,
            content: (0, 0),
            out_views: Vec::new(),
            rebuilds: 0,
        })
    }

    pub fn output_size(&self) -> (u32, u32) {
        (self.out_w, self.out_h)
    }

    /// Create the processor up front (warm start) for an expected input size.
    pub fn prepare(&mut self, tex_w: u32, tex_h: u32) -> Result<()> {
        self.ensure(tex_w, tex_h)
    }

    fn ensure(&mut self, tex_w: u32, tex_h: u32) -> Result<()> {
        if self.proc.as_ref().is_some_and(|p| p.tex_w == tex_w && p.tex_h == tex_h) {
            return Ok(());
        }
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            InputWidth: tex_w,
            InputHeight: tex_h,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
            OutputWidth: self.out_w,
            OutputHeight: self.out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { self.vdev.CreateVideoProcessorEnumerator(&desc)? };
        let fin = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)? };
        let fout = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)? };
        if fin & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0
            || fout & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0
        {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_NOTIMPL,
                "VideoProcessor cannot convert BGRA -> NV12",
            ));
        }
        let processor = unsafe { self.vdev.CreateVideoProcessor(&enumerator, 0)? };
        unsafe {
            let (vctx, p) = (&self.vctx, &processor);
            vctx.VideoProcessorSetStreamAutoProcessingMode(p, 0, false);
            vctx.VideoProcessorSetStreamFrameFormat(p, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            let input = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: colorspace::RGB_FULL };
            vctx.VideoProcessorSetStreamColorSpace(p, 0, &input);
            let output = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: colorspace::OUTPUT_BT709_STUDIO };
            vctx.VideoProcessorSetOutputColorSpace(p, &output);
            let target = RECT { left: 0, top: 0, right: self.out_w as i32, bottom: self.out_h as i32 };
            vctx.VideoProcessorSetOutputTargetRect(p, true, Some(&target));
            // Letterbox bars: studio-range black (Y=16/255, Cb=Cr=128/255).
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    YCbCr: D3D11_VIDEO_COLOR_YCbCrA { Y: 16.0 / 255.0, Cb: 0.5, Cr: 0.5, A: 1.0 },
                },
            };
            vctx.VideoProcessorSetOutputBackgroundColor(p, true, &black);
        }
        self.proc = Some(Processor { enumerator, processor, tex_w, tex_h });
        self.out_views.clear();
        self.content = (0, 0);
        self.rebuilds += 1;
        Ok(())
    }

    /// Read back the output colour space actually set on the processor.
    pub fn output_color_space(&self) -> Option<u32> {
        let p = self.proc.as_ref()?;
        let cs = unsafe { self.vctx.VideoProcessorGetOutputColorSpace(&p.processor) };
        Some(cs._bitfield)
    }

    fn output_view(&mut self, dst: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorOutputView> {
        let key = dst.as_raw() as usize;
        if let Some((_, v)) = self.out_views.iter().find(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let p = self.proc.as_ref().unwrap();
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut view = None;
        unsafe { self.vdev.CreateVideoProcessorOutputView(dst, &p.enumerator, &desc, Some(&mut view))? };
        let view = view.unwrap();
        // The view holds a reference on `dst`, so the key cannot be reused
        // by a different texture while cached.
        self.out_views.push((key, view.clone()));
        Ok(view)
    }

    /// Convert `src` (BGRA; only its top-left `content` region is valid) into
    /// `dst` (NV12, encoder size). Rebuilds the processor when the source
    /// texture size changes; recomputes the letterbox when the content size
    /// changes.
    pub fn blit(&mut self, src: &ID3D11Texture2D, content: (u32, u32), dst: &ID3D11Texture2D) -> std::result::Result<(), ConvertError> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut d) };
        if !is_sdr_bgra(d.Format) {
            return Err(ConvertError::NotSdr(d.Format));
        }
        self.ensure(d.Width, d.Height)?;
        let content = (content.0.clamp(2, d.Width), content.1.clamp(2, d.Height));
        let out_view = self.output_view(dst)?;
        let p = self.proc.as_ref().unwrap();
        unsafe {
            if content != self.content {
                let src_rect = RECT { left: 0, top: 0, right: content.0 as i32, bottom: content.1 as i32 };
                let dst_rect = letterbox(content.0, content.1, self.out_w, self.out_h);
                self.vctx.VideoProcessorSetStreamSourceRect(&p.processor, 0, true, Some(&src_rect));
                self.vctx.VideoProcessorSetStreamDestRect(&p.processor, 0, true, Some(&dst_rect));
                self.content = content;
            }
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut in_view = None;
            self.vdev.CreateVideoProcessorInputView(src, &p.enumerator, &in_desc, Some(&mut in_view))?;
            let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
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
            }];
            let r = self.vctx.VideoProcessorBlt(&p.processor, &out_view, 0, &streams);
            let [mut s] = streams;
            std::mem::ManuallyDrop::drop(&mut s.pInputSurface);
            r?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wh(r: RECT) -> (i32, i32, i32, i32) {
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }

    #[test]
    fn letterbox_same_aspect_fills() {
        assert_eq!(wh(letterbox(2560, 1440, 1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(wh(letterbox(1920, 1080, 1280, 720)), (0, 0, 1280, 720));
    }

    #[test]
    fn letterbox_ultrawide_bars_top_bottom() {
        let (x, y, w, h) = wh(letterbox(3440, 1440, 1920, 1080));
        assert_eq!((x, w), (0, 1920));
        assert_eq!(h, 802);
        assert_eq!(y, (1080 - 802) / 2 & !1);
    }

    #[test]
    fn letterbox_portrait_window_pillarbox() {
        let (x, y, w, h) = wh(letterbox(800, 1200, 1920, 1080));
        assert_eq!((y, h), (0, 1080));
        assert_eq!(w, 720);
        assert_eq!(x, 600);
    }

    #[test]
    fn letterbox_is_even_aligned_and_inside() {
        for (iw, ih) in [(1001, 777), (3, 1000), (1000, 3), (1366, 768), (1, 1)] {
            let r = letterbox(iw, ih, 1280, 720);
            assert!(r.left >= 0 && r.top >= 0 && r.right <= 1280 && r.bottom <= 720, "{iw}x{ih}");
            for v in [r.left, r.top, r.right - r.left, r.bottom - r.top] {
                assert_eq!(v % 2, 0, "{iw}x{ih}");
            }
        }
    }

    #[test]
    fn output_is_bt709_studio() {
        assert_eq!(colorspace::OUTPUT_BT709_STUDIO & colorspace::YCBCR_BT709, colorspace::YCBCR_BT709);
        assert_eq!(colorspace::OUTPUT_BT709_STUDIO & colorspace::NOMINAL_RANGE_MASK, colorspace::NOMINAL_RANGE_16_235);
    }

    #[test]
    fn hdr_formats_are_not_sdr() {
        assert!(is_sdr_bgra(DXGI_FORMAT_B8G8R8A8_UNORM));
        assert!(!is_sdr_bgra(DXGI_FORMAT_R16G16B16A16_FLOAT));
        assert!(!is_sdr_bgra(DXGI_FORMAT_R10G10B10A2_UNORM));
    }
}
