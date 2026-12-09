//! Hardware-accelerated H.264 decoder (Microsoft H.264 Video Decoder MFT
//! backed by D3D11 / DXVA, with automatic CPU-NV12 upload fallback).

use std::mem::ManuallyDrop;

use core_capture::Gpu;
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

const CLSID_MS_H264_DECODER: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);
const MF_E_TRANSFORM_STREAM_CHANGE_CODE: i32 = 0xC00D_6D61u32 as i32;
const MF_E_TRANSFORM_NEED_MORE_INPUT_CODE: i32 = 0xC00D_6D72u32 as i32;

pub struct DecodedFrame {
    pub texture: ID3D11Texture2D,
    pub subresource: u32,
    pub width: u32,
    pub height: u32,
    pub pts_100ns: i64,
}

pub struct H264Decoder {
    gpu: Gpu,
    transform: IMFTransform,
    _dxgi_mgr: Option<IMFDXGIDeviceManager>,
    provides_samples: bool,
    out_buf_size: u32,
    width: u32,
    height: u32,
    upload_tex: Option<(u32, u32, ID3D11Texture2D)>,
}

impl H264Decoder {
    pub fn new(gpu: &Gpu) -> Result<Self, String> {
        let s = |e: windows::core::Error| format!("h264 decoder: {}", e.message());
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MS_H264_DECODER, None, CLSCTX_INPROC_SERVER) }.map_err(s)?;

        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        }

        let mut dxgi_mgr = None;
        unsafe {
            let mut token = 0u32;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            if MFCreateDXGIDeviceManager(&mut token, &mut mgr).is_ok() {
                if let Some(m) = mgr {
                    if m.ResetDevice(&gpu.device, token).is_ok()
                        && transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize).is_ok()
                    {
                        dxgi_mgr = Some(m);
                    }
                }
            }
        }

        unsafe {
            let in_type = MFCreateMediaType().map_err(s)?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(s)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(s)?;
            transform.SetInputType(0, &in_type, 0).map_err(s)?;
        }

        let (width, height) = select_nv12_output(&transform).map_err(s)?;
        let info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(s)?;
        let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let out_buf_size = info.cbSize.max(1920 * 1088 * 3 / 2);

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(s)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(s)?;
        }

        Ok(Self {
            gpu: gpu.clone(),
            transform,
            _dxgi_mgr: dxgi_mgr,
            provides_samples,
            out_buf_size,
            width,
            height,
            upload_tex: None,
        })
    }

    pub fn decode(&mut self, annex_b: &[u8], pts_100ns: i64) -> Result<Vec<DecodedFrame>, String> {
        let s = |e: windows::core::Error| format!("h264 decode: {}", e.message());
        unsafe {
            let buf = MFCreateMemoryBuffer(annex_b.len() as u32).map_err(s)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).map_err(s)?;
            std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
            buf.Unlock().map_err(s)?;
            buf.SetCurrentLength(annex_b.len() as u32).map_err(s)?;

            let sample = MFCreateSample().map_err(s)?;
            sample.AddBuffer(&buf).map_err(s)?;
            sample.SetSampleTime(pts_100ns).map_err(s)?;
            self.transform.ProcessInput(0, &sample, 0).map_err(s)?;
        }

        let mut out = Vec::new();
        loop {
            let mut out_sample = if self.provides_samples {
                None
            } else {
                unsafe {
                    let s_obj = MFCreateSample().map_err(s)?;
                    let b_obj = MFCreateMemoryBuffer(self.out_buf_size).map_err(s)?;
                    s_obj.AddBuffer(&b_obj).map_err(s)?;
                    Some(s_obj)
                }
            };
            let mut buf_desc = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(out_sample.take()),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = unsafe { self.transform.ProcessOutput(0, &mut buf_desc, &mut status) };
            let produced = unsafe { ManuallyDrop::take(&mut buf_desc[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut buf_desc[0].pEvents) };
            match res {
                Ok(()) => {
                    if let Some(sample) = produced {
                        if let Some(frame) = self.extract_frame(&sample, pts_100ns).map_err(s)? {
                            out.push(frame);
                        }
                    }
                }
                Err(e) if e.code().0 == MF_E_TRANSFORM_STREAM_CHANGE_CODE => {
                    let (w, h) = select_nv12_output(&self.transform).map_err(s)?;
                    if w > 0 && h > 0 {
                        self.width = w;
                        self.height = h;
                    }
                    let info = unsafe { self.transform.GetOutputStreamInfo(0) }.map_err(s)?;
                    self.provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    self.out_buf_size = info.cbSize.max(self.width.max(1) * self.height.max(1) * 3 / 2);
                }
                Err(e) if e.code().0 == MF_E_TRANSFORM_NEED_MORE_INPUT_CODE => break,
                Err(e) => return Err(s(e)),
            }
        }
        Ok(out)
    }

    fn extract_frame(&mut self, sample: &IMFSample, fallback_pts: i64) -> windows::core::Result<Option<DecodedFrame>> {
        let pts = unsafe { sample.GetSampleTime() }.unwrap_or(fallback_pts);
        let buf = unsafe { sample.ConvertToContiguousBuffer()? };
        if let Ok(dxgi) = buf.cast::<IMFDXGIBuffer>() {
            let sub = unsafe { dxgi.GetSubresourceIndex()? };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut _)?;
            }
            if let Some(texture) = tex {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { texture.GetDesc(&mut d) };
                let w = if self.width > 0 { self.width } else { d.Width };
                let h = if self.height > 0 { self.height } else { d.Height };
                return Ok(Some(DecodedFrame { texture, subresource: sub, width: w, height: h, pts_100ns: pts }));
            }
        }

        // Software fallback: upload linear NV12 into a GPU texture.
        let (w, h) = (self.width.max(2), self.height.max(2));
        let need_new = self.upload_tex.as_ref().is_none_or(|(tw, th, _)| *tw != w || *th != h);
        if need_new {
            let tex = self.gpu.texture(w, h, DXGI_FORMAT_NV12, D3D11_BIND_SHADER_RESOURCE)?;
            self.upload_tex = Some((w, h, tex));
        }
        let tex = self.upload_tex.as_ref().unwrap().2.clone();
        let mut ptr = std::ptr::null_mut();
        let mut cur = 0u32;
        unsafe {
            buf.Lock(&mut ptr, None, Some(&mut cur))?;
            if cur >= w * h * 3 / 2 {
                self.gpu.context.UpdateSubresource(&tex, 0, None, ptr as *const _, w, 0);
            }
            buf.Unlock()?;
        }
        Ok(Some(DecodedFrame { texture: tex, subresource: 0, width: w, height: h, pts_100ns: pts }))
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

fn select_nv12_output(transform: &IMFTransform) -> windows::core::Result<(u32, u32)> {
    let mut i = 0u32;
    while let Ok(t) = unsafe { transform.GetOutputAvailableType(0, i) } {
        if unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
            unsafe { transform.SetOutputType(0, &t, 0)? };
            let mut area = MFVideoArea::default();
            let blob = unsafe {
                std::slice::from_raw_parts_mut(&mut area as *mut _ as *mut u8, std::mem::size_of::<MFVideoArea>())
            };
            if unsafe { t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, blob, None) }.is_ok()
                && area.Area.cx > 0
                && area.Area.cy > 0
            {
                return Ok((area.Area.cx as u32, area.Area.cy as u32));
            }
            let sz = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
            return Ok(((sz >> 32) as u32, sz as u32));
        }
        i += 1;
    }
    Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "no NV12 output type on H.264 decoder"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_capture::{gpu, Converter};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    use crate::encoder::{self, Encoder, EncoderConfig, ME_TRANSFORM_HAVE_OUTPUT, ME_TRANSFORM_NEED_INPUT};
    use crate::profile::Profile;

    #[test]
    fn decodes_real_h264_stream() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        }
        let adapter = gpu::adapters().unwrap().into_iter().next().unwrap();
        let gpu = Gpu::new(&adapter).unwrap();
        let cand = encoder::enumerate(adapter.luid).unwrap().into_iter().next().unwrap();
        let cfg = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 1_000_000, gop: 30, profile: Profile::ConstrainedBaseline, quality_vs_speed: None };
        let mut enc = Encoder::new(&gpu, &cand, &cfg).unwrap();
        let es = enc.events().unwrap();
        let src = gpu.texture(640, 360, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET).unwrap();
        let nv12 = gpu.texture(640, 360, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET).unwrap();
        let mut conv = Converter::new(&gpu, 640, 360).unwrap();

        let mut dec = H264Decoder::new(&gpu).unwrap();
        let (mut sent, mut decoded) = (0u32, 0u32);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while decoded == 0 && std::time::Instant::now() < deadline {
            match es.next().unwrap() {
                ME_TRANSFORM_NEED_INPUT if sent < 10 => {
                    conv.blit(&src, (640, 360), &nv12).unwrap();
                    enc.submit(&nv12, sent as i64 * 333_333, 333_333).unwrap();
                    sent += 1;
                }
                ME_TRANSFORM_HAVE_OUTPUT => {
                    if let Some(o) = enc.collect().unwrap() {
                        let frames = dec.decode(&o.data, o.time_100ns).unwrap();
                        for f in frames {
                            assert_eq!((f.width, f.height), (640, 360));
                            decoded += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        assert!(decoded > 0, "decoder produced 0 frames");
        drop(dec);
        enc.shutdown();
        drop(es);
        drop(enc);
        drop(conv);
        drop(nv12);
        drop(src);
        drop(gpu);
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}
