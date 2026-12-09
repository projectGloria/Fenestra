//! Opus audio encoder wrapper (48 kHz stereo, 20 ms frames, FEC on, DTX off).

use std::num::NonZeroU32;

use opus1::{Application, Bitrate, Channels, InbandFec, OpusEncoder, SampleRate};

use crate::audio_norm::OPUS_FRAME_SAMPLES;

pub struct OpusAudioEncoder {
    inner: OpusEncoder,
}

impl OpusAudioEncoder {
    pub fn new(bitrate_bps: u32) -> Result<Self, String> {
        let mut inner = OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
            .map_err(|e| format!("opus init: {e:?}"))?;
        let bps = NonZeroU32::new(bitrate_bps.max(500)).unwrap();
        inner.set_bitrate(Bitrate::BitsPerSecond(bps));
        inner.set_inband_fec(InbandFec::On);
        inner.set_dtx(false);
        inner.set_packet_loss_perc(5).map_err(|e| format!("opus loss: {e:?}"))?;
        Ok(Self { inner })
    }

    /// Encode one 20 ms 48 kHz stereo frame (`1920` `f32` samples).
    pub fn encode_frame(&mut self, stereo_960: &[f32]) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; 1275];
        let n = self
            .inner
            .encode(stereo_960, OPUS_FRAME_SAMPLES, &mut out)
            .map_err(|e| format!("opus encode: {e:?}"))?;
        out.truncate(n);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus1::OpusDecoder;

    #[test]
    fn encodes_and_decodes_440hz_stereo() {
        let mut enc = OpusAudioEncoder::new(96_000).unwrap();
        let mut dec = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap();
        let mut pcm = Vec::with_capacity(OPUS_FRAME_SAMPLES * 2);
        for i in 0..OPUS_FRAME_SAMPLES {
            let s = (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.4;
            pcm.push(s);
            pcm.push(s);
        }
        let pkt = enc.encode_frame(&pcm).unwrap();
        assert!(!pkt.is_empty());
        let mut out = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
        let decoded = dec.decode(&pkt, OPUS_FRAME_SAMPLES, &mut out).unwrap();
        assert_eq!(decoded, OPUS_FRAME_SAMPLES);
        let rms = (out.iter().map(|x| x * x).sum::<f32>() / out.len() as f32).sqrt();
        assert!(rms > 0.01, "decoded rms too low: {rms}");
    }
}
