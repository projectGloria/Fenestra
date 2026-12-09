//! Media pipeline for Fenestra.
//!
//! * [`h264`]     – Annex-B / SPS / PPS / slice-header parsing (bitstream verification).
//! * [`profile`]  – H.264 profile fallback chain and LAN/WAN presets.
//! * [`encoder`]  – hardware H.264 Media Foundation Transform (async, D3D11 input).
//! * [`keyframe`] – periodic + on-demand IDR policy with coalescing.
//! * [`verify`]   – session-start bitstream verification driving profile fallback.
//! * [`pipeline`] – capture -> convert -> encode thread producing Annex-B access units.
//! * [`rate`]       – bitrate adherence governor (fps/resolution step-down on overshoot).
//! * [`audio_norm`] – ITU channel downmix + 48 kHz resampler + 20 ms framing.
//! * [`opus`]       – Opus audio encoder (48 kHz stereo, FEC on, DTX off).
//! * [`audio`]      – WASAPI process-tree / system loopback -> Opus pipeline.
//! * [`decoder`]    – WMF D3D11 H.264 decoder (NV12 output).
//! * [`playback`]   – Opus decoder -> WASAPI audio render.

pub mod audio;
pub mod audio_norm;
pub mod decoder;
pub mod encoder;
pub mod h264;
pub mod keyframe;
pub mod opus;
pub mod pipeline;
pub mod playback;
pub mod profile;
pub mod rate;
pub mod verify;

pub use audio::{AudioEvent, AudioMode, AudioPipeline};
pub use decoder::{DecodedFrame, H264Decoder};
pub use pipeline::{EncodedAu, PipelineConfig, PipelineEvent, PipelineStats, VideoPipeline};
pub use playback::AudioPlayback;
pub use profile::{Preset, Profile};
