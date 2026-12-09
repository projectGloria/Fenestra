//! Host-side WebRTC: one thread, one UDP socket, one str0m `Rtc` per viewer.
//!
//! The session engine drives it with [`HostCmd`] and hears back through a
//! callback of [`HostEvent`]. The thread blocks in `recv_from` until the
//! earliest str0m timeout; commands wake it with a 1-byte loopback datagram
//! so an access unit is packetised the moment it is submitted (no polling).
//!
//! Policy (spec §5, Phase 3):
//! * The offer carries exactly one codec: H.264, packetization-mode=1, with
//!   the profile-level-id of the encoder that is running. No VP8 fallback.
//! * An answer without a matching H.264 payload refuses the peer (Firefox
//!   against a High/Main stream). The room is never renegotiated down.
//! * A peer receives nothing until the first IDR after it connects; the
//!   engine forces that IDR on [`HostEvent::NeedKeyframe`].
//! * ICE restart: automatic after 3 s in `Disconnected`, on a change of the
//!   primary IPv4 address, or on request. Sent as `renegotiate`.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Once};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::channel::ChannelId;
use str0m::format::{Codec, FormatParams};
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

/// Payload types used in our offer.
const PT_H264: u8 = 96;
const PT_RTX: u8 = 97;
const PT_OPUS: u8 = 111;
/// A peer that is not connected this long after its offer is dropped.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// ICE `Disconnected` this long triggers an ICE restart.
const RESTART_AFTER: Duration = Duration::from_secs(3);
/// After a restart, a peer that has not reconnected this long is dropped.
const DISCONNECTED_GIVE_UP: Duration = Duration::from_secs(30);
/// `kicked` is sent on the DataChannel, then the peer is closed after this.
const KICK_GRACE: Duration = Duration::from_millis(300);
const IP_CHECK: Duration = Duration::from_secs(2);
const STUN_SERVERS: &[&str] = &["stun.l.google.com:19302", "stun.cloudflare.com:3478"];

pub enum HostCmd {
    /// Encoder profile-level-id (e.g. 0x42e02a). Changing it re-offers every peer.
    SetProfile(u32),
    /// New viewer, or a viewer that rejoined (replaces an existing peer of that id).
    AddPeer(String),
    RemovePeer(String),
    Answer { peer: String, sdp: String },
    /// `candidate:` line from the viewer's trickle ICE.
    RemoteIce { peer: String, candidate: String },
    Au { data: Arc<[u8]>, pts_100ns: i64, keyframe: bool },
    Audio { data: Arc<[u8]>, pts_48k: u64 },
    /// JSON text on the control DataChannel; `None` = every peer.
    Control { peer: Option<String>, json: String },
    Kick { peer: String, reason: String },
    /// `None` = every peer.
    IceRestart(Option<String>),
    Stop,
}

#[derive(Debug, Clone)]
pub enum HostEvent {
    Offer { peer: String, sdp: String, renegotiate: bool },
    Connected { peer: String },
    /// The peer needs an IDR to start (late joiner) or asked for one (PLI/FIR).
    NeedKeyframe { peer: String, why: &'static str },
    /// ICE state, for logs and tests.
    Ice { peer: String, state: String },
    /// Answer could not decode the offered H.264; the peer has been closed.
    Refused { peer: String, reason: String, firefox: bool },
    /// The kick grace period is over and the peer is closed; send the signaling kick now.
    Kicked { peer: String, reason: String },
    /// Peer closed for another reason (timeout, error, removed).
    Closed { peer: String, reason: String },
    /// Per-peer egress, once per second while connected.
    Stats { peer: String, bytes: u64, packets: u64, plis: u64, firs: u64, nacks: u64, rtt_ms: Option<f64> },
    Info(String),
}

pub struct RtcHost {
    tx: Sender<HostCmd>,
    waker: UdpSocket,
    port: Arc<AtomicU16>,
    thread: Option<JoinHandle<()>>,
}

impl RtcHost {
    pub fn start(on: impl FnMut(HostEvent) + Send + 'static) -> Result<Self, String> {
        static CRYPTO: Once = Once::new();
        CRYPTO.call_once(|| str0m::crypto::from_feature_flags().install_process_default());
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| format!("udp bind: {e}"))?;
        let port = Arc::new(AtomicU16::new(sock.local_addr().map_err(|e| e.to_string())?.port()));
        let waker = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("udp bind: {e}"))?;
        let waker_addr = waker.local_addr().map_err(|e| e.to_string())?;
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("rtc-host".into())
            .spawn(move || Worker::new(sock, waker_addr, rx, Box::new(on)).run())
            .map_err(|e| e.to_string())?;
        Ok(Self { tx, waker, port, thread: Some(thread) })
    }

    pub fn send(&self, c: HostCmd) {
        if self.tx.send(c).is_ok() {
            let _ = self.waker.send_to(&[0], (Ipv4Addr::LOCALHOST, self.port.load(Ordering::Relaxed)));
        }
    }

    pub fn stop(mut self) {
        self.send(HostCmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for RtcHost {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = self.tx.send(HostCmd::Stop);
            let _ = self.waker.send_to(&[0], (Ipv4Addr::LOCALHOST, self.port.load(Ordering::Relaxed)));
            let _ = t.join();
        }
    }
}

/// IPv4 address of the interface that holds the default route (no packet is sent).
pub(crate) fn primary_ipv4() -> Option<Ipv4Addr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(8, 8, 8, 8), 80)).ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(v) if !v.is_unspecified() => Some(v),
        _ => None,
    }
}

struct Peer {
    id: String,
    rtc: Rtc,
    mid: Mid,
    audio_mid: Mid,
    chan: ChannelId,
    chan_open: bool,
    pending: Option<SdpPendingOffer>,
    created: Instant,
    connected: bool,
    /// Drop AUs until an IDR goes out to this peer.
    need_key: bool,
    disconnected_at: Option<Instant>,
    restarted_at: Option<Instant>,
    kick: Option<(Instant, String)>,
    dead: Option<String>,
    pt: Option<Pt>,
    audio_pt: Option<Pt>,
}

struct Worker {
    sock: UdpSocket,
    waker: SocketAddr,
    rx: Receiver<HostCmd>,
    on: Box<dyn FnMut(HostEvent) + Send>,
    ip: Ipv4Addr,
    srflx: Option<SocketAddr>,
    profile: Option<u32>,
    peers: HashMap<String, Peer>,
    /// Peers added before the encoder profile was known.
    waiting: Vec<String>,
    next_ip_check: Instant,
    stop: bool,
}

impl Worker {
    fn new(sock: UdpSocket, waker: SocketAddr, rx: Receiver<HostCmd>, on: Box<dyn FnMut(HostEvent) + Send>) -> Self {
        let ip = primary_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        let mut w = Self { sock, waker, rx, on, ip, srflx: None, profile: None, peers: HashMap::new(), waiting: vec![], next_ip_check: Instant::now() + IP_CHECK, stop: false };
        w.srflx = w.stun();
        let msg = format!("rtc: host {}:{} srflx {:?}", w.ip, w.port(), w.srflx);
        (w.on)(HostEvent::Info(msg));
        w
    }

    fn port(&self) -> u16 {
        self.sock.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    fn host_addr(&self) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(self.ip), self.port())
    }

    fn run(mut self) {
        let mut buf = vec![0u8; 2000];
        while !self.stop {
            while let Ok(c) = self.rx.try_recv() {
                self.command(c);
            }
            if self.stop {
                break;
            }
            let now = Instant::now();
            for p in self.peers.values_mut() {
                if p.dead.is_none() {
                    if let Err(e) = p.rtc.handle_input(Input::Timeout(now)) {
                        p.dead = Some(format!("rtc error: {e}"));
                    }
                }
            }
            let next = self.drive();
            self.housekeeping();
            let wait = next.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
            let _ = self.sock.set_read_timeout(Some(wait));
            // Timeouts, and WSAECONNRESET from ICMP port-unreachable: both harmless.
            if let Ok((n, src)) = self.sock.recv_from(&mut buf) {
                if src == self.waker {
                    continue;
                }
                self.packet(src, &buf[..n]);
            }
        }
        for p in self.peers.values_mut() {
            p.rtc.disconnect();
        }
    }

    fn emit(&mut self, e: HostEvent) {
        (self.on)(e);
    }

    /// Poll every peer until it has nothing left to send; return the earliest timeout.
    fn drive(&mut self) -> Instant {
        let mut next = Instant::now() + Duration::from_millis(500);
        let mut events = vec![];
        for p in self.peers.values_mut() {
            while p.dead.is_none() {
                match p.rtc.poll_output() {
                    Ok(Output::Timeout(t)) => {
                        next = next.min(t);
                        break;
                    }
                    Ok(Output::Transmit(t)) => {
                        let _ = self.sock.send_to(&t.contents, t.destination);
                    }
                    Ok(Output::Event(e)) => peer_event(p, e, &mut events),
                    Err(e) => p.dead = Some(format!("rtc error: {e}")),
                }
            }
        }
        for e in events {
            self.emit(e);
        }
        next
    }

    fn packet(&mut self, src: SocketAddr, data: &[u8]) {
        let now = Instant::now();
        let Ok(contents) = data.try_into() else { return };
        let input = Input::Receive(now, Receive { proto: Protocol::Udp, source: src, destination: self.host_addr(), contents });
        if let Some(p) = self.peers.values_mut().find(|p| p.dead.is_none() && p.rtc.accepts(&input)) {
            if let Err(e) = p.rtc.handle_input(input) {
                p.dead = Some(format!("rtc error: {e}"));
            }
        }
    }

    fn housekeeping(&mut self) {
        let now = Instant::now();
        let mut restart = vec![];
        let mut kicked = vec![];
        for p in self.peers.values_mut() {
            if p.dead.is_some() {
                continue;
            }
            if let Some((at, reason)) = &p.kick {
                if now >= *at {
                    kicked.push((p.id.clone(), reason.clone()));
                }
                continue;
            }
            if !p.connected && now.duration_since(p.created) > CONNECT_TIMEOUT {
                p.dead = Some("not connected within 30 s".into());
            } else if let Some(d) = p.disconnected_at {
                let since = now.duration_since(d);
                if since > DISCONNECTED_GIVE_UP {
                    p.dead = Some("connection lost".into());
                } else if since > RESTART_AFTER && p.restarted_at.is_none_or(|r| now.duration_since(r) > Duration::from_secs(10)) {
                    restart.push(p.id.clone());
                }
            }
        }
        for (id, reason) in kicked {
            if let Some(mut p) = self.peers.remove(&id) {
                p.rtc.disconnect();
                self.emit(HostEvent::Kicked { peer: id, reason });
            }
        }
        let dead: Vec<_> = self.peers.values().filter(|p| p.dead.is_some()).map(|p| p.id.clone()).collect();
        for id in dead {
            if let Some(mut p) = self.peers.remove(&id) {
                p.rtc.disconnect();
                self.emit(HostEvent::Closed { peer: id, reason: p.dead.unwrap_or_default() });
            }
        }
        for id in restart {
            self.ice_restart(&id, "disconnected for 3 s");
        }
        if now >= self.next_ip_check {
            self.next_ip_check = now + IP_CHECK;
            if let Some(ip) = primary_ipv4() {
                if ip != self.ip {
                    let old = self.ip;
                    self.ip = ip;
                    self.srflx = self.stun();
                    let msg = format!("rtc: primary address {old} -> {ip}; srflx {:?}; ICE restart for every peer", self.srflx);
                    self.emit(HostEvent::Info(msg));
                    let ids: Vec<_> = self.peers.keys().cloned().collect();
                    for id in ids {
                        self.add_candidates(&id);
                        self.ice_restart(&id, "address change");
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ commands

    fn command(&mut self, c: HostCmd) {
        match c {
            HostCmd::Stop => self.stop = true,
            HostCmd::SetProfile(plid) => {
                if self.profile == Some(plid) {
                    return;
                }
                self.profile = Some(plid);
                let mut ids: Vec<String> = self.peers.keys().cloned().collect();
                ids.append(&mut self.waiting);
                for id in ids {
                    if let Some(mut p) = self.peers.remove(&id) {
                        p.rtc.disconnect();
                    }
                    self.add_peer(id);
                }
            }
            HostCmd::AddPeer(id) => {
                if let Some(mut p) = self.peers.remove(&id) {
                    p.rtc.disconnect();
                }
                if self.profile.is_some() {
                    self.add_peer(id);
                } else if !self.waiting.contains(&id) {
                    self.waiting.push(id);
                }
            }
            HostCmd::RemovePeer(id) => {
                self.waiting.retain(|w| w != &id);
                if let Some(mut p) = self.peers.remove(&id) {
                    p.rtc.disconnect();
                    self.emit(HostEvent::Closed { peer: id, reason: "left the room".into() });
                }
            }
            HostCmd::Answer { peer, sdp } => self.answer(&peer, &sdp),
            HostCmd::RemoteIce { peer, candidate } => {
                if let Some(p) = self.peers.get_mut(&peer) {
                    // mDNS (.local) and end-of-candidates are not usable here; peer-reflexive covers mDNS hosts.
                    if let Ok(c) = Candidate::from_sdp_string(candidate.trim()) {
                        p.rtc.add_remote_candidate(c);
                    }
                }
            }
            HostCmd::Au { data, pts_100ns, keyframe } => {
                let now = Instant::now();
                let t = MediaTime::new((pts_100ns.max(0) as u64) * 9 / 1000, Frequency::NINETY_KHZ);
                for p in self.peers.values_mut() {
                    if !p.connected || p.kick.is_some() || p.dead.is_some() {
                        continue;
                    }
                    if p.need_key && !keyframe {
                        continue;
                    }
                    let Some(pt) = p.pt else { continue };
                    let Some(w) = p.rtc.writer(p.mid) else { continue };
                    match w.write(pt, now, t, data.clone()) {
                        Ok(()) => p.need_key = false,
                        Err(e) => p.dead = Some(format!("write: {e}")),
                    }
                }
            }
            HostCmd::Audio { data, pts_48k } => {
                let now = Instant::now();
                let t = MediaTime::new(pts_48k, Frequency::FORTY_EIGHT_KHZ);
                for p in self.peers.values_mut() {
                    if !p.connected || p.kick.is_some() || p.dead.is_some() {
                        continue;
                    }
                    let Some(pt) = p.audio_pt else { continue };
                    let Some(w) = p.rtc.writer(p.audio_mid) else { continue };
                    if let Err(e) = w.write(pt, now, t, data.clone()) {
                        p.dead = Some(format!("audio write: {e}"));
                    }
                }
            }
            HostCmd::Control { peer, json } => {
                for p in self.peers.values_mut() {
                    if peer.as_ref().is_none_or(|id| id == &p.id) && p.chan_open {
                        if let Some(mut ch) = p.rtc.channel(p.chan) {
                            let _ = ch.write(false, json.as_bytes());
                        }
                    }
                }
            }
            HostCmd::Kick { peer, reason } => {
                self.waiting.retain(|w| w != &peer);
                let msg = serde_json::json!({"type": "kicked", "reason": reason}).to_string();
                match self.peers.get_mut(&peer) {
                    Some(p) if p.chan_open => {
                        if let Some(mut ch) = p.rtc.channel(p.chan) {
                            let _ = ch.write(false, msg.as_bytes());
                        }
                        p.kick = Some((Instant::now() + KICK_GRACE, reason));
                    }
                    Some(_) => {
                        if let Some(mut p) = self.peers.remove(&peer) {
                            p.rtc.disconnect();
                        }
                        self.emit(HostEvent::Kicked { peer, reason });
                    }
                    None => self.emit(HostEvent::Kicked { peer, reason }),
                }
            }
            HostCmd::IceRestart(target) => {
                let ids: Vec<_> = self.peers.keys().filter(|id| target.as_ref().is_none_or(|t| t == *id)).cloned().collect();
                for id in ids {
                    self.ice_restart(&id, "requested");
                }
            }
        }
    }

    fn add_candidates(&mut self, id: &str) {
        let host = self.host_addr();
        let srflx = self.srflx;
        let Some(p) = self.peers.get_mut(id) else { return };
        if let Ok(c) = Candidate::host(host, "udp") {
            p.rtc.add_local_candidate(c);
        }
        if let Some(s) = srflx {
            if let Ok(c) = Candidate::server_reflexive(s, host, "udp") {
                p.rtc.add_local_candidate(c);
            }
        }
    }

    fn add_peer(&mut self, id: String) {
        let Some(plid) = self.profile else { return };
        let mut cfg = RtcConfig::new().clear_codecs().set_stats_interval(Some(Duration::from_secs(1)));
        cfg.codec_config().add_h264(PT_H264.into(), Some(PT_RTX.into()), true, plid);
        cfg.codec_config().add_config(
            PT_OPUS.into(),
            None,
            Codec::Opus,
            Frequency::FORTY_EIGHT_KHZ,
            Some(2),
            FormatParams {
                min_p_time: Some(20),
                use_inband_fec: Some(true),
                use_dtx: Some(false),
                stereo: Some(true),
                sprop_stereo: Some(true),
                ..Default::default()
            },
        );
        let mut rtc = cfg.build(Instant::now());
        // Candidates must exist before the offer is built (no host-side trickle).
        let host = self.host_addr();
        if let Ok(c) = Candidate::host(host, "udp") {
            rtc.add_local_candidate(c);
        }
        if let Some(s) = self.srflx {
            if let Ok(c) = Candidate::server_reflexive(s, host, "udp") {
                rtc.add_local_candidate(c);
            }
        }
        let mut api = rtc.sdp_api();
        let mid = api.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
        let audio_mid = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        let chan = api.add_channel("control".into());
        let Some((offer, pending)) = api.apply() else {
            self.emit(HostEvent::Closed { peer: id, reason: "could not build an offer".into() });
            return;
        };
        let sdp = offer.to_sdp_string();
        let now = Instant::now();
        self.peers.insert(
            id.clone(),
            Peer { id: id.clone(), rtc, mid, audio_mid, chan, chan_open: false, pending: Some(pending), created: now, connected: false, need_key: true, disconnected_at: None, restarted_at: None, kick: None, dead: None, pt: None, audio_pt: None },
        );
        self.emit(HostEvent::Offer { peer: id, sdp, renegotiate: false });
    }

    fn answer(&mut self, id: &str, sdp: &str) {
        let Some(p) = self.peers.get_mut(id) else { return };
        let Some(pending) = p.pending.take() else { return };
        let firefox = sdp.contains("mozilla") || sdp.contains("SDPARTA");
        let res = SdpAnswer::from_sdp_string(sdp).map_err(|e| e.to_string()).and_then(|a| p.rtc.sdp_api().accept_answer(pending, a).map_err(|e| e.to_string()));
        if let Err(e) = res {
            p.dead = Some(format!("bad answer: {e}"));
            return;
        }
        if p.pt.is_none() {
            p.pt = p.rtc.writer(p.mid).and_then(|w| w.payload_params().find(|pp| pp.spec().codec == Codec::H264).map(|pp| pp.pt()));
            if p.pt.is_none() {
                let reason = if firefox { "This stream requires Chrome or Edge (Firefox cannot decode this H.264 profile)".to_string() } else { "The viewer cannot decode this stream's H.264 profile".to_string() };
                let mut p = self.peers.remove(id).unwrap();
                p.rtc.disconnect();
                self.emit(HostEvent::Refused { peer: id.to_string(), reason, firefox });
                return;
            }
        }
        if p.audio_pt.is_none() {
            p.audio_pt = p.rtc.writer(p.audio_mid).and_then(|w| w.payload_params().find(|pp| pp.spec().codec == Codec::Opus).map(|pp| pp.pt()));
        }
    }

    fn ice_restart(&mut self, id: &str, why: &str) {
        let Some(p) = self.peers.get_mut(id) else { return };
        if p.pending.is_some() || p.kick.is_some() {
            return;
        }
        let mut api = p.rtc.sdp_api();
        api.ice_restart(true);
        let Some((offer, pending)) = api.apply() else { return };
        p.pending = Some(pending);
        p.restarted_at = Some(Instant::now());
        let sdp = offer.to_sdp_string();
        let msg = format!("rtc: ICE restart for {id} ({why})");
        self.emit(HostEvent::Info(msg));
        self.emit(HostEvent::Offer { peer: id.to_string(), sdp, renegotiate: true });
    }

    // ---------------------------------------------------------------- STUN

    /// Server-reflexive address of our socket, or `None` (offline, UDP blocked).
    fn stun(&mut self) -> Option<SocketAddr> {
        let mut tid = [0u8; 12];
        let seed = Instant::now().elapsed().as_nanos() ^ (std::process::id() as u128) << 32 ^ std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
        for (i, b) in tid.iter_mut().enumerate() {
            *b = (seed >> ((i % 16) * 8)) as u8 ^ (i as u8).wrapping_mul(151);
        }
        let mut req = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
        req.extend_from_slice(&tid);
        let mut sent = 0;
        for s in STUN_SERVERS {
            if let Some(a) = s.to_socket_addrs().ok().and_then(|mut it| it.find(|a| a.is_ipv4())) {
                if self.sock.send_to(&req, a).is_ok() {
                    sent += 1;
                }
            }
        }
        if sent == 0 {
            return None;
        }
        let deadline = Instant::now() + Duration::from_millis(800);
        let mut buf = [0u8; 600];
        while Instant::now() < deadline {
            let _ = self.sock.set_read_timeout(Some(deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1))));
            if let Ok((n, _)) = self.sock.recv_from(&mut buf) {
                if let Some(a) = parse_stun_response(&buf[..n], &tid) {
                    return Some(a);
                }
            }
        }
        None
    }
}

fn peer_event(p: &mut Peer, e: Event, out: &mut Vec<HostEvent>) {
    let id = p.id.clone();
    match e {
        Event::Connected => {
            p.connected = true;
            p.need_key = true;
            out.push(HostEvent::Connected { peer: id.clone() });
            out.push(HostEvent::NeedKeyframe { peer: id, why: "joined" });
        }
        Event::IceConnectionStateChange(s) => {
            match s {
                IceConnectionState::Disconnected => {
                    p.disconnected_at.get_or_insert(Instant::now());
                }
                IceConnectionState::Connected | IceConnectionState::Completed if p.disconnected_at.take().is_some() => {
                    // Back after a restart or a blip: resync the decoder.
                    out.push(HostEvent::NeedKeyframe { peer: id.clone(), why: "reconnected" });
                }
                _ => {}
            }
            out.push(HostEvent::Ice { peer: id, state: format!("{s:?}") });
        }
        Event::ChannelOpen(cid, _label) if cid == p.chan => p.chan_open = true,
        Event::ChannelClose(cid) if cid == p.chan => p.chan_open = false,
        Event::KeyframeRequest(r) => {
            out.push(HostEvent::NeedKeyframe { peer: id, why: if matches!(r.kind, str0m::media::KeyframeRequestKind::Fir) { "fir" } else { "pli" } });
        }
        Event::MediaEgressStats(s) => {
            out.push(HostEvent::Stats { peer: id, bytes: s.bytes, packets: s.packets, plis: s.plis, firs: s.firs, nacks: s.nacks, rtt_ms: s.rtt.map(|d| d.as_secs_f64() * 1000.0) });
        }
        Event::Closed => p.dead = Some("closed".into()),
        _ => {}
    }
}

pub(crate) fn parse_stun_response(b: &[u8], tid: &[u8; 12]) -> Option<SocketAddr> {
    if b.len() < 20 || b[0] != 0x01 || b[1] != 0x01 || b[4..8] != [0x21, 0x12, 0xa4, 0x42] || &b[8..20] != tid {
        return None;
    }
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    let body = b.get(20..20 + len)?;
    let mut i = 0;
    let mut mapped = None;
    while i + 4 <= body.len() {
        let ty = u16::from_be_bytes([body[i], body[i + 1]]);
        let l = u16::from_be_bytes([body[i + 2], body[i + 3]]) as usize;
        let v = body.get(i + 4..i + 4 + l)?;
        if v.len() >= 8 && v[1] == 0x01 {
            let port = u16::from_be_bytes([v[2], v[3]]);
            let ip = Ipv4Addr::new(v[4], v[5], v[6], v[7]);
            match ty {
                0x0020 => {
                    let port = port ^ 0x2112;
                    let o = ip.octets();
                    let ip = Ipv4Addr::new(o[0] ^ 0x21, o[1] ^ 0x12, o[2] ^ 0xa4, o[3] ^ 0x42);
                    return Some(SocketAddr::new(IpAddr::V4(ip), port));
                }
                0x0001 => mapped = Some(SocketAddr::new(IpAddr::V4(ip), port)),
                _ => {}
            }
        }
        i += 4 + ((l + 3) & !3);
    }
    mapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_xor_mapped() {
        let tid = [7u8; 12];
        let mut b = vec![0x01, 0x01, 0x00, 0x0c, 0x21, 0x12, 0xa4, 0x42];
        b.extend_from_slice(&tid);
        // XOR-MAPPED-ADDRESS 203.0.113.5:40000
        let port = 40000u16 ^ 0x2112;
        b.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        b.extend_from_slice(&port.to_be_bytes());
        b.extend_from_slice(&[203 ^ 0x21, 0 ^ 0x12, 113 ^ 0xa4, 5 ^ 0x42]);
        assert_eq!(parse_stun_response(&b, &tid), Some("203.0.113.5:40000".parse().unwrap()));
        assert_eq!(parse_stun_response(&b, &[8u8; 12]), None);
    }

    /// Offer carries exactly one H.264 payload (plus RTX) and a DataChannel.
    #[test]
    fn offer_is_h264_only() {
        let (tx, rx) = mpsc::channel();
        let host = RtcHost::start(move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
        host.send(HostCmd::AddPeer("v1".into()));
        host.send(HostCmd::SetProfile(0x42e02a));
        let sdp = loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                HostEvent::Offer { sdp, .. } => break sdp,
                _ => {}
            }
        };
        host.stop();
        let rtpmaps: Vec<_> = sdp.lines().filter(|l| l.starts_with("a=rtpmap:")).collect();
        assert_eq!(rtpmaps.len(), 3, "{sdp}");
        assert!(rtpmaps.iter().any(|l| l.contains("H264/90000")));
        assert!(rtpmaps.iter().any(|l| l.contains("opus/48000/2")));
        assert!(sdp.contains("profile-level-id=42e02a"));
        assert!(sdp.contains("packetization-mode=1"));
        assert!(sdp.contains("useinbandfec=1"));
        assert!(sdp.contains("usedtx=0"));
        assert!(sdp.contains("stereo=1"));
        assert!(sdp.contains("sprop-stereo=1"));
        assert!(sdp.contains("minptime=20"));
        assert!(sdp.contains("m=audio"));
        assert!(sdp.contains("m=application"));
        assert!(sdp.contains("a=sendonly"));
        assert!(sdp.contains("typ host"));
    }
}
