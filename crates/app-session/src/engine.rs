//! Session engine: one thread, one event queue. Owns the signaling client and
//! the video pipeline for the lifetime of the session child.
//!
//! Inputs (all funnelled into [`Ev`]): launcher IPC, signaling events,
//! session-window clicks and pipeline output.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use core_capture::{gpu, Gpu};
use core_media::{AudioEvent, AudioMode, AudioPipeline, AudioPlayback, H264Decoder, PipelineConfig, PipelineEvent, Preset, VideoPipeline};
use core_rtc::signaling::close;
use core_rtc::{HostCmd, HostEvent, RtcHost, RtcViewer, ServerMsg, SignalClient, SignalEvent, ViewerCmd, ViewerEvent};
use fenestra_ipc::{self as ipc, EndReason, Mode, PresetId, Start, Target, ToChild, ToLauncher};
use serde_json::json;
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_LITE, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::render::VideoRenderer;
use crate::target;
use crate::ui::{self, UiCmd};

pub enum Ev {
    Ipc(Option<ToChild>),
    Signal(u64, SignalEvent),
    Ui(UiCmd),
    Pipe(PipelineEvent),
    Audio(AudioEvent),
    Rtc(HostEvent),
    Viewer(ViewerEvent),
}

impl Ev {
    pub fn name(&self) -> &'static str {
        match self {
            Ev::Ipc(_) => "ipc",
            Ev::Signal(..) => "signal",
            Ev::Ui(_) => "ui",
            Ev::Pipe(_) => "pipeline",
            Ev::Audio(_) => "audio",
            Ev::Rtc(_) => "rtc",
            Ev::Viewer(_) => "viewer",
        }
    }
}

type End = (EndReason, String);

pub struct Engine {
    cfg: Start,
    tx: Sender<Ev>,
    rx: Receiver<Ev>,
    sig: Option<SignalClient>,
    sig_gen: u64,
    /// (room_code, host_token) once known.
    room: Option<(String, String)>,
    room_reported: bool,
    joined: bool,
    last_error: Option<String>,
    retry_at: Option<Instant>,
    backoff: Duration,
    pipeline: Option<VideoPipeline>,
    audio: Option<AudioPipeline>,
    target_pid: Option<u32>,
    audio_mode: Option<AudioMode>,
    viewers: Vec<String>,
    /// Share: str0m peers, one per viewer.
    rtc: Option<RtcHost>,
    /// Watch: str0m viewer + decoder + audio playback.
    viewer_rtc: Option<RtcViewer>,
    host_id: Option<String>,
    playback: Option<AudioPlayback>,
    decode_tx: Option<Sender<(Vec<u8>, i64)>>,
    decode_thread: Option<std::thread::JoinHandle<()>>,
    watch_audio: Arc<std::sync::atomic::AtomicU64>,
    /// Viewers that have a peer, by peer_id -> joined_at (a changed joined_at = rejoin).
    peers: HashMap<String, u64>,
    notes: HashMap<String, String>,
    source_label: String,
    rate_t0: Instant,
    rate_aus: u64,
    rate_bytes: u64,
    encoder_line: String,
}

fn preset(p: PresetId) -> Preset {
    match p {
        PresetId::Lan => Preset::LAN,
        PresetId::Wan => Preset::WAN,
    }
}

fn to_launcher(m: &ToLauncher) {
    let _ = ipc::write_line(&mut std::io::stdout(), m);
}

impl Engine {
    pub fn new(cfg: Start, tx: Sender<Ev>, rx: Receiver<Ev>) -> Self {
        let room = match (&cfg.room_code, &cfg.host_token) {
            (Some(c), Some(t)) if cfg.mode == Mode::Share => Some((c.clone(), t.clone())),
            _ => None,
        };
        Self {
            cfg,
            tx,
            rx,
            sig: None,
            sig_gen: 0,
            room,
            room_reported: false,
            joined: false,
            last_error: None,
            retry_at: None,
            backoff: Duration::from_secs(1),
            pipeline: None,
            audio: None,
            target_pid: None,
            audio_mode: None,
            viewers: Vec::new(),
            rtc: None,
            viewer_rtc: None,
            host_id: None,
            playback: None,
            decode_tx: None,
            decode_thread: None,
            watch_audio: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            peers: HashMap::new(),
            notes: HashMap::new(),
            source_label: String::new(),
            rate_t0: Instant::now(),
            rate_aus: 0,
            rate_bytes: 0,
            encoder_line: String::new(),
        }
    }

    pub fn run(mut self) -> End {
        let end = self.main_loop();
        // Teardown order: media first (stops frames), then signaling.
        if let Some(p) = self.pipeline.take() {
            p.stop();
        }
        if let Some(a) = self.audio.take() {
            a.stop();
        }
        drop(self.decode_tx.take());
        if let Some(t) = self.decode_thread.take() {
            let _ = t.join();
        }
        if let Some(pb) = self.playback.take() {
            pb.stop();
        }
        if let Some(r) = self.rtc.take() {
            r.stop();
        }
        if let Some(v) = self.viewer_rtc.take() {
            v.stop();
        }
        if let Some(s) = self.sig.take() {
            s.close();
        }
        ui::quit();
        end
    }

    fn main_loop(&mut self) -> End {
        if self.cfg.mode == Mode::Watch && self.cfg.room_code.is_none() {
            return (EndReason::Error, "no room code to watch".into());
        }
        if self.cfg.mode == Mode::Share {
            let tx = self.tx.clone();
            match RtcHost::start(move |e| {
                let _ = tx.send(Ev::Rtc(e));
            }) {
                Ok(h) => self.rtc = Some(h),
                Err(e) => return (EndReason::Error, format!("WebRTC: {e}")),
            }
        }
        self.connect();
        if self.cfg.mode == Mode::Share {
            match self.cfg.target.clone().unwrap_or(Target::Pick) {
                Target::Pick => ui::update(|v| v.picker = Some(target::choices())),
                t => {
                    if let Err(e) = self.start_share(&t) {
                        return (EndReason::Error, e);
                    }
                }
            }
        } else {
            let tx = self.tx.clone();
            match RtcViewer::start(move |e| {
                let _ = tx.send(Ev::Viewer(e));
            }) {
                Ok(v) => self.viewer_rtc = Some(v),
                Err(e) => return (EndReason::Error, format!("WebRTC viewer: {e}")),
            }
            match AudioPlayback::start() {
                Ok(pb) => self.playback = Some(pb),
                Err(e) => eprintln!("session: audio playback disabled ({e})"),
            }
            let (dtx, drx) = std::sync::mpsc::channel::<(Vec<u8>, i64)>();
            let etx = self.tx.clone();
            let wa = self.watch_audio.clone();
            let headless = std::env::var("FENESTRA_HEADLESS_VIEWER").is_ok();
            let dth = std::thread::Builder::new()
                .name("fenestra-decode".into())
                .spawn(move || run_decoder(drx, etx, wa, headless))
                .ok();
            self.decode_tx = Some(dtx);
            self.decode_thread = dth;
            ui::update(|v| v.status = "Connecting\u{2026}".into());
        }
        loop {
            let ev = match self.retry_at {
                Some(at) => match self.rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(e) => e,
                    Err(RecvTimeoutError::Timeout) => {
                        self.retry_at = None;
                        self.connect();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return (EndReason::Stopped, String::new()),
                },
                None => match self.rx.recv() {
                    Ok(e) => e,
                    Err(_) => return (EndReason::Stopped, String::new()),
                },
            };
            if let Some(end) = self.handle(ev) {
                return end;
            }
        }
    }

    // ------------------------------------------------------------ signaling

    fn connect(&mut self) {
        if let Some(old) = self.sig.take() {
            old.close();
        }
        self.sig_gen += 1;
        self.joined = false;
        let mut url = self.cfg.signaling_url.clone();
        if !url.ends_with('/') {
            url.push('/');
        }
        let code = match self.cfg.mode {
            Mode::Share => self.room.as_ref().map(|r| r.0.clone()),
            Mode::Watch => self.cfg.room_code.clone(),
        };
        if let Some(c) = code {
            url.push_str(&c);
        }
        let (tx, gen) = (self.tx.clone(), self.sig_gen);
        self.sig = Some(SignalClient::connect(url, move |e| {
            let _ = tx.send(Ev::Signal(gen, e));
        }));
    }

    fn send(&self, v: serde_json::Value) {
        if let Some(s) = &self.sig {
            s.send(&v);
        }
    }

    fn retry(&mut self, after: Option<Duration>, why: &str) {
        let d = after.unwrap_or(self.backoff);
        if after.is_none() {
            self.backoff = (self.backoff * 2).min(Duration::from_secs(30));
        }
        self.retry_at = Some(Instant::now() + d);
        let why = why.to_string();
        ui::update(|v| v.detail = format!("{why} Retrying in {} s.", d.as_secs().max(1)));
    }

    fn on_signal(&mut self, e: SignalEvent) -> Option<End> {
        match e {
            SignalEvent::Open => {
                let peer = self.cfg.peer_id.clone();
                match (self.cfg.mode, &self.room) {
                    (Mode::Share, Some((_, tok))) => self.send(json!({"type":"join","v":1,"role":"host","peer_id":peer,"host_token":tok})),
                    (Mode::Share, None) => self.send(json!({"type":"create","v":1,"peer_id":peer})),
                    (Mode::Watch, _) => self.send(json!({"type":"join","v":1,"role":"viewer","peer_id":peer})),
                }
                None
            }
            SignalEvent::Message(m) => self.on_message(m),
            SignalEvent::Closed { code, reason } => {
                self.sig = None;
                let was_joined = std::mem::replace(&mut self.joined, false);
                let err = self.last_error.take().unwrap_or(reason);
                match (self.cfg.mode, code) {
                    // Stored room is gone (expired, or another signaling deployment): create a new one.
                    (Mode::Share, Some(close::UNAUTHORIZED)) | (Mode::Share, Some(close::EXPIRED)) if self.room.is_some() && !was_joined => {
                        self.room = None;
                        self.connect();
                        None
                    }
                    (_, Some(close::UNAUTHORIZED)) => Some((EndReason::Error, format!("signaling refused the session: {err}"))),
                    (_, Some(close::ROOM_FULL)) => Some((EndReason::Error, "this room is full".into())),
                    (_, Some(close::KICKED)) => Some((EndReason::Kicked, String::new())),
                    (_, Some(close::REPLACED)) => Some((EndReason::Error, "this room was opened by another Fenestra session".into())),
                    (_, Some(close::EXPIRED)) => Some((EndReason::Error, "the room has expired".into())),
                    (Mode::Watch, Some(close::HOST_NOT_PRESENT)) => {
                        ui::update(|v| v.status = "Waiting for the host\u{2026}".into());
                        self.retry(Some(Duration::from_secs(5)), "The host is not sharing yet.");
                        None
                    }
                    _ => {
                        ui::update(|v| v.status = "Reconnecting to signaling\u{2026}".into());
                        self.retry(None, &format!("Signaling connection lost ({err})."));
                        None
                    }
                }
            }
        }
    }

    fn on_message(&mut self, m: ServerMsg) -> Option<End> {
        match m {
            ServerMsg::RoomCreated { room_code, host_token } => {
                self.room = Some((room_code, host_token));
                self.room_reported = false;
                self.on_joined();
            }
            ServerMsg::RoomState { viewers } => {
                if !self.joined {
                    self.on_joined();
                }
                self.viewers = viewers.iter().map(|v| v.peer_id.clone()).collect();
                to_launcher(&ToLauncher::Viewers { count: self.viewers.len() as u32 });
                if self.cfg.mode == Mode::Share {
                    // New viewer, or same id with a new joined_at (reload): fresh peer + offer.
                    for v in &viewers {
                        if self.peers.get(&v.peer_id) != Some(&v.joined_at) {
                            self.peers.insert(v.peer_id.clone(), v.joined_at);
                            self.notes.remove(&v.peer_id);
                            self.rtc_cmd(HostCmd::AddPeer(v.peer_id.clone()));
                        }
                    }
                    let gone: Vec<String> = self.peers.keys().filter(|p| !self.viewers.contains(p)).cloned().collect();
                    for p in gone {
                        self.drop_peer(&p);
                    }
                }
                self.refresh_viewers();
            }
            ServerMsg::Joined { room_code } => {
                self.joined = true;
                self.backoff = Duration::from_secs(1);
                ui::update(|v| {
                    v.status = format!("Joined room {room_code}");
                    v.detail = "Waiting for the host's stream\u{2026}".into();
                });
            }
            ServerMsg::Answer { from, sdp } if self.cfg.mode == Mode::Share => self.rtc_cmd(HostCmd::Answer { peer: from, sdp }),
            ServerMsg::Ice { from, candidate } if self.cfg.mode == Mode::Share => {
                if let Some(c) = candidate.get("candidate").and_then(|c| c.as_str()).filter(|c| !c.is_empty()) {
                    self.rtc_cmd(HostCmd::RemoteIce { peer: from, candidate: c.to_string() });
                }
            }
            ServerMsg::Offer { from, sdp } | ServerMsg::Renegotiate { from, sdp } if self.cfg.mode == Mode::Watch => {
                self.host_id = Some(from);
                if let Some(v) = &self.viewer_rtc {
                    v.send(ViewerCmd::Offer { sdp });
                }
            }
            ServerMsg::Ice { candidate, .. } if self.cfg.mode == Mode::Watch => {
                if let Some(c) = candidate.get("candidate").and_then(|c| c.as_str()).filter(|c| !c.is_empty()) {
                    if let Some(v) = &self.viewer_rtc {
                        v.send(ViewerCmd::RemoteIce { candidate: c.to_string() });
                    }
                }
            }
            ServerMsg::Offer { .. } | ServerMsg::Answer { .. } | ServerMsg::Renegotiate { .. } | ServerMsg::Ice { .. } => {}
            ServerMsg::PeerLeft { peer_id } => {
                self.viewers.retain(|p| p != &peer_id);
                self.drop_peer(&peer_id);
                self.refresh_viewers();
            }
            ServerMsg::Kicked { reason } => return Some((EndReason::Kicked, reason)),
            ServerMsg::Error { code, message } => {
                eprintln!("session: signaling error {code}: {message}");
                self.last_error = Some(format!("{code}: {message}"));
            }
            ServerMsg::Unknown => {}
        }
        None
    }

    /// Host is (re)authenticated: report the room to the launcher once.
    fn on_joined(&mut self) {
        self.joined = true;
        self.backoff = Duration::from_secs(1);
        let Some((code, token)) = self.room.clone() else { return };
        let share_url = format!("{}{}", self.cfg.viewer_url, code);
        if !self.room_reported {
            self.room_reported = true;
            to_launcher(&ToLauncher::Room { room_code: code.clone(), host_token: token, share_url: share_url.clone() });
        }
        let label = self.source_label.clone();
        ui::update(|v| {
            v.room = Some(code);
            v.share_url = Some(share_url);
            if !label.is_empty() {
                v.status = format!("Sharing {label}");
            }
        });
    }

    // ----------------------------------------------------------------- rtc

    fn rtc_cmd(&self, c: HostCmd) {
        if let Some(r) = &self.rtc {
            r.send(c);
        }
    }

    fn drop_peer(&mut self, id: &str) {
        if self.peers.remove(id).is_some() {
            self.rtc_cmd(HostCmd::RemovePeer(id.to_string()));
        }
        self.notes.remove(id);
    }

    fn refresh_viewers(&self) {
        let (list, notes) = (self.viewers.clone(), self.notes.clone());
        ui::update(|v| {
            v.viewers = list;
            v.notes = notes;
        });
    }

    fn on_rtc(&mut self, e: HostEvent) -> Option<End> {
        match e {
            HostEvent::Offer { peer, sdp, renegotiate } => {
                let ty = if renegotiate { "renegotiate" } else { "offer" };
                self.send(json!({"type": ty, "target": peer, "sdp": sdp}));
            }
            HostEvent::Connected { peer } => {
                eprintln!("session: peer {peer} connected");
                self.notes.remove(&peer);
                self.refresh_viewers();
            }
            HostEvent::NeedKeyframe { peer, why } => {
                eprintln!("session: keyframe for {peer} ({why})");
                if let Some(p) = &self.pipeline {
                    p.request_keyframe();
                }
            }
            HostEvent::Ice { peer, state } => eprintln!("session: peer {peer} ICE {state}"),
            HostEvent::Refused { peer, reason, firefox } => {
                eprintln!("session: peer {peer} refused: {reason}");
                let note = if firefox { "needs Chrome or Edge" } else { "cannot decode this stream" };
                self.notes.insert(peer, note.into());
                self.refresh_viewers();
            }
            HostEvent::Kicked { peer, reason } => {
                self.send(json!({"type":"kick","target":peer,"reason":reason}));
            }
            HostEvent::Closed { peer, reason } => {
                eprintln!("session: peer {peer} closed: {reason}");
            }
            HostEvent::Stats { peer, bytes, packets, plis, firs, nacks, rtt_ms } => {
                eprintln!("session: stats {peer} bytes={bytes} packets={packets} pli={plis} fir={firs} nack={nacks} rtt_ms={rtt_ms:?}");
            }
            HostEvent::Info(m) => eprintln!("session: {m}"),
        }
        None
    }

    // ---------------------------------------------------------------- media

    fn start_share(&mut self, t: &Target) -> Result<(), String> {
        let r = target::resolve(t)?;
        self.source_label = r.label.clone();
        let label = r.label.clone();
        ui::update(|v| {
            v.status = format!("Starting {label}\u{2026}");
            v.detail = format!("GPU: {}", r.adapter_name);
        });
        let tx = self.tx.clone();
        let mut cfg = PipelineConfig::new(r.adapter_luid, r.source, preset(self.cfg.preset));
        // Test hook: start with another profile (exercises the Firefox refusal path).
        match std::env::var("FENESTRA_TEST_PROFILE").as_deref() {
            Ok("high") => cfg.profile = core_media::Profile::High,
            Ok("main") => cfg.profile = core_media::Profile::Main,
            _ => {}
        }
        let p = VideoPipeline::new(cfg, move |e| {
            let _ = tx.send(Ev::Pipe(e));
        })?;
        p.start()?;
        self.pipeline = Some(p);
        self.target_pid = r.pid;
        let audio_mode = match std::env::var("FENESTRA_AUDIO_MODE").ok().as_deref() {
            Some("off") => None,
            Some("system") => Some(AudioMode::SystemExcludeSelf),
            Some(s) if s.strip_prefix("pid:").and_then(|n| n.parse::<u32>().ok()).is_some() => {
                Some(AudioMode::ProcessTree(s.strip_prefix("pid:").unwrap().parse::<u32>().unwrap()))
            }
            _ => Some(r.pid.map(AudioMode::ProcessTree).unwrap_or(AudioMode::SystemExcludeSelf)),
        };
        if let Some(mode) = audio_mode {
            let atx = self.tx.clone();
            match AudioPipeline::start(mode, move |e| {
                let _ = atx.send(Ev::Audio(e));
            }) {
                Ok(a) => {
                    self.audio = Some(a);
                    self.audio_mode = Some(mode);
                    let lbl = match mode {
                        AudioMode::ProcessTree(_) => "App audio",
                        AudioMode::SystemExcludeSelf => "System audio",
                    };
                    ui::update(|v| v.audio_label = lbl.into());
                }
                Err(e) => eprintln!("session: audio disabled ({e})"),
            }
        }
        let label = r.label;
        ui::update(|v| v.status = format!("Sharing {label}"));
        to_launcher(&ToLauncher::Status { text: format!("sharing {}", self.source_label) });
        Ok(())
    }

    fn on_pipeline(&mut self, e: PipelineEvent) -> Option<End> {
        match e {
            PipelineEvent::Au(au) => {
                self.rate_aus += 1;
                self.rate_bytes += au.data.len() as u64;
                let dt = self.rate_t0.elapsed();
                if dt >= Duration::from_secs(1) {
                    let fps = self.rate_aus as f64 / dt.as_secs_f64();
                    let mbps = self.rate_bytes as f64 * 8.0 / dt.as_secs_f64() / 1e6;
                    let line = format!("{} \u{00b7} {fps:.0} fps \u{00b7} {mbps:.1} Mbps", self.encoder_line);
                    ui::update(|v| v.detail = line);
                    self.rate_t0 = Instant::now();
                    self.rate_aus = 0;
                    self.rate_bytes = 0;
                }
                let data: Arc<[u8]> = au.data.into();
                self.rtc_cmd(HostCmd::Au { data, pts_100ns: au.pts_100ns, keyframe: au.keyframe });
            }
            PipelineEvent::EncoderStarted { name, profile, preset } => {
                self.encoder_line = format!("{} \u{00b7} {profile:?} \u{00b7} {}", name.trim(), preset.name);
                if let Ok(plid) = u32::from_str_radix(profile.sdp_profile_level_id(), 16) {
                    self.rtc_cmd(HostCmd::SetProfile(plid));
                }
            }
            PipelineEvent::ProfileRejected { profile, reason } => eprintln!("session: profile {profile:?} rejected: {reason}"),
            PipelineEvent::SourceClosed => return Some((EndReason::SourceClosed, String::new())),
            PipelineEvent::NonSdrSource { format } => {
                ui::update(|v| {
                    v.status = "This content is HDR".into();
                    v.detail = format!("HDR sources are not supported in v1 (surface format {format}). Turn off HDR for this display in Windows Settings.");
                });
            }
            PipelineEvent::Error(e) => return Some((EndReason::Error, e)),
        }
        None
    }

    // ------------------------------------------------------------ dispatch

    fn handle(&mut self, ev: Ev) -> Option<End> {
        match ev {
            Ev::Ipc(Some(ToChild::Stop)) | Ev::Ipc(None) => Some((EndReason::Stopped, String::new())),
            Ev::Ipc(Some(ToChild::Start(_))) => None,
            Ev::Ipc(Some(ToChild::IceRestart)) => {
                self.rtc_cmd(HostCmd::IceRestart(None));
                None
            }
            Ev::Signal(gen, e) if gen == self.sig_gen => self.on_signal(e),
            Ev::Signal(..) => None,
            Ev::Ui(UiCmd::Stop) => Some((EndReason::Stopped, String::new())),
            Ev::Ui(UiCmd::Pick(t)) => self.start_share(&t).err().map(|e| (EndReason::Error, e)),
            Ev::Ui(UiCmd::ToggleAudioMode) => {
                if let (Some(a), Some(pid), Some(cur)) = (&self.audio, self.target_pid, self.audio_mode) {
                    let next = match cur {
                        AudioMode::ProcessTree(_) => AudioMode::SystemExcludeSelf,
                        AudioMode::SystemExcludeSelf => AudioMode::ProcessTree(pid),
                    };
                    a.set_mode(next);
                    self.audio_mode = Some(next);
                    let lbl = match next {
                        AudioMode::ProcessTree(_) => "App audio",
                        AudioMode::SystemExcludeSelf => "System audio",
                    };
                    ui::update(|v| v.audio_label = lbl.into());
                }
                None
            }
            Ev::Ui(UiCmd::ToggleMute) => {
                if let Some(pb) = &self.playback {
                    let next = !pb.is_muted();
                    pb.set_muted(next);
                    ui::update(|v| v.muted = next);
                }
                None
            }
            Ev::Ipc(Some(ToChild::Kick { peer_id })) | Ev::Ui(UiCmd::Kick(peer_id)) => {
                let peer = peer_id;
                // `kicked` goes over the control DataChannel first; the signaling
                // kick follows when the host reports the peer closed (HostEvent::Kicked).
                if self.rtc.is_some() {
                    self.rtc_cmd(HostCmd::Kick { peer, reason: "Removed by the host".into() });
                } else {
                    self.send(json!({"type":"kick","target":peer,"reason":"Removed by the host"}));
                }
                None
            }
            Ev::Pipe(e) => self.on_pipeline(e),
            Ev::Audio(AudioEvent::Packet { data, pts_48k }) => {
                self.rtc_cmd(HostCmd::Audio { data: data.into(), pts_48k });
                None
            }
            Ev::Audio(AudioEvent::Started { mode, fallback }) => {
                eprintln!("session: audio started {mode:?} (fallback={fallback})");
                None
            }
            Ev::Audio(AudioEvent::Error(e)) => {
                eprintln!("session: audio warning: {e}");
                None
            }
            Ev::Rtc(e) => self.on_rtc(e),
            Ev::Viewer(e) => self.on_viewer(e),
        }
    }

    fn on_viewer(&mut self, e: ViewerEvent) -> Option<End> {
        match e {
            ViewerEvent::Answer { sdp } => {
                if let Some(host) = &self.host_id {
                    self.send(json!({"type": "answer", "target": host, "sdp": sdp}));
                }
            }
            ViewerEvent::Connected => {
                eprintln!("session: viewer connected");
                ui::update(|v| {
                    v.status = "Live".into();
                    v.live_video = true;
                });
            }
            ViewerEvent::Video { data, pts_90k, contiguous } => {
                if !contiguous {
                    if let Some(v) = &self.viewer_rtc {
                        v.send(ViewerCmd::RequestKeyframe);
                    }
                }
                if let Some(dtx) = &self.decode_tx {
                    let pts_100ns = (pts_90k as i64) * 1000 / 9;
                    let _ = dtx.send((data, pts_100ns));
                }
            }
            ViewerEvent::Audio { data, .. } => {
                self.watch_audio.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Some(pb) = &self.playback {
                    pb.push(data);
                }
            }
            ViewerEvent::Control { json } => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
                    match v.get("type").and_then(|t| t.as_str()) {
                        Some("kicked") => {
                            let reason = v.get("reason").and_then(|r| r.as_str()).unwrap_or("Removed by the host").to_string();
                            return Some((EndReason::Kicked, reason));
                        }
                        Some("paused") | Some("minimized") => {
                            ui::update(|view| {
                                view.live_video = false;
                                view.status = "Host paused".into();
                            });
                        }
                        Some("resumed") => {
                            ui::update(|view| {
                                view.live_video = true;
                                view.status = "Live".into();
                            });
                        }
                        _ => {}
                    }
                }
            }
            ViewerEvent::Ice { state } => eprintln!("session: viewer ICE {state}"),
            ViewerEvent::Closed { reason } => return Some((EndReason::Error, format!("viewer closed: {reason}"))),
            ViewerEvent::Info(m) => eprintln!("session: {m}"),
        }
        None
    }
}

fn run_decoder(
    rx: Receiver<(Vec<u8>, i64)>,
    tx: Sender<Ev>,
    audio_count: Arc<std::sync::atomic::AtomicU64>,
    headless: bool,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    }
    let Ok(adapters) = gpu::adapters() else { return };
    let Some(adapter) = adapters.into_iter().next() else { return };
    let Ok(gpu) = Gpu::new(&adapter) else { return };
    let mut dec = match H264Decoder::new(&gpu) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("session: decoder init failed: {e}");
            return;
        }
    };
    let mut renderer = if !headless {
        ui::video_hwnd().and_then(|vh| {
            let (w, h) = ui::video_size();
            VideoRenderer::new(&gpu, vh, w, h).ok()
        })
    } else {
        None
    };

    let mut frames_total = 0u64;
    let mut last_log = Instant::now();
    let mut last_res = (0u32, 0u32);
    while let Ok((au, pts)) = rx.recv() {
        match dec.decode(&au, pts) {
            Ok(frames) => {
                for f in frames {
                    frames_total += 1;
                    last_res = (f.width, f.height);
                    if let Some(r) = &mut renderer {
                        let (ww, wh) = ui::video_size();
                        if let Err(e) = r.present(&f, ww, wh) {
                            eprintln!("session: present warning: {e}");
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("session: decode error (requesting keyframe): {e}");
                let _ = tx.send(Ev::Viewer(ViewerEvent::Info("decode error".into())));
            }
        }
        if last_log.elapsed() >= Duration::from_secs(1) {
            let ac = audio_count.load(std::sync::atomic::Ordering::Relaxed);
            eprintln!("session: viewer frames={frames_total} audio={ac} res={}x{}", last_res.0, last_res.1);
            last_log = Instant::now();
        }
    }
    drop(renderer);
    drop(dec);
    drop(gpu);
    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
}
