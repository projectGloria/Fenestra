//! WebRTC session layer for Fenestra.
//!
//! * [`signaling`] – blocking WebSocket client for the signaling protocol
//!   (`docs/PROTOCOL.md`), owned by the session child process for the whole
//!   session (spec §3.E).
//! * [`host`] – str0m peers for the sharing side: one UDP socket, one `Rtc`
//!   per viewer, H.264-only offers, control DataChannel, ICE restart.

pub mod host;
pub mod signaling;
pub mod viewer;

pub use host::{HostCmd, HostEvent, RtcHost};
pub use signaling::{ServerMsg, SignalClient, SignalEvent, ViewerInfo};
pub use viewer::{RtcViewer, ViewerCmd, ViewerEvent};
