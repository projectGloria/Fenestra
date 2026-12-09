//! Signaling WebSocket client (`docs/PROTOCOL.md`).
//!
//! One thread owns the socket. It reads with a short timeout so it can also
//! flush queued outgoing messages and send the 25 s `ping` heartbeat. This
//! thread only exists inside the session child (never in the launcher), so its
//! periodic wakeups do not touch the launcher's zero-idle-wakeup gate.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// Read timeout = worst-case latency for an outgoing message.
const POLL: Duration = Duration::from_millis(20);
const HEARTBEAT: Duration = Duration::from_secs(25);

/// Application close codes (`docs/PROTOCOL.md`).
pub mod close {
    pub const UNAUTHORIZED: u16 = 4001;
    pub const ROOM_FULL: u16 = 4003;
    pub const HOST_NOT_PRESENT: u16 = 4004;
    pub const KICKED: u16 = 4008;
    pub const REPLACED: u16 = 4009;
    pub const EXPIRED: u16 = 4010;
    pub const RATE_LIMITED: u16 = 4029;
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ViewerInfo {
    pub peer_id: String,
    pub joined_at: u64,
}

/// Server -> client messages.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ServerMsg {
    RoomCreated { room_code: String, host_token: String },
    RoomState { viewers: Vec<ViewerInfo> },
    Joined { room_code: String },
    Offer { sdp: String, from: String },
    Answer { sdp: String, from: String },
    Renegotiate { sdp: String, from: String },
    Ice { candidate: Value, from: String },
    PeerLeft { peer_id: String },
    Kicked { reason: String },
    Error { code: String, message: String },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SignalEvent {
    Open,
    Message(ServerMsg),
    /// The connection is gone (or never opened). `code` is the WebSocket
    /// close code when the server sent one. Always the last event.
    Closed { code: Option<u16>, reason: String },
}

enum Out {
    Text(String),
    Close,
}

pub struct SignalClient {
    out: Sender<Out>,
    thread: Option<JoinHandle<()>>,
}

impl SignalClient {
    /// Connect in the background. Events (starting with `Open` or `Closed`)
    /// are delivered on the client thread.
    pub fn connect(url: String, mut on: impl FnMut(SignalEvent) + Send + 'static) -> Self {
        let (out, rx) = mpsc::channel::<Out>();
        let thread = std::thread::Builder::new()
            .name("fenestra-signal".into())
            .spawn(move || {
                let mut ws = match tungstenite::connect(url.as_str()) {
                    Ok((ws, _)) => ws,
                    Err(e) => return on(SignalEvent::Closed { code: None, reason: e.to_string() }),
                };
                set_read_timeout(&ws, Some(POLL));
                on(SignalEvent::Open);
                let mut last_ping = Instant::now();
                loop {
                    loop {
                        match rx.try_recv() {
                            Ok(Out::Text(t)) => {
                                if let Err(e) = ws.send(Message::text(t)) {
                                    return on(SignalEvent::Closed { code: None, reason: e.to_string() });
                                }
                            }
                            Ok(Out::Close) | Err(TryRecvError::Disconnected) => {
                                let _ = ws.close(None);
                                let deadline = Instant::now() + Duration::from_millis(500);
                                while Instant::now() < deadline {
                                    match ws.read() {
                                        Err(tungstenite::Error::Io(e)) if is_timeout(&e) => {}
                                        Err(_) => break,
                                        Ok(_) => {}
                                    }
                                }
                                return on(SignalEvent::Closed { code: None, reason: "closed by client".into() });
                            }
                            Err(TryRecvError::Empty) => break,
                        }
                    }
                    if last_ping.elapsed() >= HEARTBEAT {
                        last_ping = Instant::now();
                        let _ = ws.send(Message::text("ping"));
                    }
                    match ws.read() {
                        Ok(Message::Text(t)) => {
                            if t.as_str() == "pong" {
                                continue;
                            }
                            match serde_json::from_str::<ServerMsg>(t.as_str()) {
                                Ok(m) => on(SignalEvent::Message(m)),
                                Err(e) => eprintln!("signaling: unparsable message ({e}): {}", t.as_str()),
                            }
                        }
                        Ok(Message::Close(f)) => {
                            let (code, reason) = f.map(|f| (Some(u16::from(f.code)), f.reason.to_string())).unwrap_or((None, String::new()));
                            // Let tungstenite finish the closing handshake.
                            let _ = ws.flush();
                            return on(SignalEvent::Closed { code, reason });
                        }
                        Ok(_) => {}
                        Err(tungstenite::Error::Io(e)) if is_timeout(&e) => {}
                        Err(e) => return on(SignalEvent::Closed { code: None, reason: e.to_string() }),
                    }
                }
            })
            .expect("spawn signaling thread");
        Self { out, thread: Some(thread) }
    }

    pub fn send(&self, msg: &Value) {
        let _ = self.out.send(Out::Text(msg.to_string()));
    }

    /// Close the socket and join the thread.
    pub fn close(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let _ = self.out.send(Out::Close);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for SignalClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

fn set_read_timeout(ws: &WebSocket<MaybeTlsStream<TcpStream>>, t: Option<Duration>) {
    let sock = match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s,
        MaybeTlsStream::Rustls(s) => &s.sock,
        _ => return,
    };
    let _ = sock.set_read_timeout(t);
    let _ = sock.set_nodelay(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_server_messages() {
        let m: ServerMsg = serde_json::from_str(r#"{"type":"room-created","room_code":"x7k9p2","host_token":"t"}"#).unwrap();
        assert_eq!(m, ServerMsg::RoomCreated { room_code: "x7k9p2".into(), host_token: "t".into() });
        let m: ServerMsg = serde_json::from_str(r#"{"type":"room-state","viewers":[{"peer_id":"v1","joined_at":5}]}"#).unwrap();
        assert_eq!(m, ServerMsg::RoomState { viewers: vec![ViewerInfo { peer_id: "v1".into(), joined_at: 5 }] });
        let m: ServerMsg = serde_json::from_str(r#"{"type":"ice","candidate":{"candidate":"c"},"from":"v1"}"#).unwrap();
        assert!(matches!(m, ServerMsg::Ice { .. }));
        let m: ServerMsg = serde_json::from_str(r#"{"type":"something-new","x":1}"#).unwrap();
        assert_eq!(m, ServerMsg::Unknown);
    }
}
