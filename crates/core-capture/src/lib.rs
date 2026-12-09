//! Screen capture for Fenestra (spec §2.C, Phase 2).
//!
//! * [`gpu`]     – DXGI adapter enumeration, D3D11 device creation, HDR output probe.
//! * [`wgc`]     – Windows Graphics Capture for monitors and `HWND`s, delivering
//!   frames through a single-slot mailbox (newest frame wins, nothing queues).
//! * [`pacer`]   – frame pacer that drops excess frames at the capture boundary.
//! * [`convert`] – D3D11 VideoProcessor BGRA -> NV12 (BT.709 studio range) with
//!   dynamic resize, letterboxing and HDR surface rejection.
//! * [`picker`]  – the window-enumeration rule for the custom source picker.
//!
//! Raw frames never leave VRAM: no staging textures, no `Map`.

pub mod convert;
pub mod gpu;
pub mod pacer;
pub mod picker;
pub mod wgc;

pub use convert::{ConvertError, Converter};
pub use gpu::{Adapter, Gpu};
pub use pacer::FramePacer;
pub use wgc::{Capture, CaptureSource, CaptureStats, Frame};
