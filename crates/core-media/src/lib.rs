//! Media pipeline for Fenestra.
//!
//! * [`h264`]     – Annex-B / SPS / PPS / slice-header parsing (bitstream verification).
//! * [`profile`]  – H.264 profile fallback chain and LAN/WAN presets.
//! * [`encoder`]  – hardware H.264 Media Foundation Transform (async, D3D11 input).
//! * [`keyframe`] – periodic + on-demand IDR policy with coalescing.
//! * [`verify`]   – session-start bitstream verification driving profile fallback.
//! * [`pipeline`] – capture -> convert -> encode thread producing Annex-B access units.
//! * [`rate`]     – bitrate adherence governor (fps/resolution step-down on overshoot).

pub mod encoder;
pub mod h264;
pub mod keyframe;
pub mod pipeline;
pub mod profile;
pub mod rate;
pub mod verify;

pub use pipeline::{EncodedAu, PipelineConfig, PipelineEvent, PipelineStats, VideoPipeline};
pub use profile::{Preset, Profile};
