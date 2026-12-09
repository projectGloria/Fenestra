//! Hardware H.264 MFT: enumeration per adapter, async-MFT event loop fed by
//! D3D11 NV12 surfaces (no CPU copies of raw frames), and output capture.

use std::mem::ManuallyDrop;

use windows::core::{Interface, Result, GUID, PWSTR};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

use crate::d3d::Gpu;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    ConstrainedBaseline,
    High,
    Main,
}

impl Profile {
    pub const CHAIN: [Profile; 3] = [Profile::ConstrainedBaseline, Profile::High, Profile::Main];

    /// Candidate eAVEncH264VProfile values, in order. Some drivers reject
    /// ConstrainedBase (256) but emit constraint_set1 for plain Base (66).
    fn mf_values(self) -> &'static [i32] {
        match self {
            Profile::ConstrainedBaseline => &[eAVEncH264VProfile_ConstrainedBase.0, eAVEncH264VProfile_Base.0],
            Profile::High => &[eAVEncH264VProfile_High.0],
            Profile::Main => &[eAVEncH264VProfile_Main.0],
        }
    }
    pub fn sdp_profile_level_id(self) -> &'static str {
        match self {
            Profile::ConstrainedBaseline => "42e02a",
            Profile::High => "64002a",
            Profile::Main => "4d002a",
        }
    }
}

pub struct EncoderCandidate {
    pub name: String,
    pub activate: IMFActivate,
}

pub fn enumerate(luid: i64) -> Result<Vec<EncoderCandidate>> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let mut attrs = None;
    unsafe { MFCreateAttributes(&mut attrs, 1)? };
    let attrs = attrs.unwrap();
    unsafe { attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid.to_le_bytes())? };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &attrs,
            &mut list,
            &mut count,
        )?;
    }
    let mut out = Vec::new();
    if !list.is_null() {
        let slice = unsafe { std::slice::from_raw_parts_mut(list, count as usize) };
        for a in slice.iter_mut() {
            if let Some(activate) = a.take() {
                let name = get_string(&activate, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "?".into());
                out.push(EncoderCandidate { name, activate });
            }
        }
        unsafe { CoTaskMemFree(Some(list as *const _)) };
    }
    Ok(out)
}

fn get_string(attrs: &IMFActivate, key: &GUID) -> Option<String> {
    let mut p = PWSTR::null();
    let mut len = 0;
    unsafe {
        attrs.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub gop: u32,
    pub profile: Profile,
}

pub struct Encoder {
    pub transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    provides_samples: bool,
    out_buf_size: u32,
    pub sequence_header: Option<Vec<u8>>,
    pub applied: Vec<String>,
    pub rejected: Vec<String>,
    activate: IMFActivate,
    _manager: IMFDXGIDeviceManager,
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub enum Event {
    NeedInput,
    HaveOutput,
    Other(i32),
}

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub time_100ns: i64,
    pub keyframe: bool,
}

impl Encoder {
    pub fn new(gpu: &Gpu, cand: &EncoderCandidate, cfg: &EncoderConfig) -> Result<Self> {
        let transform: IMFTransform = unsafe { cand.activate.ActivateObject()? };
        let attrs = unsafe { transform.GetAttributes()? };
        unsafe {
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }
        let mut token = 0;
        let mut manager = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        }
        let manager = manager.unwrap();
        unsafe {
            manager.ResetDevice(&gpu.device, token)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        }
        let codec: Option<ICodecAPI> = transform.cast().ok();
        let events: IMFMediaEventGenerator = transform.cast()?;
        let mut enc = Encoder {
            transform,
            events,
            codec,
            provides_samples: false,
            out_buf_size: 0,
            sequence_header: None,
            applied: vec![],
            rejected: vec![],
            activate: cand.activate.clone(),
            _manager: manager,
        };

        // Codec properties that must precede media-type negotiation.
        enc.set_codec("AVLowLatencyMode=1", &CODECAPI_AVLowLatencyMode, VARIANT::from(true));
        enc.set_codec("BPictureCount=0", &CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
        enc.set_codec(
            "RateControl=CBR",
            &CODECAPI_AVEncCommonRateControlMode,
            VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
        );
        enc.set_codec("MeanBitRate", &CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(cfg.bitrate));
        enc.set_codec("GOPSize", &CODECAPI_AVEncMPVGOPSize, VARIANT::from(cfg.gop));
        if cfg.profile == Profile::ConstrainedBaseline {
            enc.set_codec("CABAC=0", &CODECAPI_AVEncH264CABACEnable, VARIANT::from(false));
        }

        // Output type (must be set before input on encoders).
        let mut last_err = None;
        let mut ok = false;
        for &p in cfg.profile.mf_values() {
            let out = unsafe { MFCreateMediaType()? };
            unsafe {
                out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                out.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
                out.SetUINT64(&MF_MT_FRAME_SIZE, pack(cfg.width, cfg.height))?;
                out.SetUINT64(&MF_MT_FRAME_RATE, pack(cfg.fps, 1))?;
                out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
                out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                out.SetUINT32(&MF_MT_MPEG2_PROFILE, p as u32)?;
                out.SetUINT32(&MF_MT_MPEG2_LEVEL, eAVEncH264VLevel4_2.0 as u32)?;
            }
            match unsafe { enc.transform.SetOutputType(0, &out, 0) } {
                Ok(()) => {
                    enc.applied.push(format!("MF_MT_MPEG2_PROFILE={p}"));
                    ok = true;
                    break;
                }
                Err(e) => {
                    enc.rejected.push(format!("MF_MT_MPEG2_PROFILE={p}: {}", e.message()));
                    last_err = Some(e);
                }
            }
        }
        if !ok {
            return Err(last_err.unwrap());
        }

        // Input: first NV12 type the MFT offers, with our geometry.
        let mut i = 0;
        loop {
            let t = unsafe { enc.transform.GetInputAvailableType(0, i)? };
            i += 1;
            if unsafe { t.GetGUID(&MF_MT_SUBTYPE)? } != MFVideoFormat_NV12 {
                continue;
            }
            unsafe {
                t.SetUINT64(&MF_MT_FRAME_SIZE, pack(cfg.width, cfg.height))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pack(cfg.fps, 1))?;
                enc.transform.SetInputType(0, &t, 0)?;
            }
            break;
        }

        enc.refresh_output_info()?;
        unsafe {
            enc.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            enc.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            enc.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(enc)
    }

    fn set_codec(&mut self, label: &str, key: &GUID, v: VARIANT) {
        let Some(c) = &self.codec else {
            self.rejected.push(format!("{label}: no ICodecAPI"));
            return;
        };
        match unsafe { c.SetValue(key, &v) } {
            Ok(()) => self.applied.push(label.into()),
            Err(e) => self.rejected.push(format!("{label}: {}", e.message())),
        }
    }

    fn refresh_output_info(&mut self) -> Result<()> {
        let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
        self.provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        self.out_buf_size = info.cbSize.max(1 << 20);
        if let Ok(t) = unsafe { self.transform.GetOutputCurrentType(0) } {
            let mut size = 0;
            if unsafe { t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.map(|s| size = s).is_ok() && size > 0 {
                let mut buf = vec![0u8; size as usize];
                if unsafe { t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None) }.is_ok() {
                    self.sequence_header = Some(buf);
                }
            }
        }
        Ok(())
    }

    pub fn force_keyframe(&mut self) -> bool {
        self.codec
            .as_ref()
            .map(|c| unsafe { c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) }.is_ok())
            .unwrap_or(false)
    }

    /// Blocking wait for the next async-MFT event.
    pub fn next_event(&self) -> Result<Event> {
        let ev = unsafe { self.events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
        let t = unsafe { ev.GetType()? };
        Ok(match MF_EVENT_TYPE(t as i32) {
            METransformNeedInput => Event::NeedInput,
            METransformHaveOutput => Event::HaveOutput,
            other => Event::Other(other.0),
        })
    }

    /// Submit an NV12 texture. The buffer wraps the GPU surface directly
    /// (MFCreateDXGISurfaceBuffer): no system-memory copy of the frame.
    pub fn submit(&self, nv12: &ID3D11Texture2D, time_100ns: i64, dur_100ns: i64) -> Result<()> {
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12, 0, false)?;
            // The DXGI buffer reports length 0 until set; encoders require it.
            if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                let len = b2.GetContiguousLength()?;
                buffer.SetCurrentLength(len)?;
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time_100ns)?;
            sample.SetSampleDuration(dur_100ns)?;
            self.transform.ProcessInput(0, &sample, 0)
        }
    }

    pub fn collect(&mut self) -> Result<Option<EncodedFrame>> {
        let sample = if self.provides_samples {
            None
        } else {
            unsafe {
                let s = MFCreateSample()?;
                let b = MFCreateMemoryBuffer(self.out_buf_size)?;
                s.AddBuffer(&b)?;
                Some(s)
            }
        };
        let mut db = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0;
        let r = unsafe { self.transform.ProcessOutput(0, &mut db, &mut status) };
        let [mut d] = db;
        let sample = unsafe { ManuallyDrop::take(&mut d.pSample) };
        unsafe { ManuallyDrop::drop(&mut d.pEvents) };
        if let Err(e) = r {
            if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                let t = unsafe { self.transform.GetOutputAvailableType(0, 0)? };
                unsafe { self.transform.SetOutputType(0, &t, 0)? };
                self.refresh_output_info()?;
                return Ok(None);
            }
            return Err(e);
        }
        let Some(sample) = sample else { return Ok(None) };
        unsafe {
            let time = sample.GetSampleTime().unwrap_or(0);
            let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut p = std::ptr::null_mut();
            let mut len = 0;
            buf.Lock(&mut p, None, Some(&mut len))?;
            // Compressed bitstream only (a few KB) -- never raw frames.
            let data = std::slice::from_raw_parts(p, len as usize).to_vec();
            buf.Unlock()?;
            Ok(Some(EncodedFrame { data, time_100ns: time, keyframe }))
        }
    }

    pub fn shutdown(&self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        // An activation object cannot be re-activated after this; callers
        // re-enumerate for a fresh one.
        unsafe {
            let _ = self.activate.ShutdownObject();
        }
    }
}
