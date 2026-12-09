//! Viewer-side WebRTC: one thread, one UDP socket, one str0m `Rtc` receiving
//! H.264 video, Opus audio, and the `control` DataChannel.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Once};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use str0m::change::SdpOffer;
use str0m::format::{Codec, FormatParams};
use str0m::media::{Frequency, KeyframeRequestKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};

use crate::host::{parse_stun_response, primary_ipv4};

const PT_H264_CB: u8 = 96;
const PT_RTX_CB: u8 = 97;
const PT_H264_HIGH: u8 = 98;
const PT_RTX_HIGH: u8 = 99;
const PT_H264_MAIN: u8 = 100;
const PT_RTX_MAIN: u8 = 101;
const PT_OPUS: u8 = 111;
const STUN_SERVERS: &[&str] = &["stun.l.google.com:19302", "stun.cloudflare.com:3478"];

pub enum ViewerCmd {
    Offer { sdp: String },
    RemoteIce { candidate: String },
    RequestKeyframe,
    Stop,
}

#[derive(Debug, Clone)]
pub enum ViewerEvent {
    Answer { sdp: String },
    Connected,
    Video { data: Vec<u8>, pts_90k: u64, contiguous: bool },
    Audio { data: Vec<u8>, pts_48k: u64 },
    Control { json: String },
    Ice { state: String },
    Closed { reason: String },
    Info(String),
}

pub struct RtcViewer {
    tx: Sender<ViewerCmd>,
    waker: UdpSocket,
    port: Arc<AtomicU16>,
    thread: Option<JoinHandle<()>>,
}

impl RtcViewer {
    pub fn start(on: impl FnMut(ViewerEvent) + Send + 'static) -> Result<Self, String> {
        static CRYPTO: Once = Once::new();
        CRYPTO.call_once(|| str0m::crypto::from_feature_flags().install_process_default());
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| format!("udp bind: {e}"))?;
        let port = Arc::new(AtomicU16::new(sock.local_addr().map_err(|e| e.to_string())?.port()));
        let waker = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("udp bind: {e}"))?;
        let waker_addr = waker.local_addr().map_err(|e| e.to_string())?;
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("rtc-viewer".into())
            .spawn(move || Worker::new(sock, waker_addr, rx, Box::new(on)).run())
            .map_err(|e| e.to_string())?;
        Ok(Self { tx, waker, port, thread: Some(thread) })
    }

    pub fn send(&self, c: ViewerCmd) {
        if self.tx.send(c).is_ok() {
            let _ = self.waker.send_to(&[0], (Ipv4Addr::LOCALHOST, self.port.load(Ordering::Relaxed)));
        }
    }

    pub fn stop(mut self) {
        self.send(ViewerCmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for RtcViewer {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = self.tx.send(ViewerCmd::Stop);
            let _ = self.waker.send_to(&[0], (Ipv4Addr::LOCALHOST, self.port.load(Ordering::Relaxed)));
            let _ = t.join();
        }
    }
}

struct Worker {
    sock: UdpSocket,
    waker: SocketAddr,
    rx: Receiver<ViewerCmd>,
    on: Box<dyn FnMut(ViewerEvent) + Send>,
    ip: Ipv4Addr,
    srflx: Option<SocketAddr>,
    rtc: Option<Rtc>,
    video_mid: Option<Mid>,
    stop: bool,
}

impl Worker {
    fn new(sock: UdpSocket, waker: SocketAddr, rx: Receiver<ViewerCmd>, on: Box<dyn FnMut(ViewerEvent) + Send>) -> Self {
        let ip = primary_ipv4().unwrap_or(Ipv4Addr::LOCALHOST);
        let mut w = Self { sock, waker, rx, on, ip, srflx: None, rtc: None, video_mid: None, stop: false };
        w.srflx = w.stun();
        let msg = format!("rtc-viewer: {}:{} srflx {:?}", w.ip, w.port(), w.srflx);
        (w.on)(ViewerEvent::Info(msg));
        w
    }

    fn port(&self) -> u16 {
        self.sock.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    fn host_addr(&self) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(self.ip), self.port())
    }

    fn build_rtc(&self) -> Rtc {
        let mut cfg = RtcConfig::new().clear_codecs();
        {
            let cc = cfg.codec_config();
            cc.add_h264(PT_H264_CB.into(), Some(PT_RTX_CB.into()), true, 0x42e02a);
            cc.add_h264(PT_H264_HIGH.into(), Some(PT_RTX_HIGH.into()), true, 0x64002a);
            cc.add_h264(PT_H264_MAIN.into(), Some(PT_RTX_MAIN.into()), true, 0x4d002a);
            cc.add_config(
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
        }
        let mut rtc = cfg.build(Instant::now());
        let host = self.host_addr();
        if let Ok(c) = Candidate::host(host, "udp") {
            rtc.add_local_candidate(c);
        }
        if let Some(s) = self.srflx {
            if let Ok(c) = Candidate::server_reflexive(s, host, "udp") {
                rtc.add_local_candidate(c);
            }
        }
        rtc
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
            if let Some(rtc) = &mut self.rtc {
                if let Err(e) = rtc.handle_input(Input::Timeout(now)) {
                    (self.on)(ViewerEvent::Closed { reason: format!("rtc error: {e}") });
                    self.rtc = None;
                }
            }
            let next = self.drive();
            let wait = next.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
            let _ = self.sock.set_read_timeout(Some(wait));
            if let Ok((n, src)) = self.sock.recv_from(&mut buf) {
                if src == self.waker {
                    continue;
                }
                self.packet(src, &buf[..n]);
            }
        }
        if let Some(mut rtc) = self.rtc.take() {
            rtc.disconnect();
        }
    }

    fn drive(&mut self) -> Instant {
        let mut next = Instant::now() + Duration::from_millis(500);
        let mut events = Vec::new();
        if let Some(rtc) = &mut self.rtc {
            loop {
                match rtc.poll_output() {
                    Ok(Output::Timeout(t)) => {
                        next = next.min(t);
                        break;
                    }
                    Ok(Output::Transmit(t)) => {
                        let _ = self.sock.send_to(&t.contents, t.destination);
                    }
                    Ok(Output::Event(e)) => match e {
                        Event::Connected => events.push(ViewerEvent::Connected),
                        Event::IceConnectionStateChange(s) => events.push(ViewerEvent::Ice { state: format!("{s:?}") }),
                        Event::ChannelData(d) => {
                            let json = String::from_utf8_lossy(&d.data).into_owned();
                            events.push(ViewerEvent::Control { json });
                        }
                        Event::MediaData(m) => match m.params.spec().codec {
                            Codec::H264 => {
                                self.video_mid = Some(m.mid);
                                if !m.contiguous {
                                    if let Some(mut w) = rtc.writer(m.mid) {
                                        let _ = w.request_keyframe(None, KeyframeRequestKind::Pli);
                                    }
                                }
                                events.push(ViewerEvent::Video {
                                    data: m.data.to_vec(),
                                    pts_90k: m.time.numer(),
                                    contiguous: m.contiguous,
                                });
                            }
                            Codec::Opus => {
                                events.push(ViewerEvent::Audio {
                                    data: m.data.to_vec(),
                                    pts_48k: m.time.numer(),
                                });
                            }
                            _ => {}
                        },
                        Event::Closed => {
                            events.push(ViewerEvent::Closed { reason: "closed".into() });
                            self.rtc = None;
                            break;
                        }
                        _ => {}
                    },
                    Err(e) => {
                        events.push(ViewerEvent::Closed { reason: format!("rtc error: {e}") });
                        self.rtc = None;
                        break;
                    }
                }
            }
        }
        for e in events {
            (self.on)(e);
        }
        next
    }

    fn packet(&mut self, src: SocketAddr, data: &[u8]) {
        let dst = self.host_addr();
        let Some(rtc) = &mut self.rtc else { return };
        let Ok(contents) = data.try_into() else { return };
        let input = Input::Receive(
            Instant::now(),
            Receive { proto: Protocol::Udp, source: src, destination: dst, contents },
        );
        if rtc.accepts(&input) {
            if let Err(e) = rtc.handle_input(input) {
                (self.on)(ViewerEvent::Closed { reason: format!("rtc error: {e}") });
                self.rtc = None;
            }
        }
    }

    fn command(&mut self, c: ViewerCmd) {
        match c {
            ViewerCmd::Stop => self.stop = true,
            ViewerCmd::Offer { sdp } => {
                let offer = match SdpOffer::from_sdp_string(&sdp) {
                    Ok(o) => o,
                    Err(e) => {
                        (self.on)(ViewerEvent::Closed { reason: format!("bad offer: {e}") });
                        return;
                    }
                };
                if self.rtc.is_none() {
                    self.rtc = Some(self.build_rtc());
                }
                let rtc = self.rtc.as_mut().unwrap();
                match rtc.sdp_api().accept_offer(offer) {
                    Ok(ans) => (self.on)(ViewerEvent::Answer { sdp: ans.to_sdp_string() }),
                    Err(e) => (self.on)(ViewerEvent::Closed { reason: format!("accept_offer: {e}") }),
                }
            }
            ViewerCmd::RemoteIce { candidate } => {
                if let Some(rtc) = &mut self.rtc {
                    if let Ok(c) = Candidate::from_sdp_string(candidate.trim()) {
                        rtc.add_remote_candidate(c);
                    }
                }
            }
            ViewerCmd::RequestKeyframe => {
                if let (Some(rtc), Some(mid)) = (&mut self.rtc, self.video_mid) {
                    if let Some(mut w) = rtc.writer(mid) {
                        let _ = w.request_keyframe(None, KeyframeRequestKind::Pli);
                    }
                }
            }
        }
    }

    fn stun(&mut self) -> Option<SocketAddr> {
        let mut tid = [0u8; 12];
        let seed = Instant::now().elapsed().as_nanos()
            ^ (std::process::id() as u128) << 32
            ^ std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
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
        let deadline = Instant::now() + Duration::from_millis(600);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HostCmd, HostEvent, RtcHost};

    #[test]
    fn host_to_viewer_roundtrip() {
        let (htx, hrx) = mpsc::channel();
        let (vtx, vrx) = mpsc::channel();
        let host = RtcHost::start(move |e| {
            let _ = htx.send(e);
        })
        .unwrap();
        let viewer = RtcViewer::start(move |e| {
            let _ = vtx.send(e);
        })
        .unwrap();

        host.send(HostCmd::SetProfile(0x42e02a));
        host.send(HostCmd::AddPeer("v1".into()));

        let offer = loop {
            match hrx.recv_timeout(Duration::from_secs(5)).unwrap() {
                HostEvent::Offer { sdp, .. } => break sdp,
                _ => {}
            }
        };
        viewer.send(ViewerCmd::Offer { sdp: offer });

        let answer = loop {
            match vrx.recv_timeout(Duration::from_secs(5)).unwrap() {
                ViewerEvent::Answer { sdp } => break sdp,
                _ => {}
            }
        };
        host.send(HostCmd::Answer { peer: "v1".into(), sdp: answer });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut h_conn = false;
        let mut v_conn = false;
        while !(h_conn && v_conn) && Instant::now() < deadline {
            if let Ok(HostEvent::Connected { .. }) = hrx.try_recv() {
                h_conn = true;
            }
            if let Ok(ViewerEvent::Connected) = vrx.try_recv() {
                v_conn = true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(h_conn && v_conn, "DTLS/ICE did not connect");

        // Wait briefly for control channel to open, then send H.264 IDR + Opus + Control.
        std::thread::sleep(Duration::from_millis(100));
        let fake_idr: Arc<[u8]> = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x2a, 0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80, 0, 0, 0, 1, 0x65, 0x88, 0x84].into();
        let fake_opus: Arc<[u8]> = vec![0xf8, 0xff, 0xfe].into();
        host.send(HostCmd::Au { data: fake_idr, pts_100ns: 0, keyframe: true });
        host.send(HostCmd::Audio { data: fake_opus, pts_48k: 0 });
        host.send(HostCmd::Control { peer: None, json: r#"{"type":"paused"}"#.into() });

        let (mut got_v, mut got_a, mut got_c) = (false, false, false);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !(got_v && got_a && got_c) && Instant::now() < deadline {
            match vrx.recv_timeout(Duration::from_millis(50)) {
                Ok(ViewerEvent::Video { data, .. }) => {
                    assert!(!data.is_empty());
                    got_v = true;
                }
                Ok(ViewerEvent::Audio { data, .. }) => {
                    assert_eq!(data, vec![0xf8, 0xff, 0xfe]);
                    got_a = true;
                }
                Ok(ViewerEvent::Control { json }) => {
                    assert!(json.contains("paused"));
                    got_c = true;
                }
                _ => {}
            }
        }
        assert!(got_v && got_a && got_c, "got_v={got_v} got_a={got_a} got_c={got_c}");
        viewer.stop();
        host.stop();
    }
}
