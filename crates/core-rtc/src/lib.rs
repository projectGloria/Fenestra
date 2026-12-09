//! WebRTC session layer for Fenestra.
//!
//! * [`signaling`] – blocking WebSocket client for the signaling protocol
//!   (`docs/PROTOCOL.md`), owned by the session child process for the whole
//!   session (spec §3.E).

pub mod signaling;

pub use signaling::{ServerMsg, SignalClient, SignalEvent, ViewerInfo};
