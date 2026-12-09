//! Hardware H.264 encoder: a Media Foundation Transform selected on a given
//! adapter (MFTEnum2 + MFT_ENUM_ADAPTER_LUID), driven asynchronously and fed
//! D3D11 NV12 surfaces directly (MFCreateDXGISurfaceBuffer: no CPU copy).

use std::mem::ManuallyDrop;

use windows::core::{Interface, Result, GUID, PWSTR};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

use core_capture::Gpu;

use crate::profile::Profile;

/// MF event type values we act on.
pub const ME_TRANSFORM_NEED_INPUT: u32 = METransformNeedInput.0 as u32;
pub const ME_TRANSFORM_HAVE_OUTPUT: u32 = METransformHaveOutput.0 as u32;
pub const ME_TRANSFORM_DRAIN_COMPLETE: u32 = METransformDrainComplete.0 as u32;

pub struct EncoderCandidate {
    pub name: String,
    pub activate: IMFActivate,
}

/// Hardware H.264 encoders bound to the adapter with `luid`, best first.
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

/// eAVEncH264VProfile candidates per profile. Some drivers reject
/// ConstrainedBase (256) yet emit constraint_set1 for plain Base (66); the
/// bitstream verifier decides which actually happened.
fn mf_profile_values(p: Profile) -> &'static [i32] {
    match p {
        Profile::ConstrainedBaseline => &[eAVEncH264VProfile_ConstrainedBase.0, eAVEncH264VProfile_Base.0],
        Profile::High => &[eAVEncH264VProfile_High.0],
        Profile::Main => &[eAVEncH264VProfile_Main.0],
    }
}

#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    /// Encoder GOP length in frames (natural IDR cadence).
    pub gop: u32,
    pub profile: Profile,
    /// CODECAPI_AVEncCommonQualityVsSpeed (0 = fastest, 100 = best quality);
    /// `None` leaves the vendor default.
    pub quality_vs_speed: Option<u32>,
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

/// Signal BT.709 primaries/matrix/transfer and studio range in the media
/// type so the MFT writes a matching VUI colour description.
unsafe fn set_color(t: &IMFMediaType) -> Result<()> {
    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
    Ok(())
}

pub struct EncodedSample {
    pub data: Vec<u8>,
    pub time_100ns: i64,
    pub clean_point: bool,
}

/// Blocking handle on the MFT's event queue, used from a dedicated thread.
pub struct EventSource(IMFMediaEventGenerator);
// SAFETY: async MFT event generators are free-threaded.
unsafe impl Send for EventSource {}

impl EventSource {
    /// Blocks until the next event; returns its MediaEventType.
    pub fn next(&self) -> Result<u32> {
        let ev = unsafe { self.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))? };
        unsafe { ev.GetType() }
    }
}

pub struct Encoder {
    transform: IMFTransform,
    codec: Option<ICodecAPI>,
    provides_samples: bool,
    out_buf_size: u32,
    pub name: String,
    pub config: EncoderConfig,
    /// MF_MT_MPEG_SEQUENCE_HEADER (Annex-B SPS+PPS) if the MFT exposes it.
    pub sequence_header: Option<Vec<u8>>,
    pub applied: Vec<String>,
    pub rejected: Vec<String>,
    activate: IMFActivate,
    _manager: IMFDXGIDeviceManager,
    shut_down: bool,
}

// SAFETY: hardware MFTs are free-threaded once MF_TRANSFORM_ASYNC_UNLOCK is set;
// the pipeline uses one Encoder from one thread at a time.
unsafe impl Send for Encoder {}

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
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager)? };
        let manager = manager.unwrap();
        unsafe {
            manager.ResetDevice(&gpu.device, token)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        }
        let codec: Option<ICodecAPI> = transform.cast().ok();
        let mut enc = Encoder {
            transform,
            codec,
            provides_samples: false,
            out_buf_size: 0,
            name: cand.name.clone(),
            config: cfg.clone(),
            sequence_header: None,
            applied: vec![],
            rejected: vec![],
            activate: cand.activate.clone(),
            _manager: manager,
            shut_down: false,
        };
        let r = enc.configure(cfg);
        if r.is_err() {
            enc.shutdown();
        }
        r.map(|_| enc)
    }

    fn configure(&mut self, cfg: &EncoderConfig) -> Result<()> {
        // Codec properties that must precede media-type negotiation.
        self.set_codec("AVLowLatencyMode=1", &CODECAPI_AVLowLatencyMode, VARIANT::from(true));
        self.set_codec("BPictureCount=0", &CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
        self.set_codec("RateControl=CBR", &CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32));
        self.set_codec("MeanBitRate", &CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(cfg.bitrate));
        self.set_codec("GOPSize", &CODECAPI_AVEncMPVGOPSize, VARIANT::from(cfg.gop));
        if let Some(q) = cfg.quality_vs_speed {
            self.set_codec(&format!("QualityVsSpeed={q}"), &CODECAPI_AVEncCommonQualityVsSpeed, VARIANT::from(q));
        }
        if cfg.profile == Profile::ConstrainedBaseline {
            self.set_codec("CABAC=0", &CODECAPI_AVEncH264CABACEnable, VARIANT::from(false));
        }

        // Output type first (encoder rule), trying each profile value.
        let mut last_err = None;
        let mut ok = false;
        for &p in mf_profile_values(cfg.profile) {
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
                set_color(&out)?;
            }
            match unsafe { self.transform.SetOutputType(0, &out, 0) } {
                Ok(()) => {
                    self.applied.push(format!("MF_MT_MPEG2_PROFILE={p}"));
                    ok = true;
                    break;
                }
                Err(e) => {
                    self.rejected.push(format!("MF_MT_MPEG2_PROFILE={p}: {}", e.message()));
                    last_err = Some(e);
                }
            }
        }
        if !ok {
            return Err(last_err.unwrap());
        }

        // Input: the MFT's NV12 type with our geometry and colour.
        let mut i = 0;
        loop {
            let t = unsafe { self.transform.GetInputAvailableType(0, i)? };
            i += 1;
            if unsafe { t.GetGUID(&MF_MT_SUBTYPE)? } != MFVideoFormat_NV12 {
                continue;
            }
            unsafe {
                t.SetUINT64(&MF_MT_FRAME_SIZE, pack(cfg.width, cfg.height))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pack(cfg.fps, 1))?;
                set_color(&t)?;
                self.transform.SetInputType(0, &t, 0)?;
            }
            break;
        }

        self.refresh_output_info()?;
        unsafe {
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(())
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
            if let Ok(size) = unsafe { t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) } {
                if size > 0 {
                    let mut buf = vec![0u8; size as usize];
                    if unsafe { t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None) }.is_ok() {
                        self.sequence_header = Some(buf);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn events(&self) -> Result<EventSource> {
        Ok(EventSource(self.transform.cast()?))
    }

    /// Ask the MFT to make the next input frame an IDR.
    pub fn force_keyframe(&self) -> bool {
        self.codec
            .as_ref()
            .is_some_and(|c| unsafe { c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) }.is_ok())
    }

    /// Submit an NV12 texture (wrapped, not copied).
    pub fn submit(&self, nv12: &ID3D11Texture2D, time_100ns: i64, dur_100ns: i64) -> Result<()> {
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12, 0, false)?;
            // DXGI buffers report length 0 until set; encoders require it.
            if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                buffer.SetCurrentLength(b2.GetContiguousLength()?)?;
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time_100ns)?;
            sample.SetSampleDuration(dur_100ns)?;
            self.transform.ProcessInput(0, &sample, 0)
        }
    }

    /// Collect one output sample after METransformHaveOutput.
    pub fn collect(&mut self) -> Result<Option<EncodedSample>> {
        let sample = if self.provides_samples {
            None
        } else {
            unsafe {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.out_buf_size)?)?;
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
            let clean_point = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut p = std::ptr::null_mut();
            let mut len = 0;
            buf.Lock(&mut p, None, Some(&mut len))?;
            // Compressed bitstream only (kilobytes) -- never raw frames.
            let data = std::slice::from_raw_parts(p, len as usize).to_vec();
            buf.Unlock()?;
            Ok(Some(EncodedSample { data, time_100ns: time, clean_point }))
        }
    }

    /// Stop streaming and release the MFT. Unblocks any thread waiting in
    /// [`EventSource::next`] (it returns MF_E_SHUTDOWN).
    pub fn shutdown(&mut self) {
        if std::mem::replace(&mut self.shut_down, true) {
            return;
        }
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
            // An activation object cannot be re-activated after this; callers
            // re-enumerate for a fresh one.
            let _ = self.activate.ShutdownObject();
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}
