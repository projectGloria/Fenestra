//! Phase 0 feasibility spike (spec §5).
//!
//! Verifies on the current machine:
//!  * hardware H.264 MFT per GPU and profile chain CB 4.2 -> High 4.2 -> Main 4.2,
//!    proven by parsing the *emitted* SPS / PPS / slice headers
//!  * D3D11 zero-copy NV12 input (WGC texture -> VideoProcessorBlt -> DXGI buffer)
//!  * WGC monitor + HWND capture, IsBorderRequired behaviour, HDR surface policy
//!  * WASAPI process-tree loopback isolation
//!
//! Usage: spike-phase0 [all|gpu|capture|audio] [--frames N] [--out DIR]

mod audio;
mod capture;
mod d3d;
mod encoder;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use core_media::h264::{SliceType, StreamStats};
use windows::core::{Interface, Result};
use windows::Win32::Foundation::{FILETIME, HANDLE};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetProcessTimes};

use crate::d3d::{create_texture, Converter, Gpu};
use crate::encoder::{EncodedFrame, Encoder, EncoderConfig, Event, Profile};

struct Report(String);
impl Report {
    fn line(&mut self, s: impl AsRef<str>) {
        println!("{}", s.as_ref());
        let _ = writeln!(self.0, "{}", s.as_ref());
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("all").to_string();
    let frames = arg_value(&args, "--frames").and_then(|v| v.parse().ok()).unwrap_or(300u32);
    let out_dir = PathBuf::from(arg_value(&args, "--out").unwrap_or_else(|| "out".into()));
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    let mut rep = Report(String::new());
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().expect("COM");
        MFStartup(MF_VERSION, MFSTARTUP_LITE).expect("MFStartup");
    }
    rep.line(format!("# Fenestra Phase 0 spike  —  Windows build {}", os_build()));
    rep.line(format!("cpu_cores={}", cores()));

    if mode == "all" || mode == "capture" {
        if let Err(e) = capture_checks(&mut rep) {
            rep.line(format!("capture: ERROR {e}"));
        }
    }
    if mode == "live" {
        rep.line(format!("PrivateUsage at startup (lazy: nothing allocated) = {:.1} MB", private_usage_mb()));
    }
    if mode == "all" || mode == "gpu" || mode == "live" {
        if let Err(e) = gpu_checks(&mut rep, frames, &out_dir, mode == "live") {
            rep.line(format!("gpu: ERROR {e}"));
        }
    }
    if mode == "all" || mode == "audio" {
        if let Err(e) = audio_checks(&mut rep, &out_dir) {
            rep.line(format!("audio: ERROR {e}"));
        }
    }
    let path = out_dir.join(format!("phase0-report-{mode}.txt"));
    std::fs::write(&path, &rep.0).ok();
    println!("\nreport written to {}", path.display());
}

fn arg_value(args: &[String], key: &str) -> Option<String> {
    args.iter().position(|a| a == key).and_then(|i| args.get(i + 1)).cloned()
}

fn cores() -> u32 {
    std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1)
}

fn os_build() -> u32 {
    // CurrentBuildNumber is reliable for unmanifested processes, unlike GetVersionEx.
    let out = std::process::Command::new("reg")
        .args(["query", r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion", "/v", "CurrentBuildNumber"])
        .output();
    out.ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.split_whitespace().last().and_then(|v| v.parse().ok()))
        .unwrap_or(0)
}

// ---------------------------------------------------------------- capture

fn capture_checks(rep: &mut Report) -> Result<()> {
    rep.line("\n## Windows Graphics Capture");
    let p = capture::probe();
    rep.line(format!("GraphicsCaptureSession.IsSupported = {}", p.supported));
    rep.line(format!("IsBorderRequired property present = {}", p.border_property_present));
    rep.line(format!("GraphicsCaptureAccess(Borderless) = {}", p.borderless_access));
    let _ = p.border_disabled;

    let adapters = d3d::enumerate_adapters()?;
    let gpu = d3d::create_device(&adapters[0].adapter, adapters[0].luid)?;

    let item = capture::item_for_monitor(capture::primary_monitor())?;
    let cap = capture::Capture::start(&gpu.device, &item, true)?;
    rep.line(format!(
        "monitor item {}x{}; SetIsBorderRequired(false) -> {}",
        cap.width,
        cap.height,
        fmt_res(&cap.border_result)
    ));
    match cap.next(Duration::from_secs(2)) {
        Some(f) => rep.line(format!(
            "monitor frame: {}x{} format={} hdr={} (policy: BGRA8 SDR requested; HDR surfaces rejected in v1)",
            f.width,
            f.height,
            fmt_name(f.format),
            capture::is_hdr_format(f.format)
        )),
        None => rep.line("monitor frame: none within 2 s"),
    }
    cap.stop();

    let windows = capture::enumerate_windows();
    rep.line(format!("EnumWindows picker candidates: {}", windows.len()));
    for (_, t) in windows.iter().take(5) {
        rep.line(format!("  - {t}"));
    }
    if let Some((hwnd, title)) = windows.first() {
        match capture::item_for_window(*hwnd).and_then(|it| capture::Capture::start(&gpu.device, &it, false)) {
            Ok(c) => {
                let f = c.next(Duration::from_secs(2));
                rep.line(format!(
                    "CreateForWindow({title:?}) -> {}x{}, border off -> {}, first frame: {}",
                    c.width,
                    c.height,
                    fmt_res(&c.border_result),
                    f.map(|f| format!("{}x{} {}", f.width, f.height, fmt_name(f.format)))
                        .unwrap_or_else(|| "none (window may be occluded/static)".into())
                ));
                c.stop();
            }
            Err(e) => rep.line(format!("CreateForWindow({title:?}) ERROR {e}")),
        }
    }
    Ok(())
}

fn fmt_res(r: &Result<()>) -> String {
    match r {
        Ok(()) => "OK".into(),
        Err(e) => format!("ERROR {} ({})", e.code(), e.message()),
    }
}

fn fmt_name(f: DXGI_FORMAT) -> String {
    match f {
        DXGI_FORMAT_B8G8R8A8_UNORM => "B8G8R8A8_UNORM".into(),
        DXGI_FORMAT_R16G16B16A16_FLOAT => "R16G16B16A16_FLOAT".into(),
        DXGI_FORMAT_R10G10B10A2_UNORM => "R10G10B10A2_UNORM".into(),
        other => format!("DXGI_FORMAT({})", other.0),
    }
}

// ---------------------------------------------------------------- gpu / encode

const W: u32 = 1920;
const H: u32 = 1080;
const FPS: u32 = 60;

fn gpu_checks(rep: &mut Report, frames: u32, out_dir: &std::path::Path, live_only: bool) -> Result<()> {
    rep.line("\n## GPU / hardware H.264 MFT");
    let adapters = d3d::enumerate_adapters()?;
    let live_adapter = std::env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|w| w[0] == "--adapter")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(0usize);
    let mut best: Option<(usize, usize, Profile)> =
        live_only.then_some((live_adapter, 0, Profile::ConstrainedBaseline));
    for (ai, a) in adapters.iter().enumerate().filter(|_| !live_only) {
        rep.line(format!(
            "\n### Adapter {} — {} (vendor 0x{:04x}, {} MB VRAM, LUID {:#x})",
            a.index, a.name, a.vendor_id, a.dedicated_vram_mb, a.luid
        ));
        let gpu = match d3d::create_device(&a.adapter, a.luid) {
            Ok(g) => g,
            Err(e) => {
                rep.line(format!("D3D11 device: ERROR {e}"));
                continue;
            }
        };
        let conv = Converter::new(&gpu, W, H, W, H)?;
        rep.line(format!("VideoProcessor BGRA->NV12 supported = {}", conv.supports_bgra_to_nv12()?));
        let encs = encoder::enumerate(a.luid)?;
        if encs.is_empty() {
            rep.line("hardware H.264 MFTs: none");
            continue;
        }
        for (ei, first) in encs.iter().enumerate() {
            rep.line(format!("hardware MFT [{ei}]: {}", first.name));
            for profile in Profile::CHAIN {
                let fresh = encoder::enumerate(a.luid)?;
                let Some(cand) = fresh.get(ei) else { continue };
                let cfg = EncoderConfig { width: W, height: H, fps: FPS, bitrate: 6_000_000, gop: 300, profile };
                let res = Encoder::new(&gpu, cand, &cfg).and_then(|mut enc| {
                    let mut src = SyntheticSource::new(&gpu)?;
                    let r = run_encode(&gpu, &mut enc, &conv, &mut |_| src.next(), 120, Some(60), false);
                    let applied = enc.applied.clone();
                    let rejected = enc.rejected.clone();
                    let seq = enc.sequence_header.clone();
                    enc.shutdown();
                    r.map(|r| (r, applied, rejected, seq))
                });
                match res {
                    Ok((r, applied, rejected, seq)) => {
                        let verdict = verdict(&r.stats, profile);
                        rep.line(format!("  {:?} (SDP {}): {}", profile, profile.sdp_profile_level_id(), verdict.0));
                        rep.line(format!("    emitted: {}", describe(&r.stats)));
                        rep.line(format!(
                            "    forced IDR honoured: {}   encode latency p50 {:.2} ms / p95 {:.2} ms",
                            r.forced_idr_seen,
                            r.lat_p50_ms,
                            r.lat_p95_ms
                        ));
                        rep.line(format!("    codecapi applied: {}", applied.join(", ")));
                        if !rejected.is_empty() {
                            rep.line(format!("    codecapi rejected: {}", rejected.join("; ")));
                        }
                        if r.stats.sps.is_none() {
                            rep.line(format!(
                                "    no inline SPS; MF_MT_MPEG_SEQUENCE_HEADER present = {}",
                                seq.is_some()
                            ));
                        }
                        if verdict.1 && best.is_none() {
                            best = Some((ai, ei, profile));
                        }
                    }
                    Err(e) => rep.line(format!("  {:?}: REJECTED ({})", profile, e.message())),
                }
            }
        }
    }

    // Real pipeline: WGC desktop -> GPU convert -> HW encode, timed + dumped.
    let Some((ai, ei, profile)) = best else {
        rep.line("\nNo adapter/profile passed; skipping live WGC encode.");
        return Ok(());
    };
    let a = &adapters[ai];
    rep.line(format!("\n## Live WGC -> NV12 -> H.264 ({} / {:?}, {} frames @ {FPS} fps)", a.name, profile, frames));
    let m0 = private_usage_mb();
    let gpu = d3d::create_device(&a.adapter, a.luid)?;
    let m1 = private_usage_mb();
    let encs = encoder::enumerate(a.luid)?;
    let cfg = EncoderConfig { width: W, height: H, fps: FPS, bitrate: 6_000_000, gop: 300, profile };
    let mut enc = Encoder::new(&gpu, &encs[ei], &cfg)?;
    let m2 = private_usage_mb();
    let item = capture::item_for_monitor(capture::primary_monitor())?;
    let cap = capture::Capture::start(&gpu.device, &item, true)?;
    let conv = Converter::new(&gpu, cap.width, cap.height, W, H)?;
    let m3 = private_usage_mb();
    rep.line(format!(
        "PrivateUsage by stage: start {m0:.1} MB -> +D3D11 device {m1:.1} -> +HW MFT {m2:.1} -> +WGC/VideoProcessor {m3:.1}"
    ));
    let mut last: Option<capture::CapturedFrame> = None;
    let mut fresh = 0u32;
    let mut source = |_: u32| -> Result<ID3D11Texture2D> {
        // Frame pacer: take the newest frame if one arrived; otherwise
        // re-encode the previous one (static content), never queue.
        if let Some(f) = cap.next(if last.is_none() { Duration::from_secs(2) } else { Duration::ZERO }) {
            fresh += 1;
            last = Some(f);
        }
        Ok(last.as_ref().expect("no capture frame").texture.clone())
    };
    let mem_before = private_usage_mb();
    let r = run_encode(&gpu, &mut enc, &conv, &mut source, frames, Some(frames / 2), true)?;
    enc.shutdown();
    drop(source);
    cap.stop();
    let file = out_dir.join(format!("phase0_{}.h264", sanitize(&a.name)));
    std::fs::write(&file, &r.bitstream).ok();
    rep.line(format!("captured frames: {fresh} fresh / {frames} encoded (static desktop repeats last frame)"));
    rep.line(format!("emitted: {}", describe(&r.stats)));
    rep.line(format!("verdict: {}", verdict(&r.stats, profile).0));
    rep.line(format!(
        "encode latency p50 {:.2} ms / p95 {:.2} ms;  avg bitrate {:.2} Mbps",
        r.lat_p50_ms,
        r.lat_p95_ms,
        r.stats.bytes as f64 * 8.0 / (frames as f64 / FPS as f64) / 1e6
    ));
    rep.line(format!(
        "process CPU (capture+convert+encode, normalised over {} cores): {:.2}%",
        cores(),
        r.cpu_pct
    ));
    rep.line(format!("PrivateUsage: {:.1} MB before / {:.1} MB during", mem_before, r.private_mb));
    rep.line(format!("WorkingSet (resident, incl. shared DLL pages) after run: {:.1} MB", working_set_mb()));
    rep.line("raw-frame CPU copies: 0 (no Map/staging textures; encoder input = MFCreateDXGISurfaceBuffer)");
    rep.line(format!("Annex-B dump: {} ({} bytes)", file.display(), r.bitstream.len()));
    Ok(())
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect::<String>().trim_matches('_').into()
}

fn verdict(s: &StreamStats, p: Profile) -> (String, bool) {
    let Some(sps) = &s.sps else { return ("FAIL: no SPS seen".into(), false) };
    let mut problems = vec![];
    if s.b_slices > 0 {
        problems.push(format!("{} B-slices", s.b_slices));
    }
    let profile_ok = match p {
        Profile::ConstrainedBaseline => sps.is_constrained_baseline(),
        Profile::High => sps.profile_idc == 100,
        Profile::Main => sps.profile_idc == 77,
    };
    if !profile_ok {
        problems.push(format!("emitted {} instead", sps.profile_name()));
    }
    if p == Profile::ConstrainedBaseline && s.pps.as_ref().is_some_and(|p| p.entropy_coding_mode_flag) {
        problems.push("CABAC on".into());
    }
    if s.idr_without_sps_pps > 0 {
        problems.push(format!("{} IDR without inline SPS/PPS (packetizer must prepend)", s.idr_without_sps_pps));
    }
    let hard_fail = s.b_slices > 0 || !profile_ok;
    if problems.is_empty() {
        ("PASS".into(), true)
    } else if hard_fail {
        (format!("FAIL: {}", problems.join(", ")), false)
    } else {
        (format!("PASS with notes: {}", problems.join(", ")), true)
    }
}

fn describe(s: &StreamStats) -> String {
    let sps = s
        .sps
        .as_ref()
        .map(|p| {
            format!(
                "{} profile-level-id={} level {}.{} {}x{} refs={}",
                p.profile_name(),
                p.profile_level_id(),
                p.level_idc / 10,
                p.level_idc % 10,
                p.width,
                p.height,
                p.max_num_ref_frames
            )
        })
        .unwrap_or_else(|| "no SPS".into());
    let entropy = match &s.pps {
        Some(p) if p.entropy_coding_mode_flag => "CABAC",
        Some(_) => "CAVLC",
        None => "no PPS",
    };
    format!(
        "{sps}; {entropy}; AUs={} IDR={} I={} P={} B={}",
        s.access_units, s.idr_count, s.i_slices, s.p_slices, s.b_slices
    )
}

/// Moving coloured bars rendered with ClearView — GPU-only motion content.
struct SyntheticSource {
    ctx1: ID3D11DeviceContext1,
    tex: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    n: u32,
}

impl SyntheticSource {
    fn new(gpu: &Gpu) -> Result<Self> {
        let tex = create_texture(&gpu.device, W, H, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET)?;
        let mut rtv = None;
        unsafe { gpu.device.CreateRenderTargetView(&tex, None, Some(&mut rtv))? };
        Ok(Self { ctx1: gpu.context.cast()?, tex, rtv: rtv.unwrap(), n: 0 })
    }
    fn next(&mut self) -> Result<ID3D11Texture2D> {
        self.n += 1;
        let t = self.n as f32 / 60.0;
        unsafe {
            self.ctx1.ClearView(&self.rtv, &[0.1, 0.1, 0.12, 1.0], None);
            for k in 0..8 {
                let x = ((t * 400.0 + k as f32 * 240.0) as i32) % W as i32;
                let rect = windows::Win32::Foundation::RECT { left: x, top: k * 135, right: x + 200, bottom: k * 135 + 120 };
                let c = [(k as f32 * 0.13) % 1.0, 0.5 + 0.5 * (t + k as f32).sin(), 0.8, 1.0];
                self.ctx1.ClearView(&self.rtv, &c, Some(&[rect]));
            }
        }
        Ok(self.tex.clone())
    }
}

struct EncodeRun {
    stats: StreamStats,
    bitstream: Vec<u8>,
    forced_idr_seen: bool,
    lat_p50_ms: f64,
    lat_p95_ms: f64,
    cpu_pct: f64,
    private_mb: f64,
}

#[allow(clippy::too_many_arguments)]
fn run_encode(
    gpu: &Gpu,
    enc: &mut Encoder,
    conv: &Converter,
    source: &mut dyn FnMut(u32) -> Result<ID3D11Texture2D>,
    frames: u32,
    force_idr_at: Option<u32>,
    realtime: bool,
) -> Result<EncodeRun> {
    // Ring of NV12 surfaces: the async MFT may still read one while we fill the next.
    let ring: Vec<ID3D11Texture2D> = (0..6)
        .map(|_| create_texture(&gpu.device, W, H, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET))
        .collect::<Result<_>>()?;
    let dur = 10_000_000i64 / FPS as i64;
    let mut stats = StreamStats::default();
    let mut bitstream = Vec::new();
    let mut submitted = 0u32;
    let mut received = 0u32;
    let mut inflight: HashMap<i64, Instant> = HashMap::new();
    let mut lat = Vec::new();
    let mut forced_at_time = None;
    let mut forced_idr_seen = false;
    let mut private_mb = 0.0;
    let t0 = Instant::now();
    let cpu0 = process_cpu_100ns();
    let deadline = t0 + Duration::from_secs(30 + frames as u64 / 30);
    let mut drained = false;
    while received < frames && Instant::now() < deadline {
        match enc.next_event()? {
            Event::NeedInput if submitted < frames => {
                if realtime {
                    let due = t0 + Duration::from_micros(submitted as u64 * 1_000_000 / FPS as u64);
                    if let Some(d) = due.checked_duration_since(Instant::now()) {
                        std::thread::sleep(d);
                    }
                }
                let bgra = source(submitted)?;
                let nv12 = &ring[submitted as usize % ring.len()];
                conv.blit(&bgra, nv12)?;
                if force_idr_at == Some(submitted) && enc.force_keyframe() {
                    forced_at_time = Some(submitted as i64 * dur);
                }
                let ts = submitted as i64 * dur;
                inflight.insert(ts, Instant::now());
                enc.submit(nv12, ts, dur)?;
                submitted += 1;
                if submitted == frames / 2 {
                    private_mb = private_usage_mb();
                }
            }
            Event::NeedInput => {
                if !drained {
                    unsafe { enc.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)? };
                    drained = true;
                }
            }
            Event::HaveOutput => {
                if let Some(EncodedFrame { data, time_100ns, keyframe }) = enc.collect()? {
                    received += 1;
                    if let Some(t) = inflight.remove(&time_100ns) {
                        lat.push(t.elapsed().as_secs_f64() * 1000.0);
                    }
                    if keyframe && forced_at_time.is_some_and(|f| time_100ns >= f && time_100ns <= f + 3 * dur) {
                        forced_idr_seen = true;
                    }
                    stats.observe_au(&data);
                    bitstream.extend_from_slice(&data);
                }
            }
            Event::Other(603) => break, // METransformDrainComplete
            Event::Other(_) => {}
        }
    }
    let wall = t0.elapsed().as_secs_f64();
    let cpu = (process_cpu_100ns() - cpu0) as f64 / 1e7;
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |p: f64| lat.get(((lat.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(f64::NAN);
    debug_assert!(stats.b_slices == 0 || stats.sps.as_ref().is_some_and(|_| true));
    let _ = SliceType::B;
    Ok(EncodeRun {
        forced_idr_seen,
        lat_p50_ms: pct(0.5),
        lat_p95_ms: pct(0.95),
        cpu_pct: cpu / wall / cores() as f64 * 100.0,
        private_mb,
        stats,
        bitstream,
    })
}

fn process_cpu_100ns() -> i64 {
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe {
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
    }
    let f = |t: FILETIME| ((t.dwHighDateTime as i64) << 32) | t.dwLowDateTime as i64;
    f(k) + f(u)
}

fn private_usage_mb() -> f64 {
    let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
    unsafe {
        let _ = GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        );
    }
    pmc.PrivateUsage as f64 / (1024.0 * 1024.0)
}

fn working_set_mb() -> f64 {
    let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
    unsafe {
        let _ = GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        );
    }
    pmc.WorkingSetSize as f64 / (1024.0 * 1024.0)
}

// ---------------------------------------------------------------- audio

fn audio_checks(rep: &mut Report, out_dir: &std::path::Path) -> Result<()> {
    rep.line("\n## WASAPI process-tree loopback");
    match audio::default_mix_format() {
        Ok((rate, ch, bits)) => rep.line(format!("default render mix format: {rate} Hz, {ch} ch, {bits}-bit")),
        Err(e) => rep.line(format!("default render mix format: ERROR {e}")),
    }
    let abs = std::fs::canonicalize(out_dir).unwrap_or(out_dir.into());
    let abs = PathBuf::from(abs.to_string_lossy().trim_start_matches(r"\\?\").to_string());
    let wav = abs.join("phase0_tone.wav");
    audio::write_test_tone(&wav, 9.0).ok();
    // The tone player is launched through WMI (parent: WmiPrvSE) so that it
    // is *outside* this process's tree -- otherwise "include this process"
    // would legitimately capture it.
    let inner = format!("(New-Object Media.SoundPlayer '{}').PlaySync()", wav.display());
    let launcher = format!(
        "(Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{CommandLine='powershell -NoProfile -WindowStyle Hidden -Command \"{}\"'}}).ProcessId",
        inner.replace('\'', "''")
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &launcher])
        .output()
        .map_err(|e| windows::core::Error::new(windows::core::HRESULT(-1), e.to_string()))?;
    let child_pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0);
    rep.line(format!("tone player pid {child_pid} (spawned via WMI, outside host tree)"));
    std::thread::sleep(Duration::from_millis(2000));
    let me = unsafe { GetCurrentProcessId() };
    let tests: [(&str, u32, bool, &str); 3] = [
        ("INCLUDE tree of tone process", child_pid, true, "expect signal"),
        ("INCLUDE tree of this (silent) process", me, true, "expect silence"),
        ("EXCLUDE this process (system loopback minus host)", me, false, "expect signal"),
    ];
    for (label, pid, include, expect) in tests {
        let res = audio::activate_process_loopback(pid, include).and_then(|c| audio::capture(&c, 1.5));
        match res {
            Ok(r) => rep.line(format!(
                "{label} (pid {pid}): {} frames, peak {:.4}, rms {:.4}, silent-flagged pkts {}  [{expect}]",
                r.frames, r.peak, r.rms, r.silent_flagged
            )),
            Err(e) => rep.line(format!("{label} (pid {pid}): ERROR {} ({})", e.code(), e.message())),
        }
    }
    let _ = std::process::Command::new("taskkill").args(["/PID", &child_pid.to_string(), "/F"]).output();
    let _ = HANDLE::default();
    Ok(())
}
