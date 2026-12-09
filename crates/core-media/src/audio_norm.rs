//! Audio format normalization: ITU channel downmix, linear resampling to
//! 48 kHz stereo, and framing into 20 ms (960-sample) Opus chunks.

pub const TARGET_RATE: u32 = 48_000;
pub const OPUS_FRAME_SAMPLES: usize = 960; // 20 ms @ 48 kHz
pub const OPUS_FRAME_FLOATS: usize = OPUS_FRAME_SAMPLES * 2; // stereo interleaved

/// Downmix interleaved `f32` PCM with `channels` channels into interleaved
/// stereo (`2` channels).
pub fn downmix_to_stereo(samples: &[f32], channels: u16) -> Vec<f32> {
    let ch = channels as usize;
    if ch == 0 {
        return Vec::new();
    }
    if ch == 2 {
        return samples.to_vec();
    }
    let frames = samples.len() / ch;
    let mut out = Vec::with_capacity(frames * 2);
    const SQRT_HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match ch {
        1 => {
            for &s in &samples[..frames] {
                out.push(s);
                out.push(s);
            }
        }
        6 => {
            // 5.1: FL, FR, FC, LFE, BL, BR (ITU-R BS.775)
            for f in samples.as_chunks::<6>().0 {
                let l = (f[0] + SQRT_HALF * f[2] + SQRT_HALF * f[4]).clamp(-1.0, 1.0);
                let r = (f[1] + SQRT_HALF * f[2] + SQRT_HALF * f[5]).clamp(-1.0, 1.0);
                out.push(l);
                out.push(r);
            }
        }
        8 => {
            // 7.1: FL, FR, FC, LFE, BL, BR, SL, SR
            for f in samples.as_chunks::<8>().0 {
                let l = (f[0] + SQRT_HALF * f[2] + 0.5 * (f[4] + f[6])).clamp(-1.0, 1.0);
                let r = (f[1] + SQRT_HALF * f[2] + 0.5 * (f[5] + f[7])).clamp(-1.0, 1.0);
                out.push(l);
                out.push(r);
            }
        }
        _ => {
            for f in samples.chunks_exact(ch) {
                let (mut l, mut r) = (0.0f32, 0.0f32);
                for (i, &s) in f.iter().enumerate() {
                    if i % 2 == 0 {
                        l += s;
                    } else {
                        r += s;
                    }
                }
                out.push(l.clamp(-1.0, 1.0));
                out.push(r.clamp(-1.0, 1.0));
            }
        }
    }
    out
}

/// Normalizes arbitrary-rate, arbitrary-channel PCM into 20 ms 48 kHz stereo
/// `f32` frames (`1920` floats each).
pub struct AudioNormalizer {
    in_rate: u32,
    in_channels: u16,
    /// Fractional frame position into the current stereo input slice.
    phase: f64,
    /// Last stereo sample `[L, R]` from previous push for interpolation across chunks.
    prev: [f32; 2],
    has_prev: bool,
    buf: Vec<f32>,
}

impl AudioNormalizer {
    pub fn new(in_rate: u32, in_channels: u16) -> Self {
        Self {
            in_rate: in_rate.max(1),
            in_channels: in_channels.max(1),
            phase: 0.0,
            prev: [0.0, 0.0],
            has_prev: false,
            buf: Vec::with_capacity(OPUS_FRAME_FLOATS * 2),
        }
    }

    pub fn set_format(&mut self, in_rate: u32, in_channels: u16) {
        if self.in_rate != in_rate.max(1) || self.in_channels != in_channels.max(1) {
            self.in_rate = in_rate.max(1);
            self.in_channels = in_channels.max(1);
            self.phase = 0.0;
            self.has_prev = false;
        }
    }

    /// Push interleaved `i16` samples and return complete 20 ms 48 kHz stereo frames.
    pub fn push_i16(&mut self, interleaved: &[i16]) -> Vec<Vec<f32>> {
        let f: Vec<f32> = interleaved.iter().map(|&s| s as f32 / 32768.0).collect();
        self.push_f32(&f)
    }

    /// Push interleaved `f32` samples and return complete 20 ms 48 kHz stereo frames.
    pub fn push_f32(&mut self, interleaved: &[f32]) -> Vec<Vec<f32>> {
        let stereo = downmix_to_stereo(interleaved, self.in_channels);
        let in_frames = stereo.len() / 2;
        if in_frames == 0 {
            return Vec::new();
        }
        if self.in_rate == TARGET_RATE {
            self.buf.extend_from_slice(&stereo);
        } else {
            let step = self.in_rate as f64 / TARGET_RATE as f64;
            let sample_at = |idx: isize| -> [f32; 2] {
                if idx < 0 {
                    if self.has_prev { self.prev } else { [stereo[0], stereo[1]] }
                } else {
                    let i = (idx as usize).min(in_frames - 1) * 2;
                    [stereo[i], stereo[i + 1]]
                }
            };
            while self.phase < (in_frames - 1) as f64 {
                let i0 = self.phase.floor() as isize;
                let frac = (self.phase - i0 as f64) as f32;
                let a = sample_at(i0);
                let b = sample_at(i0 + 1);
                self.buf.push(a[0] + (b[0] - a[0]) * frac);
                self.buf.push(a[1] + (b[1] - a[1]) * frac);
                self.phase += step;
            }
            self.phase -= in_frames as f64;
            self.prev = [stereo[(in_frames - 1) * 2], stereo[(in_frames - 1) * 2 + 1]];
            self.has_prev = true;
        }

        let mut frames = Vec::new();
        while self.buf.len() >= OPUS_FRAME_FLOATS {
            let chunk: Vec<f32> = self.buf.drain(..OPUS_FRAME_FLOATS).collect();
            frames.push(chunk);
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_mono_51_71() {
        assert_eq!(downmix_to_stereo(&[0.5, -0.25], 1), vec![0.5, 0.5, -0.25, -0.25]);
        let s51 = downmix_to_stereo(&[0.2, 0.3, 0.4, 0.9, 0.1, 0.0], 6);
        assert_eq!(s51.len(), 2);
        assert!((s51[0] - (0.2 + std::f32::consts::FRAC_1_SQRT_2 * 0.5)).abs() < 1e-5);
        assert!((s51[1] - (0.3 + std::f32::consts::FRAC_1_SQRT_2 * 0.4)).abs() < 1e-5);
        let s71 = downmix_to_stereo(&[0.1, 0.2, 0.0, 0.5, 0.4, 0.2, 0.2, 0.4], 8);
        assert!((s71[0] - 0.4).abs() < 1e-5);
        assert!((s71[1] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn resamples_44100_to_48000_and_frames_20ms() {
        let mut norm = AudioNormalizer::new(44_100, 1);
        // 100 ms of 440 Hz mono @ 44.1 kHz = 4410 samples -> ~4800 stereo frames = 5 x 20 ms Opus frames (or 4-5)
        let mut pcm = Vec::with_capacity(4410);
        for i in 0..4410 {
            pcm.push((i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.5);
        }
        // Push in odd-sized chunks to test accumulation across boundaries.
        let mut frames = Vec::new();
        for chunk in pcm.chunks(333) {
            frames.extend(norm.push_f32(chunk));
        }
        assert!(frames.len() >= 4, "got {} frames", frames.len());
        assert!(frames.iter().all(|f| f.len() == OPUS_FRAME_FLOATS));
        let rms = (frames[0].iter().map(|x| x * x).sum::<f32>() / frames[0].len() as f32).sqrt();
        assert!(rms > 0.25 && rms < 0.45, "unexpected rms {rms}");
    }
}
