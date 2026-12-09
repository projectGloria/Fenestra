//! The host video pipeline: WGC capture -> VideoProcessor (BGRA -> NV12) ->
//! hardware H.264 MFT, on one dedicated thread, emitting Annex-B access units
//! with SPS+PPS before every IDR.
//!
//! Lifecycle:
//! * [`VideoPipeline::new`] builds the *warm* state: D3D11 device, selected
//!   hardware MFT, WGC frame pool + session, VideoProcessor and NV12 ring. No
//!   frame has flowed yet (this is the RAM "warm baseline" point).
//! * [`VideoPipeline::start`] runs session-start bitstream verification
//!   (a short synthetic burst whose emitted SPS/PPS/slices are parsed; a
//!   violation walks the profile fallback chain), then starts capture.
//! * Frames are paced and HDR-filtered at the capture boundary; the encoder
//!   pulls the newest frame each time it asks for input. Static content is
//!   re-submitted at `refresh_interval` so IDR requests are always honoured.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use core_capture::wgc::CaptureOptions;
use core_capture::{gpu, Capture, CaptureSource, CaptureStats, ConvertError, Converter, Gpu};
use windows::core::{Interface, Result};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_LITE, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::encoder::{self, Encoder, EncoderConfig, ME_TRANSFORM_HAVE_OUTPUT, ME_TRANSFORM_NEED_INPUT};
use crate::keyframe::KeyframePolicy;
use crate::profile::{Preset, Profile};
use crate::rate::RateGovernor;
use crate::verify::{self, ParamSets, StreamVerifier, Verdict};

const RING: usize = 4;

#[derive(Clone, Debug)]
pub struct PipelineConfig {
    /// LUID of the adapter that converts and encodes.
    pub adapter_luid: i64,
    pub source: CaptureSource,
    pub preset: Preset,
    /// First profile to try; later entries of [`Profile::CHAIN`] are fallbacks.
    pub profile: Profile,
    pub cursor: bool,
    /// Periodic IDR safety net (spec: 3-5 s).
    pub idr_period: Duration,
    /// PLI/FIR coalescing: at most one forced IDR per this interval.
    pub idr_min_gap: Duration,
    /// Re-encode the last frame this often when the source is static.
    pub refresh_interval: Duration,
    /// Access units checked by the live verifier after each encoder start.
    pub verify_window: u64,
    /// Capture pool format. Always BGRA8 in production; FP16 is only for
    /// exercising the HDR rejection path.
    pub pixel_format: DirectXPixelFormat,
    /// Encoder quality/speed trade-off (see [`EncoderConfig::quality_vs_speed`]).
    pub quality_vs_speed: Option<u32>,
}

impl PipelineConfig {
    pub fn new(adapter_luid: i64, source: CaptureSource, preset: Preset) -> Self {
        Self {
            adapter_luid,
            source,
            preset,
            profile: Profile::ConstrainedBaseline,
            cursor: true,
            idr_period: Duration::from_secs(4),
            idr_min_gap: Duration::from_millis(500),
            refresh_interval: Duration::from_secs(1),
            verify_window: 120,
            pixel_format: DirectXPixelFormat::B8G8R8A8UIntNormalized,
            quality_vs_speed: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct EncodedAu {
    /// Annex-B; IDR access units always start with SPS and PPS.
    pub data: Vec<u8>,
    /// Presentation time since pipeline start, 100 ns units.
    pub pts_100ns: i64,
    pub keyframe: bool,
    pub profile: Profile,
}

#[derive(Clone, Debug)]
pub enum PipelineEvent {
    Au(EncodedAu),
    /// A (new) encoder instance is live with this configuration.
    EncoderStarted { name: String, profile: Profile, preset: Preset },
    /// Emitted-bitstream verification failed; falling back down the chain.
    ProfileRejected { profile: Profile, reason: String },
    /// The captured window closed / monitor disappeared.
    SourceClosed,
    /// The source delivers non-SDR (HDR / FP16 / 10-bit) surfaces, which are
    /// rejected before conversion (spec §2.C): no video will flow until the
    /// source is SDR again. Emitted once per pipeline; `format` is the
    /// DXGI_FORMAT of the first rejected surface.
    NonSdrSource { format: i32 },
    Error(String),
}

#[derive(Clone, Debug, Default)]
pub struct PipelineStats {
    pub encoder: String,
    pub profile: Option<Profile>,
    pub preset: Option<Preset>,
    pub frames_converted: u64,
    pub frames_resubmitted: u64,
    pub convert_rejected_non_sdr: u64,
    pub aus: u64,
    pub bytes: u64,
    pub idrs: u64,
    pub forced_idrs: u64,
    pub keyframe_requests: u64,
    pub param_sets_prepended: u64,
    pub vui_rewritten: u64,
    pub rate_stepdowns: u32,
    pub encoder_restarts: u64,
    pub capture: CaptureStats,
    pub converter_rebuilds: u32,
    /// Readback of the VideoProcessor output colour space bitfield.
    pub output_color_space: Option<u32>,
    pub codecapi_applied: Vec<String>,
    pub codecapi_rejected: Vec<String>,
    /// Submit -> output latency samples (ms), most recent up to 4096.
    pub latencies_ms: Vec<f32>,
}

impl PipelineStats {
    pub fn latency_pct(&self, p: f64) -> f64 {
        let mut v = self.latencies_ms.clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v.get(((v.len() as f64 - 1.0) * p).round() as usize).map(|x| *x as f64).unwrap_or(f64::NAN)
    }
}

enum Msg {
    Frame,
    Enc { gen: u64, ev: u32 },
    EncDead { gen: u64 },
    Keyframe,
    SetPreset(Preset),
    Start(Sender<std::result::Result<Profile, String>>),
    Stop,
}

pub struct VideoPipeline {
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
    stats: Arc<Mutex<PipelineStats>>,
}

impl VideoPipeline {
    /// Build the warm pipeline (blocks until ready). No frames flow yet.
    pub fn new(cfg: PipelineConfig, sink: impl FnMut(PipelineEvent) + Send + 'static) -> std::result::Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let stats = Arc::new(Mutex::new(PipelineStats::default()));
        let (tx2, stats2) = (tx.clone(), stats.clone());
        let thread = std::thread::Builder::new()
            .name("fenestra-video".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
                }
                match Worker::new(cfg, tx2, rx, stats2, Box::new(sink)) {
                    Ok(mut w) => {
                        let _ = ready_tx.send(Ok(()));
                        w.run();
                        drop(w);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
                unsafe {
                    let _ = MFShutdown();
                    CoUninitialize();
                }
            })
            .map_err(|e| e.to_string())?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self { tx, thread: Some(thread), stats }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("video thread died".into()),
        }
    }

    /// Verify the emitted bitstream (falling back down the profile chain if
    /// needed), then start capture. Returns the verified profile.
    pub fn start(&self) -> std::result::Result<Profile, String> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Msg::Start(tx)).map_err(|_| "pipeline stopped")?;
        rx.recv().map_err(|_| "pipeline stopped".to_string())?
    }

    /// On-demand IDR (PLI/FIR or late joiner), coalesced.
    pub fn request_keyframe(&self) {
        let _ = self.tx.send(Msg::Keyframe);
    }

    pub fn set_preset(&self, p: Preset) {
        let _ = self.tx.send(Msg::SetPreset(p));
    }

    pub fn stats(&self) -> PipelineStats {
        self.stats.lock().unwrap().clone()
    }

    /// Stop, tear everything down and return the final statistics.
    pub fn stop(mut self) -> PipelineStats {
        self.shutdown();
        self.stats()
    }

    fn shutdown(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Active {
    enc: Encoder,
    gen: u64,
    events: Option<JoinHandle<()>>,
    verifier: StreamVerifier,
    params: ParamSets,
}

struct Worker {
    cfg: PipelineConfig,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    stats: Arc<Mutex<PipelineStats>>,
    sink: Box<dyn FnMut(PipelineEvent) + Send>,
    gpu: Gpu,
    capture: Capture,
    conv: Converter,
    ring: Vec<ID3D11Texture2D>,
    ring_next: usize,
    last_slot: Option<usize>,
    active: Option<Active>,
    next_gen: u64,
    profile: Profile,
    preset: Preset,
    need: u32,
    /// Output older than this pts is preflight leftovers: never emitted.
    live_from_pts: i64,
    /// Force an IDR on the next submit (first live frame after preflight).
    force_next: bool,
    policy: KeyframePolicy,
    governor: RateGovernor,
    t0: Instant,
    last_pts: i64,
    last_submit: Option<Instant>,
    inflight: Vec<(i64, Instant)>,
    started: bool,
}

impl Worker {
    fn new(
        cfg: PipelineConfig,
        tx: Sender<Msg>,
        rx: Receiver<Msg>,
        stats: Arc<Mutex<PipelineStats>>,
        sink: Box<dyn FnMut(PipelineEvent) + Send>,
    ) -> std::result::Result<Self, String> {
        let s = |e: windows::core::Error| e.message().to_string();
        let adapter = gpu::adapters()
            .map_err(s)?
            .into_iter()
            .find(|a| a.luid == cfg.adapter_luid)
            .ok_or("adapter not found")?;
        let gpu = Gpu::new(&adapter).map_err(s)?;
        let preset = cfg.preset;
        let notify_tx = Mutex::new(tx.clone());
        let mut capture = Capture::new(
            &gpu,
            cfg.source,
            CaptureOptions { fps: preset.fps, cursor: cfg.cursor, pixel_format: cfg.pixel_format, buffers: 2, min_update_interval: None },
            move || {
                let _ = notify_tx.lock().unwrap().send(Msg::Frame);
            },
        )
        .map_err(|e| format!("capture: {}", e.message()))?;
        let _ = &mut capture;
        let mut conv = Converter::new(&gpu, preset.width, preset.height).map_err(s)?;
        conv.prepare(capture.initial_size.0, capture.initial_size.1).map_err(s)?;
        let ring = make_ring(&gpu, preset).map_err(s)?;
        let mut w = Worker {
            policy: KeyframePolicy::new(cfg.idr_period, cfg.idr_min_gap),
            governor: RateGovernor::new(preset.bitrate, Instant::now()),
            profile: cfg.profile,
            preset,
            cfg,
            tx,
            rx,
            stats,
            sink,
            gpu,
            capture,
            conv,
            ring,
            ring_next: 0,
            last_slot: None,
            active: None,
            next_gen: 0,
            need: 0,
            live_from_pts: 0,
            force_next: false,
            t0: Instant::now(),
            last_pts: -1,
            last_submit: None,
            inflight: Vec::new(),
            started: false,
        };
        w.open_encoder_with_fallback()?;
        w.publish_stats();
        Ok(w)
    }

    /// Create an encoder for `self.profile`, walking the chain on failure.
    fn open_encoder_with_fallback(&mut self) -> std::result::Result<(), String> {
        let mut last = String::new();
        let chain: Vec<Profile> = std::iter::once(self.profile).chain(self.profile.fallbacks()).collect();
        for p in chain {
            match self.open_encoder(p) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last = format!("{p:?}: {}", e.message());
                    (self.sink)(PipelineEvent::ProfileRejected { profile: p, reason: format!("encoder refused: {}", e.message()) });
                }
            }
        }
        Err(format!("no hardware H.264 encoder accepted any profile ({last})"))
    }

    fn open_encoder(&mut self, profile: Profile) -> Result<()> {
        self.close_encoder();
        let cands = encoder::enumerate(self.gpu.luid)?;
        let mut last_err = windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "no hardware H.264 MFT on this adapter");
        for cand in &cands {
            let cfg = EncoderConfig {
                width: self.preset.width,
                height: self.preset.height,
                fps: self.preset.fps,
                bitrate: self.preset.bitrate,
                gop: self.preset.fps * self.cfg.idr_period.as_secs().max(1) as u32,
                profile,
                quality_vs_speed: self.cfg.quality_vs_speed,
            };
            match Encoder::new(&self.gpu, cand, &cfg) {
                Ok(enc) => {
                    let gen = self.next_gen;
                    self.next_gen += 1;
                    let es = enc.events()?;
                    let tx = self.tx.clone();
                    let events = std::thread::Builder::new()
                        .name("fenestra-mft-events".into())
                        .spawn(move || loop {
                            match es.next() {
                                Ok(ev) => {
                                    if tx.send(Msg::Enc { gen, ev }).is_err() {
                                        break;
                                    }
                                }
                                Err(_) => {
                                    let _ = tx.send(Msg::EncDead { gen });
                                    break;
                                }
                            }
                        })
                        .ok();
                    let mut params = ParamSets::default();
                    if let Some(sh) = &enc.sequence_header {
                        params.learn(sh);
                    }
                    {
                        let mut st = self.stats.lock().unwrap();
                        st.encoder = enc.name.clone();
                        st.codecapi_applied = enc.applied.clone();
                        st.codecapi_rejected = enc.rejected.clone();
                        st.profile = Some(profile);
                        st.preset = Some(self.preset);
                    }
                    (self.sink)(PipelineEvent::EncoderStarted { name: enc.name.clone(), profile, preset: self.preset });
                    self.active = Some(Active {
                        enc,
                        gen,
                        events,
                        verifier: StreamVerifier::new(profile, self.cfg.verify_window),
                        params,
                    });
                    self.profile = profile;
                    self.need = 0;
                    self.inflight.clear();
                    self.policy.reset();
                    return Ok(());
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    fn close_encoder(&mut self) {
        if let Some(mut a) = self.active.take() {
            a.enc.shutdown();
            drop(a.enc);
            if let Some(h) = a.events {
                // Shutdown makes GetEvent fail; give the thread a moment, then detach.
                let until = Instant::now() + Duration::from_secs(1);
                while !h.is_finished() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(2));
                }
                if h.is_finished() {
                    let _ = h.join();
                }
            }
            self.stats.lock().unwrap().encoder_restarts += 1;
        }
    }

    fn publish_stats(&self) {
        let mut st = self.stats.lock().unwrap();
        st.capture = self.capture.stats();
        st.converter_rebuilds = self.conv.rebuilds;
        st.output_color_space = self.conv.output_color_space();
        st.keyframe_requests = self.policy.requests;
        st.forced_idrs = self.policy.forced;
        if let Some(a) = &self.active {
            st.param_sets_prepended = a.params.prepended;
            st.vui_rewritten = a.params.vui_rewritten;
        }
        st.rate_stepdowns = self.governor.stepdowns;
    }

    fn pts_now(&mut self, at: Instant) -> i64 {
        let mut pts = at.saturating_duration_since(self.t0).as_nanos() as i64 / 100;
        if pts <= self.last_pts {
            pts = self.last_pts + 1;
        }
        self.last_pts = pts;
        pts
    }

    fn submit(&mut self, slot: usize, at: Instant) -> Result<()> {
        let now = Instant::now();
        let force = self.policy.take_force(now) | std::mem::take(&mut self.force_next);
        let pts = self.pts_now(at);
        let dur = 10_000_000 / self.preset.fps as i64;
        let a = self.active.as_ref().unwrap();
        if force {
            a.enc.force_keyframe();
        }
        a.enc.submit(&self.ring[slot], pts, dur)?;
        self.inflight.push((pts, now));
        if self.inflight.len() > 64 {
            self.inflight.remove(0);
        }
        self.last_submit = Some(now);
        self.need -= 1;
        Ok(())
    }

    /// Feed the encoder while it wants input and we have something to give.
    fn feed(&mut self) -> Result<()> {
        while self.need > 0 && self.active.is_some() {
            let now = Instant::now();
            if self.started {
                if let Some(frame) = self.capture.take() {
                    let slot = self.ring_next;
                    match self.conv.blit(&frame.texture, frame.content_size, &self.ring[slot]) {
                        Ok(()) => {
                            self.ring_next = (slot + 1) % RING;
                            self.last_slot = Some(slot);
                            drop(frame);
                            self.stats.lock().unwrap().frames_converted += 1;
                            self.submit(slot, now)?;
                            continue;
                        }
                        Err(ConvertError::NotSdr(_)) => {
                            self.stats.lock().unwrap().convert_rejected_non_sdr += 1;
                            continue;
                        }
                        Err(ConvertError::Win(e)) => return Err(e),
                    }
                }
            }
            let since = self.last_submit.map(|t| now.duration_since(t));
            let stale = since.is_none_or(|d| d >= self.cfg.refresh_interval);
            // An owed IDR rides the next captured frame; only static content
            // (no frame for a full interval) needs the last frame repeated.
            let frame_interval = Duration::from_secs(1) / self.preset.fps.max(1);
            let idr_now = self.policy.owed(now) && since.is_none_or(|d| d >= frame_interval);
            match self.last_slot {
                Some(slot) if stale || idr_now => {
                    self.stats.lock().unwrap().frames_resubmitted += 1;
                    self.submit(slot, now)?;
                }
                _ => break,
            }
        }
        Ok(())
    }

    /// Deadline for the next unprompted wake-up (refresh / owed IDR).
    fn wake_at(&self) -> Option<Instant> {
        if self.need == 0 || self.last_slot.is_none() {
            return None;
        }
        let refresh = self.last_submit.map(|t| t + self.cfg.refresh_interval);
        let frame_interval = Duration::from_secs(1) / self.preset.fps.max(1);
        let idr = self
            .policy
            .next_deadline(Instant::now())
            .map(|d| self.last_submit.map_or(d, |t| d.max(t + frame_interval)));
        match (refresh, idr) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn on_output(&mut self) -> Result<Option<EncodedAu>> {
        let a = self.active.as_mut().unwrap();
        let Some(s) = a.enc.collect()? else { return Ok(None) };
        if s.time_100ns < self.live_from_pts {
            a.params.learn(&s.data);
            return Ok(None);
        }
        let now = Instant::now();
        if let Some(i) = self.inflight.iter().position(|(t, _)| *t == s.time_100ns) {
            let (_, at) = self.inflight.remove(i);
            let mut st = self.stats.lock().unwrap();
            if st.latencies_ms.len() >= 4096 {
                st.latencies_ms.remove(0);
            }
            st.latencies_ms.push(now.duration_since(at).as_secs_f32() * 1000.0);
        }
        let idr = verify::is_idr(&s.data);
        let data = a.params.fix(s.data);
        if idr {
            self.policy.on_idr(now);
        }
        let verdict = a.verifier.observe(&data);
        let len = data.len();
        {
            let mut st = self.stats.lock().unwrap();
            st.aus += 1;
            st.bytes += len as u64;
            st.idrs += idr as u64;
        }
        if let Some(Verdict::Violation(reason)) = verdict {
            let profile = self.profile;
            (self.sink)(PipelineEvent::ProfileRejected { profile, reason });
            self.fallback_after(profile).map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e))?;
            return Ok(None);
        }
        if let Some(next_preset) = self.governor.observe(len, now, self.preset) {
            self.apply_preset(next_preset)?;
        }
        Ok(Some(EncodedAu { data, pts_100ns: s.time_100ns, keyframe: idr, profile: self.profile }))
    }

    fn apply_preset(&mut self, p: Preset) -> Result<()> {
        let dims_changed = p.width != self.preset.width || p.height != self.preset.height;
        self.preset = p;
        if dims_changed {
            self.conv = Converter::new(&self.gpu, p.width, p.height)?;
            self.ring = make_ring(&self.gpu, p)?;
            self.ring_next = 0;
            self.last_slot = None;
        }
        self.capture.set_fps(p.fps);
        self.open_encoder(self.profile)
    }

    fn fallback_after(&mut self, rejected: Profile) -> std::result::Result<(), String> {
        let Some(next) = rejected.fallbacks().next() else {
            return Err(format!("profile chain exhausted ({rejected:?} rejected)"));
        };
        self.profile = next;
        self.open_encoder_with_fallback()
    }

    /// Handle one message. Returns false to stop.
    fn handle(&mut self, msg: Msg, emit: bool) -> Result<bool> {
        match msg {
            Msg::Enc { gen, ev } if self.active.as_ref().is_some_and(|a| a.gen == gen) => match ev {
                ME_TRANSFORM_NEED_INPUT => self.need += 1,
                ME_TRANSFORM_HAVE_OUTPUT => {
                    if let Some(au) = self.on_output()? {
                        if emit {
                            (self.sink)(PipelineEvent::Au(au));
                        }
                    }
                }
                _ => {}
            },
            Msg::Enc { .. } => {}
            Msg::EncDead { gen } if self.active.as_ref().is_some_and(|a| a.gen == gen) => {
                return Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "encoder event queue died"));
            }
            Msg::EncDead { .. } | Msg::Frame => {}
            Msg::Keyframe => self.policy.request(),
            Msg::SetPreset(p) if p != self.preset => {
                self.governor.reset(p.bitrate, Instant::now());
                self.apply_preset(p)?;
            }
            Msg::SetPreset(_) => {}
            Msg::Start(reply) => {
                let r = self.preflight();
                if r.is_ok() {
                    if let Err(e) = self.capture.start() {
                        let _ = reply.send(Err(format!("capture start: {}", e.message())));
                        return Ok(true);
                    }
                    self.started = true;
                    // The vendor MFTs wait on internal timers; at the default
                    // 15.6 ms tick (per-process on Win11) Intel QSV
                    // quantises every frame to one tick (~100 fps ceiling
                    // measured, vs ~170 at 1 ms). Held only while streaming.
                    unsafe { windows::Win32::Media::timeBeginPeriod(1) };
                }
                let _ = reply.send(r);
            }
            Msg::Stop => return Ok(false),
        }
        Ok(true)
    }

    /// Session-start verification: encode a short synthetic motion burst and
    /// parse what the MFT actually emits; fall back down the chain on
    /// violation. Output is discarded.
    fn preflight(&mut self) -> std::result::Result<Profile, String> {
        let s = |e: windows::core::Error| e.message().to_string();
        let (w, h) = (self.preset.width, self.preset.height);
        let src = self.gpu.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET).map_err(s)?;
        let mut rtv = None;
        unsafe { self.gpu.device.CreateRenderTargetView(&src, None, Some(&mut rtv)) }.map_err(s)?;
        let rtv = rtv.unwrap();
        let ctx1: ID3D11DeviceContext1 = self.gpu.context.cast().map_err(s)?;
        const FRAMES: u32 = 12;
        'attempt: for _ in 0..Profile::CHAIN.len() {
            let gen = self.active.as_ref().map(|a| a.gen);
            let mut stats = crate::h264::StreamStats::default();
            let (mut sent, deadline) = (0u32, Instant::now() + Duration::from_secs(3));
            // NEED_INPUT events that arrived while warm (before start()) were
            // banked in self.need: spend them first, they will not repeat.
            let mut banked = std::mem::take(&mut self.need);
            while stats.access_units < FRAMES as u64 && Instant::now() < deadline {
                let msg = if banked > 0 {
                    banked -= 1;
                    Msg::Enc { gen: gen.unwrap_or_default(), ev: ME_TRANSFORM_NEED_INPUT }
                } else {
                    match self.rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(m) => m,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => return Err("disconnected".into()),
                    }
                };
                match msg {
                    Msg::Enc { gen: g, ev } if Some(g) == gen => match ev {
                        ME_TRANSFORM_NEED_INPUT if sent < FRAMES => {
                            // Moving bars: guarantees P-slices (and would expose B-frames).
                            let x = (sent as i32 * 97) % w as i32;
                            unsafe {
                                ctx1.ClearView(&rtv, &[0.1, 0.2, 0.3, 1.0], None);
                                let r = windows::Win32::Foundation::RECT { left: x, top: 0, right: x + 160, bottom: h as i32 };
                                ctx1.ClearView(&rtv, &[0.9, 0.6, 0.1, 1.0], Some(&[r]));
                            }
                            let slot = self.ring_next;
                            self.ring_next = (slot + 1) % RING;
                            self.conv.blit(&src, (w, h), &self.ring[slot]).map_err(|e| e.to_string())?;
                            let pts = self.pts_now(Instant::now());
                            let a = self.active.as_ref().unwrap();
                            a.enc.submit(&self.ring[slot], pts, 10_000_000 / self.preset.fps as i64).map_err(s)?;
                            sent += 1;
                        }
                        ME_TRANSFORM_NEED_INPUT => self.need += 1,
                        ME_TRANSFORM_HAVE_OUTPUT => {
                            let a = self.active.as_mut().unwrap();
                            if let Some(out) = a.enc.collect().map_err(s)? {
                                a.params.learn(&out.data);
                                stats.observe_au(&out.data);
                            }
                        }
                        _ => {}
                    },
                    Msg::Keyframe => self.policy.request(),
                    Msg::Stop => return Err("stopped".into()),
                    _ => {}
                }
            }
            let problem = if stats.sps.is_none() {
                Some(format!("no SPS in {} preflight AUs", stats.access_units))
            } else {
                verify::check(&stats, self.profile)
            };
            match problem {
                None => {
                    // Keep the verified encoder (a second MFT instance costs
                    // driver memory that is never returned). The live stream
                    // starts with a forced IDR; preflight leftovers still in
                    // the MFT are dropped by pts.
                    self.live_from_pts = self.last_pts + 1;
                    self.force_next = true;
                    return Ok(self.profile);
                }
                Some(reason) => {
                    let p = self.profile;
                    (self.sink)(PipelineEvent::ProfileRejected { profile: p, reason });
                    self.fallback_after(p)?;
                    continue 'attempt;
                }
            }
        }
        Err("profile chain exhausted".into())
    }

    fn run(&mut self) {
        let mut last_pub = Instant::now();
        let mut non_sdr_reported = false;
        loop {
            // Always wake for the stats tick, so stats and NonSdrSource still
            // surface when no frame is ever delivered.
            let tick = last_pub + Duration::from_millis(250);
            let msg = match Some(self.wake_at().map_or(tick, |w| w.min(tick))) {
                Some(at) => match self.rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match self.rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => break,
                },
            };
            let r = match msg {
                Some(m) => self.handle(m, true),
                None => Ok(true),
            }
            .and_then(|go| {
                if go {
                    self.feed()?;
                }
                Ok(go)
            });
            match r {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    (self.sink)(PipelineEvent::Error(e.message().to_string()));
                    break;
                }
            }
            if self.capture.is_closed() {
                (self.sink)(PipelineEvent::SourceClosed);
                break;
            }
            if last_pub.elapsed() >= Duration::from_millis(250) {
                self.publish_stats();
                last_pub = Instant::now();
                let c = self.capture.stats();
                if c.hdr_rejected > 0 && !non_sdr_reported {
                    non_sdr_reported = true;
                    (self.sink)(PipelineEvent::NonSdrSource { format: c.last_rejected_format });
                }
            }
        }
        self.publish_stats();
        if self.started {
            unsafe { windows::Win32::Media::timeEndPeriod(1) };
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.close_encoder();
        // Capture, converter, ring and device drop after this.
    }
}

fn make_ring(gpu: &Gpu, p: Preset) -> Result<Vec<ID3D11Texture2D>> {
    (0..RING).map(|_| gpu.texture(p.width, p.height, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET)).collect()
}
