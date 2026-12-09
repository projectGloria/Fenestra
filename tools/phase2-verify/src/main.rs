//! Phase 2 verification harness (spec §5 Phase 2).
//!
//!   phase2-verify probe
//!   phase2-verify run --adapter N [--source monitor|window:<title>] [--preset lan|wan]
//!                     [--seconds S] [--dump FILE] [--dump-seconds 5] [--fp16]
//!                     [--keyframe-burst-at S] [--switch-preset-at S] [--resize-window]
//!   phase2-verify colorbars --adapter N --out FILE
//!
//! Memory is PrivateUsage (GetProcessMemoryInfo); CPU is GetProcessTimes
//! normalised by logical cores; VRAM is IDXGIAdapter3::QueryVideoMemoryInfo
//! for this process (reported separately, never part of PrivateUsage).

use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use core_capture::{gpu, picker, wgc, CaptureSource, Converter, Gpu};
use core_media::encoder::{self, Encoder, EncoderConfig, ME_TRANSFORM_HAVE_OUTPUT, ME_TRANSFORM_NEED_INPUT};
use core_media::h264::StreamStats;
use core_media::{PipelineConfig, PipelineEvent, Preset, Profile, VideoPipeline};
use windows::core::Interface;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter3, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL};
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_LITE, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOMOVE, SWP_NOZORDER};

fn arg(args: &[String], key: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == key).map(|w| w[1].clone())
}
fn flag(args: &[String], key: &str) -> bool {
    args.iter().any(|a| a == key)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let idle_at_start = private_mb();
    if flag(&args, "--timer1ms") {
        unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        println!("timeBeginPeriod(1)");
    }
    let code = match args.get(1).map(String::as_str) {
        Some("probe") => probe(),
        Some("run") => run(&args, idle_at_start),
        Some("colorbars") => colorbars(&args),
        Some("residue") => residue(&args, idle_at_start),
        Some("cycles") => cycles(&args, idle_at_start),
        Some("rate") => rate(&args),
        Some("encbench") => encbench(&args),
        Some("govern") => govern(&args),
        Some("audio") => audio_check(&args),
        _ => {
            eprintln!("usage: phase2-verify probe | run ... | colorbars ...");
            2
        }
    };
    std::process::exit(code);
}

// ------------------------------------------------------------------ metrics

fn mem_counters() -> PROCESS_MEMORY_COUNTERS_EX {
    let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
    unsafe {
        let _ = GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        );
    }
    pmc
}
fn private_mb() -> f64 {
    mem_counters().PrivateUsage as f64 / 1048576.0
}
fn working_set_mb() -> f64 {
    mem_counters().WorkingSetSize as f64 / 1048576.0
}
fn cpu_100ns() -> i64 {
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe {
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
    }
    let f = |t: FILETIME| ((t.dwHighDateTime as i64) << 32) | t.dwLowDateTime as i64;
    f(k) + f(u)
}
fn cores() -> f64 {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64
}
fn vram_mb(a: &gpu::Adapter) -> (f64, f64) {
    let Ok(a3) = a.adapter.cast::<IDXGIAdapter3>() else { return (f64::NAN, f64::NAN) };
    let q = |g| {
        let mut i = Default::default();
        unsafe { a3.QueryVideoMemoryInfo(0, g, &mut i) }
            .map(|_| (i as windows::Win32::Graphics::Dxgi::DXGI_QUERY_VIDEO_MEMORY_INFO).CurrentUsage as f64 / 1048576.0)
            .unwrap_or(f64::NAN)
    };
    (q(DXGI_MEMORY_SEGMENT_GROUP_LOCAL), q(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL))
}

fn pick_adapter(args: &[String]) -> gpu::Adapter {
    let all = gpu::adapters().expect("adapters");
    let want = arg(args, "--adapter").unwrap_or_else(|| "0".into());
    let found = match want.to_lowercase().as_str() {
        "nvidia" => all.iter().find(|a| a.vendor_id == gpu::VENDOR_NVIDIA),
        "intel" => all.iter().find(|a| a.vendor_id == gpu::VENDOR_INTEL),
        "amd" => all.iter().find(|a| a.vendor_id == gpu::VENDOR_AMD),
        n => n.parse::<usize>().ok().and_then(|i| all.get(i)),
    };
    found.cloned().unwrap_or_else(|| panic!("adapter {want} not found; have {all:?}"))
}

// -------------------------------------------------------------------- probe

fn probe() -> i32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    }
    println!("WGC supported = {}, IsBorderRequired present = {}", wgc::is_supported(), wgc::border_toggle_present());
    for (i, a) in gpu::adapters().unwrap().iter().enumerate() {
        println!("adapter [{i}] {a:?}");
        for e in encoder::enumerate(a.luid).unwrap_or_default() {
            println!("    HW H.264 MFT: {}", e.name);
        }
    }
    for o in gpu::outputs().unwrap() {
        println!(
            "output {} on {}: HDR {} ({} bpc, max {:.0} nits)",
            o.device_name,
            o.adapter,
            if o.hdr_enabled { "ON" } else { "off" },
            o.bits_per_color,
            o.max_luminance
        );
    }
    println!("{} capturable windows", picker::windows().len());
    0
}

// ---------------------------------------------------------------------- run

fn run(args: &[String], idle_at_start: f64) -> i32 {
    let adapter = pick_adapter(args);
    let preset = match arg(args, "--preset").as_deref() {
        Some("wan") => Preset::WAN,
        _ => Preset::LAN,
    };
    let seconds: f64 = arg(args, "--seconds").and_then(|v| v.parse().ok()).unwrap_or(32.0);
    let dump = arg(args, "--dump");
    let dump_seconds: f64 = arg(args, "--dump-seconds").and_then(|v| v.parse().ok()).unwrap_or(5.0);
    let source_arg = arg(args, "--source").unwrap_or_else(|| "monitor".into());
    let mut target_hwnd = None;
    let source = if let Some(t) = source_arg.strip_prefix("window:") {
        let w = picker::windows()
            .into_iter()
            .find(|w| w.title.to_lowercase().contains(&t.to_lowercase()))
            .unwrap_or_else(|| panic!("no window matching {t:?}"));
        println!("source: window {:?} (pid {})", w.title, w.pid);
        target_hwnd = Some(w.hwnd);
        CaptureSource::Window(w.hwnd)
    } else if let Some(xy) = source_arg.strip_prefix("monitor-at:") {
        let (x, y) = xy.split_once(',').expect("monitor-at:x,y");
        let pt = windows::Win32::Foundation::POINT { x: x.parse().unwrap(), y: y.parse().unwrap() };
        let hm = unsafe { windows::Win32::Graphics::Gdi::MonitorFromPoint(pt, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST) };
        println!("source: monitor containing ({x},{y})");
        CaptureSource::Monitor(hm)
    } else {
        println!("source: primary monitor");
        CaptureSource::primary_monitor()
    };

    println!("adapter: {adapter:?}");
    println!("preset: {} {}x{}@{} {} kbps", preset.name, preset.width, preset.height, preset.fps, preset.bitrate / 1000);
    println!("MEM idle at clean startup: PrivateUsage {idle_at_start:.2} MB");

    let mut cfg = PipelineConfig::new(adapter.luid, source, preset);
    cfg.quality_vs_speed = arg(args, "--qvs").and_then(|v| v.parse().ok());
    if flag(args, "--fp16") {
        cfg.pixel_format = DirectXPixelFormat::R16G16B16A16Float;
        println!("capture pool format: R16G16B16A16_FLOAT (HDR rejection test)");
    }

    struct Sink {
        t0: Option<Instant>,
        dump: Vec<u8>,
        dump_until: f64,
        stats: StreamStats,
        resolutions: Vec<(u32, u32)>,
        events: Vec<String>,
    }
    let sink = Arc::new(Mutex::new(Sink {
        t0: None,
        dump: Vec::new(),
        dump_until: dump_seconds,
        stats: StreamStats::default(),
        resolutions: vec![],
        events: vec![],
    }));
    let s2 = sink.clone();
    let t_new = Instant::now();
    let pipe = match VideoPipeline::new(cfg, move |ev| {
        let mut s = s2.lock().unwrap();
        match ev {
            PipelineEvent::Au(au) => {
                let t0 = *s.t0.get_or_insert_with(Instant::now);
                if t0.elapsed().as_secs_f64() < s.dump_until {
                    s.dump.extend_from_slice(&au.data);
                }
                s.stats.observe_au(&au.data);
                if let Some(sps) = &s.stats.sps {
                    let r = (sps.width, sps.height);
                    if s.resolutions.last() != Some(&r) {
                        s.resolutions.push(r);
                    }
                }
            }
            other => {
                let line = format!("{other:?}");
                println!("event: {line}");
                s.events.push(line);
            }
        }
    }) {
        Ok(p) => p,
        Err(e) => {
            println!("FAIL: pipeline: {e}");
            return 1;
        }
    };
    std::thread::sleep(Duration::from_millis(300));
    let warm = private_mb();
    let (vram_l_warm, vram_nl_warm) = vram_mb(&adapter);
    println!(
        "MEM warm baseline (device + HW MFT + WGC pool, no frames yet; built in {:.0} ms): PrivateUsage {warm:.2} MB",
        t_new.elapsed().as_secs_f64() * 1000.0
    );

    let profile = match pipe.start() {
        Ok(p) => p,
        Err(e) => {
            println!("FAIL: start: {e}");
            return 1;
        }
    };
    println!("verified profile: {profile:?} (SDP profile-level-id {})", profile.sdp_profile_level_id());
    println!("MEM right after start() (preflight done, capture started): PrivateUsage {:.2} MB", private_mb());
    let mut mem_trace = vec![];

    let t_start = Instant::now();
    let mut cpu_from = None;
    let mut steady_mem = None;
    let mut kf_before = None;
    let burst_at: Option<f64> = arg(args, "--keyframe-burst-at").and_then(|v| v.parse().ok());
    let switch_at: Option<f64> = arg(args, "--switch-preset-at").and_then(|v| v.parse().ok());
    let resize = flag(args, "--resize-window");
    let (mut did_burst, mut did_switch, mut resize_step) = (false, false, 0);
    let mut mem_samples = vec![];
    while t_start.elapsed().as_secs_f64() < seconds {
        std::thread::sleep(Duration::from_millis(100));
        let t = t_start.elapsed().as_secs_f64();
        if cpu_from.is_none() && t >= 2.0 {
            cpu_from = Some((Instant::now(), cpu_100ns()));
        }
        if t >= 25.0 {
            mem_samples.push(private_mb());
        }
        if mem_trace.len() < [0.5, 1.0, 2.0, 5.0, 10.0, 20.0].iter().filter(|x| t >= **x).count() {
            mem_trace.push(format!("t={t:.1}s {:.1}", private_mb()));
        }
        if steady_mem.is_none() && t >= 30.0 {
            steady_mem = Some((private_mb(), working_set_mb()));
        }
        if let Some(b) = burst_at.filter(|b| !did_burst && t >= *b) {
            let _ = b;
            did_burst = true;
            let st = pipe.stats();
            kf_before = Some((st.idrs, st.forced_idrs, Instant::now()));
            for _ in 0..20 {
                pipe.request_keyframe();
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if let Some((idr0, forced0, at)) = kf_before {
            if at.elapsed() >= Duration::from_millis(1500) {
                let st = pipe.stats();
                println!(
                    "keyframe burst: 20 requests in 200 ms -> {} forced IDR(s), {} IDR(s) emitted within 1.5 s (coalescing limit 1 per 500 ms)",
                    st.forced_idrs - forced0,
                    st.idrs - idr0
                );
                kf_before = None;
            }
        }
        if let Some(_s) = switch_at.filter(|s| !did_switch && t >= *s) {
            did_switch = true;
            let next = if preset == Preset::LAN { Preset::WAN } else { Preset::LAN };
            println!("switching preset -> {}", next.name);
            pipe.set_preset(next);
        }
        if let (true, Some(h)) = (resize, target_hwnd) {
            let steps = [(3.0, 1280, 900), (6.0, 700, 1000), (9.0, 1600, 900)];
            if let Some(&(at, w, hh)) = steps.get(resize_step) {
                if t >= at {
                    println!("resizing window -> {w}x{hh}");
                    unsafe {
                        let _ = SetWindowPos(h, None, 0, 0, w, hh, SWP_NOMOVE | SWP_NOZORDER);
                    }
                    resize_step += 1;
                }
            }
        }
    }
    let (cpu_t0, cpu0) = cpu_from.unwrap();
    let cpu_pct = (cpu_100ns() - cpu0) as f64 / 1e7 / cpu_t0.elapsed().as_secs_f64() / cores() * 100.0;
    let (vram_l, vram_nl) = vram_mb(&adapter);
    let st = pipe.stats();
    let wall = t_start.elapsed().as_secs_f64();
    let t_stop = Instant::now();
    let final_stats = pipe.stop();
    let teardown_ms = t_stop.elapsed().as_secs_f64() * 1000.0;
    std::thread::sleep(Duration::from_millis(500));
    let after = private_mb();

    let s = sink.lock().unwrap();
    println!("MEM trace: {}", mem_trace.join(" | "));
    println!("\n== results");
    println!("encoder: {} | profile {:?} | preset {:?}", st.encoder, st.profile, st.preset.map(|p| p.name));
    println!("codecapi applied: {}", st.codecapi_applied.join(", "));
    if !st.codecapi_rejected.is_empty() {
        println!("codecapi rejected: {}", st.codecapi_rejected.join("; "));
    }
    println!(
        "VideoProcessor output colour space readback: {:?} (expected {} = BT.709 matrix | 16-235 studio range)",
        st.output_color_space,
        core_capture::convert::colorspace::OUTPUT_BT709_STUDIO
    );
    let c = st.capture;
    println!(
        "capture: arrived {} | paced out {} | overwritten (backpressure) {} | HDR/non-SDR rejected {} (last fmt {}) | delivered {} | resizes {}",
        c.arrived, c.paced_out, c.overwritten, c.hdr_rejected, c.last_rejected_format, c.delivered, c.resizes
    );
    println!(
        "pipeline: converted {} | resubmitted(static) {} | converter non-SDR rejects {} | converter rebuilds {} | encoder restarts {}",
        st.frames_converted, st.frames_resubmitted, st.convert_rejected_non_sdr, st.converter_rebuilds, st.encoder_restarts
    );
    println!(
        "encoded: {} AUs in {:.1} s ({:.1} fps) | {:.2} Mbps | IDR {} (forced {}, requests {}) | SPS/PPS prepended by us {}",
        st.aus,
        wall,
        st.aus as f64 / wall,
        st.bytes as f64 * 8.0 / wall / 1e6,
        st.idrs,
        st.forced_idrs,
        st.keyframe_requests,
        st.param_sets_prepended
    );
    println!(
        "bitstream (consumer view): {} AUs, IDR {}, I {} P {} B {}, IDR without SPS/PPS {}; SPS {}",
        s.stats.access_units,
        s.stats.idr_count,
        s.stats.i_slices,
        s.stats.p_slices,
        s.stats.b_slices,
        s.stats.idr_without_sps_pps,
        s.stats.sps.as_ref().map(|p| format!("{} {} {}x{}", p.profile_name(), p.profile_level_id(), p.width, p.height)).unwrap_or("-".into())
    );
    println!("stream resolutions over time: {:?}", s.resolutions);
    println!("encode latency (submit -> output): p50 {:.2} ms, p95 {:.2} ms", st.latency_pct(0.5), st.latency_pct(0.95));
    println!("CPU (capture+convert+encode, GetProcessTimes / {} logical cores, t=2s..end): {cpu_pct:.2}%", cores());
    let steady = steady_mem.map(|m| m.0).unwrap_or_else(private_mb);
    let avg = if mem_samples.is_empty() { steady } else { mem_samples.iter().sum::<f64>() / mem_samples.len() as f64 };
    let max = mem_samples.iter().cloned().fold(steady, f64::max);
    println!("MEM steady state @30 s: PrivateUsage {steady:.2} MB (25-{:.0} s avg {avg:.2}, max {max:.2}); WorkingSet {:.1} MB", wall, steady_mem.map(|m| m.1).unwrap_or(f64::NAN));
    println!("MEM app-attributable (steady - warm baseline): {:.2} MB  [gate < 30 MB]", steady - warm);
    println!("MEM total active: {steady:.2} MB  [NVIDIA ceiling < 120 MB, Intel ceiling < 170 MB]");
    println!("MEM after teardown ({teardown_ms:.0} ms): PrivateUsage {after:.2} MB  [idle gate < 15 MB]");
    println!(
        "VRAM (this process, reported separately): local {vram_l:.1} MB, non-local {vram_nl:.1} MB (warm: {vram_l_warm:.1} / {vram_nl_warm:.1})"
    );
    let _ = final_stats;
    if let Some(path) = dump {
        std::fs::write(&path, &s.dump).expect("write dump");
        println!("dump: {path} ({} bytes, first {dump_seconds} s)", s.dump.len());
    }
    0
}

// ---------------------------------------------------------------- colorbars

/// Reference bars (sRGB 8-bit): what the browser must reproduce.
pub const BARS: [(&str, [u8; 3]); 10] = [
    ("black", [0, 0, 0]),
    ("near-black-16", [16, 16, 16]),
    ("grey-128", [128, 128, 128]),
    ("near-white-235", [235, 235, 235]),
    ("white", [255, 255, 255]),
    ("red", [255, 0, 0]),
    ("green", [0, 255, 0]),
    ("blue", [0, 0, 255]),
    ("yellow-75", [191, 191, 0]),
    ("skin", [224, 172, 138]),
];

fn colorbars(args: &[String]) -> i32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    }
    let adapter = pick_adapter(args);
    let out = arg(args, "--out").unwrap_or_else(|| "out/colorbars.h264".into());
    let (w, h) = (1920u32, 1080u32);
    let gpu = Gpu::new(&adapter).expect("device");
    // BGRA pattern with initial data (one-time upload of a test image).
    let bar_w = w / BARS.len() as u32;
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = BARS[((x / bar_w) as usize).min(BARS.len() - 1)].1;
            let i = ((y * w + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as *const _, SysMemPitch: w * 4, SysMemSlicePitch: 0 };
    let mut src = None;
    unsafe { gpu.device.CreateTexture2D(&desc, Some(&init), Some(&mut src)).expect("texture") };
    let src = src.unwrap();
    let nv12 = gpu.texture(w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET).unwrap();
    let mut conv = Converter::new(&gpu, w, h).unwrap();
    conv.blit(&src, (w, h), &nv12).expect("blit");
    println!("VideoProcessor output colour space = {:?}", conv.output_color_space());
    let cand = encoder::enumerate(adapter.luid).unwrap().into_iter().next().expect("no HW encoder");
    let cfg = EncoderConfig { width: w, height: h, fps: 30, bitrate: 8_000_000, gop: 30, profile: Profile::ConstrainedBaseline, quality_vs_speed: None };
    let mut enc = Encoder::new(&gpu, &cand, &cfg).expect("encoder");
    let es = enc.events().unwrap();
    let mut bitstream = Vec::new();
    let mut offsets = Vec::new();
    let mut ps = core_media::verify::ParamSets::default();
    if let Some(sh) = &enc.sequence_header {
        ps.learn(sh);
    }
    let (mut sent, mut got, frames) = (0, 0, 30);
    while got < frames {
        match es.next().unwrap() {
            ME_TRANSFORM_NEED_INPUT if sent < frames => {
                enc.submit(&nv12, sent as i64 * 333_333, 333_333).unwrap();
                sent += 1;
            }
            ME_TRANSFORM_HAVE_OUTPUT => {
                if let Some(s) = enc.collect().unwrap() {
                    let au = ps.fix(s.data);
                    offsets.push((bitstream.len(), au.len(), core_media::verify::is_idr(&au)));
                    bitstream.extend_from_slice(&au);
                    got += 1;
                }
            }
            _ => {}
        }
    }
    enc.shutdown();
    std::fs::write(&out, &bitstream).unwrap();
    let mut idx = std::fs::File::create(format!("{out}.json")).unwrap();
    let aus: Vec<String> = offsets.iter().map(|(o, l, k)| format!("[{o},{l},{k}]")).collect();
    let bars: Vec<String> = BARS.iter().map(|(n, [r, g, b])| format!("[\"{n}\",{r},{g},{b}]")).collect();
    writeln!(idx, "{{\"width\":{w},\"height\":{h},\"aus\":[{}],\"bars\":[{}]}}", aus.join(","), bars.join(",")).unwrap();
    println!("wrote {out} ({} bytes, {} AUs) + index", bitstream.len(), offsets.len());
    drop((enc, es, conv, nv12, src, gpu));
    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
    0
}

// ------------------------------------------------------------------ residue

/// What does the driver leave in PrivateUsage after objects are released?
fn residue(args: &[String], idle: f64) -> i32 {
    let adapter = pick_adapter(args);
    println!("idle {idle:.2} MB");
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    }
    for round in 0..3 {
        {
            let gpu = Gpu::new(&adapter).unwrap();
            println!("[{round}] device alive: {:.2}", private_mb());
            if flag(args, "--mft") {
                let cand = encoder::enumerate(adapter.luid).unwrap().into_iter().next().unwrap();
                let cfg = EncoderConfig { width: 1920, height: 1080, fps: 60, bitrate: 6_000_000, gop: 240, profile: Profile::ConstrainedBaseline, quality_vs_speed: None };
                let mut enc = Encoder::new(&gpu, &cand, &cfg).unwrap();
                println!("[{round}] + MFT alive: {:.2}", private_mb());
                enc.shutdown();
            }
            unsafe { gpu.context.ClearState(); gpu.context.Flush(); }
        }
        std::thread::sleep(Duration::from_millis(300));
        println!("[{round}] released: {:.2}", private_mb());
    }
    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
    println!("after MFShutdown/CoUninitialize: {:.2}", private_mb());
    0
}

/// Repeated full sessions in one process: teardown residue must plateau.
fn cycles(args: &[String], idle: f64) -> i32 {
    let adapter = pick_adapter(args);
    println!("idle {idle:.2} MB");
    let n_cycles: usize = arg(args, "--n").and_then(|v| v.parse().ok()).unwrap_or(4);
    for i in 0..n_cycles {
        let cfg = PipelineConfig::new(adapter.luid, CaptureSource::primary_monitor(), Preset::LAN);
        let n = Arc::new(Mutex::new(0u64));
        let n2 = n.clone();
        let pipe = VideoPipeline::new(cfg, move |ev| {
            if let PipelineEvent::Au(_) = ev {
                *n2.lock().unwrap() += 1;
            }
        })
        .unwrap();
        pipe.start().unwrap();
        std::thread::sleep(Duration::from_secs(5));
        let active = private_mb();
        let _ = pipe.stop();
        std::thread::sleep(Duration::from_millis(500));
        println!("session {i}: {} AUs, active {active:.2} MB, after teardown {:.2} MB", n.lock().unwrap(), private_mb());
    }
    0
}

/// Raw WGC delivery rate (pacer effectively off, consumer takes immediately).
fn rate(args: &[String]) -> i32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let adapter = pick_adapter(args);
    let gpu = Gpu::new(&adapter).unwrap();
    let buffers: i32 = arg(args, "--buffers").and_then(|v| v.parse().ok()).unwrap_or(2);
    let min_ms: Option<f64> = arg(args, "--min-interval-ms").and_then(|v| v.parse().ok());
    let fps: u32 = arg(args, "--fps").and_then(|v| v.parse().ok()).unwrap_or(1000);
    let opts = wgc::CaptureOptions {
        fps,
        buffers,
        min_update_interval: min_ms.map(|m| Duration::from_micros((m * 1000.0) as u64)),
        pixel_format: if flag(args, "--fp16") { DirectXPixelFormat::R16G16B16A16Float } else { DirectXPixelFormat::B8G8R8A8UIntNormalized },
        ..Default::default()
    };
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let tx = Mutex::new(tx);
    let src = match arg(args, "--source").as_deref().and_then(|s| s.strip_prefix("monitor-at:")) {
        Some(xy) => {
            let (x, y) = xy.split_once(',').unwrap();
            let pt = windows::Win32::Foundation::POINT { x: x.parse().unwrap(), y: y.parse().unwrap() };
            CaptureSource::Monitor(unsafe { windows::Win32::Graphics::Gdi::MonitorFromPoint(pt, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST) })
        }
        None => CaptureSource::primary_monitor(),
    };
    let mut cap = wgc::Capture::new(&gpu, src, opts, move || {
        let _ = tx.lock().unwrap().send(());
    })
    .unwrap();
    cap.start().unwrap();
    let t0 = Instant::now();
    let mut taken = 0u64;
    let mut gaps = vec![];
    let mut last = None;
    while t0.elapsed() < Duration::from_secs(5) {
        if rx.recv_timeout(Duration::from_millis(50)).is_ok() {
            while let Some(f) = cap.take() {
                if let Some(l) = last {
                    gaps.push((f.time_100ns - l) as f64 / 10_000.0);
                }
                last = Some(f.time_100ns);
                taken += 1;
            }
        }
    }
    let st = cap.stats();
    gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| gaps.get(((gaps.len() as f64 - 1.0) * q) as usize).cloned().unwrap_or(f64::NAN);
    println!(
        "buffers {buffers} min_interval {min_ms:?} pacer {fps}: arrived {:.1}/s, taken {:.1}/s, paced out {}, overwritten {}; gap ms p10 {:.2} p50 {:.2} p90 {:.2}",
        st.arrived as f64 / 5.0,
        taken as f64 / 5.0,
        st.paced_out,
        st.overwritten,
        p(0.1),
        p(0.5),
        p(0.9)
    );
    0
}

/// Encoder throughput alone: synthetic moving BGRA -> VideoProcessor -> MFT,
/// fed as fast as the MFT asks. No WGC, no DWM, no pacing.
fn encbench(args: &[String]) -> i32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    }
    let adapter = pick_adapter(args);
    let (w, h) = match arg(args, "--preset").as_deref() {
        Some("wan") => (1280u32, 720u32),
        _ => (1920, 1080),
    };
    let gpu = Gpu::new(&adapter).unwrap();
    let src = gpu.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET).unwrap();
    let mut rtv = None;
    unsafe { gpu.device.CreateRenderTargetView(&src, None, Some(&mut rtv)) }.unwrap();
    let rtv = rtv.unwrap();
    let ctx1: ID3D11DeviceContext1 = gpu.context.cast().unwrap();
    let ring: Vec<_> = (0..4).map(|_| gpu.texture(w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET).unwrap()).collect();
    let mut conv = Converter::new(&gpu, w, h).unwrap();
    let cand = encoder::enumerate(adapter.luid).unwrap().into_iter().next().unwrap();
    let cfg = EncoderConfig { width: w, height: h, fps: 60, bitrate: 6_000_000, gop: 240, profile: Profile::ConstrainedBaseline, quality_vs_speed: None };
    let mut enc = Encoder::new(&gpu, &cand, &cfg).unwrap();
    let es = enc.events().unwrap();
    let t0 = Instant::now();
    let (mut sent, mut got, mut maxq, mut inq, mut bytes) = (0u64, 0u64, 0i64, 0i64, 0u64);
    let paced = flag(args, "--paced");
    while t0.elapsed() < Duration::from_secs(5) {
        match es.next().unwrap() {
            ME_TRANSFORM_NEED_INPUT => {
                if paced {
                    let due = t0 + Duration::from_micros(sent * 16_667);
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                }
                let x = (sent as i32 * 37) % w as i32;
                unsafe {
                    ctx1.ClearView(&rtv, &[(sent % 255) as f32 / 255.0, 0.2, 0.3, 1.0], None);
                    for k in 0..8 {
                        let r = windows::Win32::Foundation::RECT { left: (x + k * 211) % w as i32, top: k * 120, right: (x + k * 211) % w as i32 + 200, bottom: k * 120 + 110 };
                        ctx1.ClearView(&rtv, &[0.9, 0.6 - k as f32 * 0.05, 0.1, 1.0], Some(&[r]));
                    }
                }
                let slot = (sent % 4) as usize;
                conv.blit(&src, (w, h), &ring[slot]).unwrap();
                enc.submit(&ring[slot], sent as i64 * 166_666, 166_666).unwrap();
                sent += 1;
                inq += 1;
                maxq = maxq.max(inq);
            }
            ME_TRANSFORM_HAVE_OUTPUT => {
                if let Some(o) = enc.collect().unwrap() {
                    bytes += o.data.len() as u64;
                    got += 1;
                    inq -= 1;
                }
            }
            _ => {}
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    println!(
        "{}: {w}x{h} CB low-latency: {:.1} fps encoded ({} in, {} out, max {} frames in flight), {:.2} Mbps at 60 fps timestamps",
        cand.name,
        got as f64 / secs,
        sent,
        got,
        maxq,
        bytes as f64 * 8.0 / (got as f64 / 60.0) / 1e6
    );
    enc.shutdown();
    0
}

fn govern(args: &[String]) -> i32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        windows::Win32::Media::timeBeginPeriod(1);
    }
    let adapter = pick_adapter(args);
    let secs_total = arg(args, "--seconds").and_then(|s| s.parse::<u64>().ok()).unwrap_or(60);
    let mut preset = match arg(args, "--preset").as_deref() {
        Some("wan") => Preset::WAN,
        _ => Preset::LAN,
    };
    let gpu = Gpu::new(&adapter).unwrap();
    let src = gpu.texture(1920, 1080, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET).unwrap();
    let mut rtv = None;
    unsafe { gpu.device.CreateRenderTargetView(&src, None, Some(&mut rtv)) }.unwrap();
    let rtv = rtv.unwrap();
    let ctx1: ID3D11DeviceContext1 = gpu.context.cast().unwrap();

    let open = |p: Preset| {
        let cand = encoder::enumerate(adapter.luid).unwrap().into_iter().next().unwrap();
        let ring: Vec<_> = (0..4).map(|_| gpu.texture(p.width, p.height, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET).unwrap()).collect();
        let conv = Converter::new(&gpu, p.width, p.height).unwrap();
        let cfg = EncoderConfig { width: p.width, height: p.height, fps: p.fps, bitrate: p.bitrate, gop: p.fps * 4, profile: Profile::ConstrainedBaseline, quality_vs_speed: None };
        let enc = Encoder::new(&gpu, &cand, &cfg).unwrap();
        let es = enc.events().unwrap();
        (cand.name, ring, conv, enc, es)
    };
    let (mut enc_name, mut ring, mut conv, mut enc, mut es) = open(preset);
    let mut gov = core_media::rate::RateGovernor::new(preset.bitrate, Instant::now());
    let t0 = Instant::now();
    let mut last_log = t0;
    let (mut sent, mut got, mut bytes_win, mut bytes_total) = (0u64, 0u64, 0u64, 0u64);
    let mut next_frame = t0;

    while t0.elapsed() < Duration::from_secs(secs_total) {
        match es.next().unwrap() {
            ME_TRANSFORM_NEED_INPUT => {
                let interval = Duration::from_secs(1) / preset.fps;
                next_frame = (next_frame + interval).max(Instant::now());
                std::thread::sleep(next_frame.saturating_duration_since(Instant::now()));
                let x = (sent as i32 * 53) % 1920;
                unsafe {
                    ctx1.ClearView(&rtv, &[((sent * 7) % 255) as f32 / 255.0, 0.25, 0.35, 1.0], None);
                    for k in 0..12 {
                        let lx = (x + k * 157) % 1760;
                        let ty = ((sent as i32 * (3 + k) + k * 89) % 940).max(0);
                        let r = windows::Win32::Foundation::RECT { left: lx, top: ty, right: lx + 160, bottom: ty + 140 };
                        ctx1.ClearView(&rtv, &[0.95, 0.1 + (k as f32) * 0.07, 0.85 - (k as f32) * 0.06, 1.0], Some(&[r]));
                    }
                }
                let slot = (sent % 4) as usize;
                conv.blit(&src, (1920, 1080), &ring[slot]).unwrap();
                let pts = t0.elapsed().as_nanos() as i64 / 100;
                enc.submit(&ring[slot], pts, 10_000_000 / preset.fps as i64).unwrap();
                sent += 1;
            }
            ME_TRANSFORM_HAVE_OUTPUT => {
                if let Some(o) = enc.collect().unwrap() {
                    let now = Instant::now();
                    let len = o.data.len();
                    bytes_win += len as u64;
                    bytes_total += len as u64;
                    got += 1;
                    if last_log.elapsed() >= Duration::from_secs(5) {
                        let dt = last_log.elapsed().as_secs_f64();
                        println!("  t={:.0}s: {}x{}@{} {:.2} Mbps", t0.elapsed().as_secs_f64(), preset.width, preset.height, preset.fps, bytes_win as f64 * 8.0 / dt / 1e6);
                        bytes_win = 0;
                        last_log = now;
                    }
                    if let Some(next_p) = gov.observe(len, now, preset) {
                        println!("  [governor] step-down @ {:.1}s: {}x{}@{} -> {}x{}@{}", t0.elapsed().as_secs_f64(), preset.width, preset.height, preset.fps, next_p.width, next_p.height, next_p.fps);
                        enc.shutdown();
                        drop(es);
                        drop(enc);
                        preset = next_p;
                        (enc_name, ring, conv, enc, es) = open(preset);
                        bytes_win = 0;
                        last_log = Instant::now();
                    }
                }
            }
            _ => {}
        }
    }
    let total_secs = t0.elapsed().as_secs_f64();
    println!(
        "{}: {}x{}@{} final, {} frames in {:.1}s ({:.1} fps), avg {:.2} Mbps (target {:.2}, limit {:.2}), stepdowns={}",
        enc_name,
        preset.width,
        preset.height,
        preset.fps,
        got,
        total_secs,
        got as f64 / total_secs,
        bytes_total as f64 * 8.0 / total_secs / 1e6,
        preset.bitrate as f64 / 1e6,
        preset.bitrate as f64 * 1.15 / 1e6,
        gov.stepdowns,
    );
    enc.shutdown();
    unsafe { windows::Win32::Media::timeEndPeriod(1) };
    0
}

fn write_test_tone_wav(path: &std::path::Path, secs: f32) -> std::io::Result<()> {
    let rate = 48_000u32;
    let n = (rate as f32 * secs) as u32;
    let mut w = Vec::with_capacity(44 + n as usize * 4);
    let data_len = n * 4;
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 4).to_le_bytes());
    w.extend_from_slice(&4u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..n {
        let s = ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.05 * 32767.0) as i16;
        w.extend_from_slice(&s.to_le_bytes());
        w.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, w)
}

fn audio_check(_args: &[String]) -> i32 {
    use core_media::{AudioEvent, AudioMode, AudioPipeline};
    use opus1::{Channels, OpusDecoder, SampleRate};
    use std::sync::{Arc, Mutex};

    let out_dir = std::path::Path::new("out");
    let _ = std::fs::create_dir_all(out_dir);
    let abs = std::fs::canonicalize(out_dir).unwrap_or_else(|_| out_dir.to_path_buf());
    let abs = std::path::PathBuf::from(abs.to_string_lossy().trim_start_matches(r"\\?\").to_string());
    let wav = abs.join("p4_tone.wav");
    write_test_tone_wav(&wav, 9.0).unwrap();

    let inner = format!("(New-Object Media.SoundPlayer '{}').PlaySync()", wav.display());
    let launcher = format!(
        "(Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{{CommandLine='powershell -NoProfile -WindowStyle Hidden -Command \"{}\"'}}).ProcessId",
        inner.replace('\'', "''")
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &launcher])
        .output()
        .unwrap();
    let tone_pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0);
    println!("tone player pid {tone_pid} (spawned via WMI, outside host tree)");
    std::thread::sleep(Duration::from_millis(2000));

    let me = std::process::id();
    let cases = [
        ("ProcessTree(tone_pid)", AudioMode::ProcessTree(tone_pid), true),
        ("ProcessTree(self_pid)", AudioMode::ProcessTree(me), false),
        ("SystemExcludeSelf", AudioMode::SystemExcludeSelf, true),
    ];
    let mut all_ok = tone_pid != 0;
    for (label, mode, expect_signal) in cases {
        let pkts: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let p2 = pkts.clone();
        let pipe = AudioPipeline::start(mode, move |ev| {
            if let AudioEvent::Packet { data, .. } = ev {
                p2.lock().unwrap().push(data);
            }
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        pipe.stop();
        let captured = pkts.lock().unwrap().clone();
        let mut dec = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap();
        let mut out_pcm = vec![0.0f32; 960 * 2];
        let (mut peak, mut sumsq, mut samples) = (0.0f32, 0.0f64, 0u64);
        for pkt in &captured {
            if let Ok(n) = dec.decode(pkt, 960, &mut out_pcm) {
                for &s in &out_pcm[..n * 2] {
                    peak = peak.max(s.abs());
                    sumsq += (s * s) as f64;
                    samples += 1;
                }
            }
        }
        let rms = if samples > 0 { (sumsq / samples as f64).sqrt() as f32 } else { 0.0 };
        let ok = if expect_signal { peak > 0.02 } else { peak < 0.001 };
        all_ok &= ok;
        println!(
            "  [{ok_s}] {label}: packets={}, decoded_samples={}, peak={peak:.4}, rms={rms:.4}",
            captured.len(),
            samples,
            ok_s = if ok { "PASS" } else { "FAIL" }
        );
    }

    let _ = std::process::Command::new("taskkill").args(["/PID", &tone_pid.to_string(), "/F"]).output();
    let _ = std::fs::remove_file(&wav);
    if all_ok { 0 } else { 1 }
}
