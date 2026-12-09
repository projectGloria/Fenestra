//! Launcher <-> session-child IPC (normative description: `docs/IPC.md`).
//!
//! Transport: the child's inherited stdin/stdout anonymous pipes, carrying
//! UTF-8 JSON, one message per line (`\n`-terminated). Every message has a
//! `type`; the first message in each direction carries `v` (protocol version).
//!
//! This crate is deliberately tiny (serde only) because the launcher links it
//! and the launcher must stay free of GPU / media / WebRTC code.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, Write};

pub const VERSION: u32 = 1;

/// Exit code of a child that ended cleanly after sending [`ToLauncher::Ended`].
pub const EXIT_OK: i32 = 0;
/// Exit code of a child that reported an error via [`ToLauncher::Ended`].
pub const EXIT_REPORTED_ERROR: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Share,
    Watch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresetId {
    Lan,
    Wan,
}

/// What to share. `Pick` makes the child show its own window picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Target {
    Pick,
    /// `index` in EnumDisplayMonitors order; `None` = primary monitor.
    Monitor { index: Option<u32> },
    /// A top-level window handle, as an integer.
    Window { hwnd: u64 },
    /// The first picker-eligible window whose title contains this text.
    Title { contains: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    pub v: u32,
    pub mode: Mode,
    /// Signaling endpoint, e.g. `wss://signal.example.com/room/`.
    pub signaling_url: String,
    /// Base URL of the web viewer; the share link is `viewer_url + room_code`.
    pub viewer_url: String,
    pub peer_id: String,
    pub preset: PresetId,
    /// Share: room to re-join as host (with `host_token`); absent = create.
    /// Watch: room to join as viewer (required).
    pub room_code: Option<String>,
    pub host_token: Option<String>,
    /// Share only.
    pub target: Option<Target>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ToChild {
    Start(Start),
    /// End the session cleanly (child replies `ended` and exits).
    Stop,
    /// Share: ICE-restart every peer now (test hook; restarts also happen
    /// automatically on disconnect and on a primary-address change).
    IceRestart,
    /// Share: kick a viewer exactly as the session window's Kick button does (test hook).
    Kick { peer_id: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EndReason {
    /// Stop from the launcher or the session window.
    Stopped,
    /// The shared window closed.
    SourceClosed,
    /// Kicked by the host (Watch).
    Kicked,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ToLauncher {
    /// First message: the child is alive and has parsed `start`.
    Hello { v: u32, pid: u32 },
    /// Share: the room this session hosts. Sent once per session. A new
    /// `host_token` means a new room was created (store it); on re-join the
    /// same token is echoed.
    Room { room_code: String, host_token: String, share_url: String },
    /// Free-form status for the tray tooltip.
    Status { text: String },
    /// Viewer count changed (Share).
    Viewers { count: u32 },
    /// Last message before a clean exit.
    Ended { reason: EndReason, message: String },
}

/// Serialise one message as a JSON line and flush.
pub fn write_line<T: Serialize>(w: &mut impl Write, msg: &T) -> std::io::Result<()> {
    let mut s = serde_json::to_string(msg).map_err(std::io::Error::other)?;
    s.push('\n');
    w.write_all(s.as_bytes())?;
    w.flush()
}

/// Read one JSON line. `Ok(None)` = EOF (peer gone).
pub fn read_line<T: for<'de> Deserialize<'de>>(r: &mut impl BufRead) -> std::io::Result<Option<T>> {
    let mut s = String::new();
    loop {
        s.clear();
        if r.read_line(&mut s)? == 0 {
            return Ok(None);
        }
        if s.len() > 1 << 20 {
            return Err(std::io::Error::other("ipc line too long"));
        }
        if !s.trim().is_empty() {
            return serde_json::from_str(s.trim()).map(Some).map_err(std::io::Error::other);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        let start = ToChild::Start(Start {
            v: VERSION,
            mode: Mode::Share,
            signaling_url: "ws://127.0.0.1:8787/room/".into(),
            viewer_url: "https://v.example/#".into(),
            peer_id: "h1".into(),
            preset: PresetId::Lan,
            room_code: None,
            host_token: None,
            target: Some(Target::Monitor { index: None }),
        });
        let s = serde_json::to_string(&start).unwrap();
        assert!(s.starts_with(r#"{"type":"start","v":1,"mode":"share""#), "{s}");
        assert!(s.contains(r#""target":{"kind":"monitor","index":null}"#), "{s}");
        assert_eq!(serde_json::to_string(&ToChild::Stop).unwrap(), r#"{"type":"stop"}"#);
        let e = ToLauncher::Ended { reason: EndReason::SourceClosed, message: String::new() };
        assert_eq!(serde_json::to_string(&e).unwrap(), r#"{"type":"ended","reason":"source-closed","message":""}"#);
    }

    #[test]
    fn roundtrip_lines() {
        let mut buf = Vec::new();
        write_line(&mut buf, &ToLauncher::Viewers { count: 2 }).unwrap();
        write_line(&mut buf, &ToLauncher::Status { text: "x".into() }).unwrap();
        let mut r = std::io::Cursor::new(buf);
        assert_eq!(read_line::<ToLauncher>(&mut r).unwrap(), Some(ToLauncher::Viewers { count: 2 }));
        assert_eq!(read_line::<ToLauncher>(&mut r).unwrap(), Some(ToLauncher::Status { text: "x".into() }));
        assert_eq!(read_line::<ToLauncher>(&mut r).unwrap(), None);
    }
}
