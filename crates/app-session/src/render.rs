//! Waitable DXGI swapchain renderer (`MaximumFrameLatency = 1`, NV12 -> BGRA
//! via `ID3D11VideoProcessor` with BT.709 studio -> sRGB and letterboxing).

use core_capture::convert::letterbox;
use core_capture::Gpu;
use core_media::DecodedFrame;
use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::WaitForSingleObject;

pub struct VideoRenderer {
    _gpu: Gpu,
    swap: IDXGISwapChain2,
    waitable: HANDLE,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    proc_enum: Option<(u32, u32, u32, u32, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)>,
    win_w: u32,
    win_h: u32,
}

impl VideoRenderer {
    pub fn new(gpu: &Gpu, hwnd: HWND, width: u32, height: u32) -> Result<Self, String> {
        let s = |e: windows::core::Error| format!("renderer: {}", e.message());
        let (w, h) = (width.max(2), height.max(2));
        let dxgi_dev: IDXGIDevice = gpu.device.cast().map_err(s)?;
        let adapter = unsafe { dxgi_dev.GetAdapter() }.map_err(s)?;
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }.map_err(s)?;

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
        };
        let swap1 = unsafe { factory.CreateSwapChainForHwnd(&gpu.device, hwnd, &desc, None, None) }.map_err(s)?;
        let swap: IDXGISwapChain2 = swap1.cast().map_err(s)?;
        unsafe { swap.SetMaximumFrameLatency(1) }.map_err(s)?;
        let waitable = unsafe { swap.GetFrameLatencyWaitableObject() };

        let vdev: ID3D11VideoDevice = gpu.device.cast().map_err(s)?;
        let vctx: ID3D11VideoContext = gpu.context.cast().map_err(s)?;

        Ok(Self { _gpu: gpu.clone(), swap, waitable, vdev, vctx, proc_enum: None, win_w: w, win_h: h })
    }

    pub fn present(&mut self, frame: &DecodedFrame, win_w: u32, win_h: u32) -> Result<(), String> {
        let s = |e: windows::core::Error| format!("present: {}", e.message());
        let (ww, wh) = (win_w.max(2), win_h.max(2));
        if ww != self.win_w || wh != self.win_h {
            unsafe {
                self.swap.ResizeBuffers(2, ww, wh, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT)
            }
            .map_err(s)?;
            self.win_w = ww;
            self.win_h = wh;
        }

        if !self.waitable.is_invalid() {
            unsafe { WaitForSingleObject(self.waitable, 50) };
        }

        let (sw, sh) = (frame.width.max(2), frame.height.max(2));
        let rebuild = self.proc_enum.as_ref().is_none_or(|(a, b, c, d, _, _)| *a != sw || *b != sh || *c != ww || *d != wh);
        if rebuild {
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: sw,
                InputHeight: sh,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: ww,
                OutputHeight: wh,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = unsafe { self.vdev.CreateVideoProcessorEnumerator(&content) }.map_err(s)?;
            let processor = unsafe { self.vdev.CreateVideoProcessor(&enumerator, 0) }.map_err(s)?;
            unsafe {
                let vctx1: ID3D11VideoContext1 = self.vctx.cast().map_err(s)?;
                vctx1.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
                vctx1.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                let src_rc = RECT { left: 0, top: 0, right: sw as i32, bottom: sh as i32 };
                let dst_rc = letterbox(sw, sh, ww, wh);
                self.vctx.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rc));
                self.vctx.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rc));
                let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } } };
                self.vctx.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            }
            self.proc_enum = Some((sw, sh, ww, wh, enumerator, processor));
        }

        let (_, _, _, _, enumerator, processor) = self.proc_enum.as_ref().unwrap();
        let back: ID3D11Texture2D = unsafe { self.swap.GetBuffer(0) }.map_err(s)?;

        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: frame.subresource },
            },
        };
        let mut in_view = None;
        unsafe { self.vdev.CreateVideoProcessorInputView(&frame.texture, enumerator, &in_desc, Some(&mut in_view)) }.map_err(s)?;

        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut out_view = None;
        unsafe { self.vdev.CreateVideoProcessorOutputView(&back, enumerator, &out_desc, Some(&mut out_view)) }.map_err(s)?;

        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(in_view),
            ..Default::default()
        }];
        unsafe {
            let r = self.vctx.VideoProcessorBlt(processor, out_view.as_ref().unwrap(), 0, &streams).map_err(s);
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            r?;
            self.swap.Present(0, DXGI_PRESENT(0)).ok().map_err(s)?;
        }
        Ok(())
    }
}

impl Drop for VideoRenderer {
    fn drop(&mut self) {
        if !self.waitable.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.waitable);
            }
        }
    }
}
