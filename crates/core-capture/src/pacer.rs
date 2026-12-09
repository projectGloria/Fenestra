//! Frame pacer: admits at most `fps` frames per second at the capture
//! boundary. Excess frames (e.g. a 144 Hz display feeding a 60 fps stream)
//! are dropped before any GPU work is done for them.

use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct FramePacer {
    interval: Duration,
    slack: Duration,
    next_due: Option<Instant>,
}

impl FramePacer {
    pub fn new(fps: u32) -> Self {
        let interval = Duration::from_nanos(1_000_000_000 / fps.max(1) as u64);
        // Tolerate compositor jitter: a 60 Hz source must not be decimated by a
        // 60 fps pacer just because a frame arrived a millisecond early.
        Self { interval, slack: interval / 4, next_due: None }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Returns `true` if a frame arriving at `now` should be kept.
    pub fn admit(&mut self, now: Instant) -> bool {
        match self.next_due {
            Some(due) if now + self.slack < due => false,
            Some(due) => {
                // Stay on the cadence grid unless we fell more than one
                // interval behind (idle gap), in which case re-anchor.
                self.next_due = Some(if now >= due + self.interval { now + self.interval } else { due + self.interval });
                true
            }
            None => {
                self.next_due = Some(now + self.interval);
                true
            }
        }
    }

    pub fn reset(&mut self) {
        self.next_due = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(pacer_fps: u32, source_hz: f64, seconds: f64, jitter_us: i64) -> u32 {
        let mut p = FramePacer::new(pacer_fps);
        let t0 = Instant::now();
        let n = (source_hz * seconds) as u64;
        let mut kept = 0;
        for i in 0..n {
            let ideal = (i as f64 / source_hz * 1e6) as i64;
            let j = if i % 2 == 0 { jitter_us } else { -jitter_us };
            let t = t0 + Duration::from_micros((ideal + j).max(0) as u64);
            if p.admit(t) {
                kept += 1;
            }
        }
        kept
    }

    #[test]
    fn passes_matching_rate_with_jitter() {
        let kept = run(60, 60.0, 10.0, 1500);
        assert!((598..=601).contains(&kept), "kept {kept}");
    }

    #[test]
    fn decimates_144hz_to_60() {
        let kept = run(60, 144.0, 10.0, 300);
        assert!((570..=601).contains(&kept), "kept {kept}");
    }

    #[test]
    fn decimates_240hz_to_30() {
        let kept = run(30, 240.0, 10.0, 0);
        assert!((295..=301).contains(&kept), "kept {kept}");
    }

    #[test]
    fn reanchors_after_idle_gap() {
        let mut p = FramePacer::new(60);
        let t0 = Instant::now();
        assert!(p.admit(t0));
        // Static content: next frame 5 s later must be admitted, and the one
        // right after it must be paced from the new anchor, not from t0.
        let t1 = t0 + Duration::from_secs(5);
        assert!(p.admit(t1));
        assert!(!p.admit(t1 + Duration::from_millis(5)));
        assert!(p.admit(t1 + Duration::from_millis(17)));
    }

    #[test]
    fn never_bursts_after_lag() {
        let mut p = FramePacer::new(60);
        let t0 = Instant::now();
        assert!(p.admit(t0));
        // A 100 ms stall must not let several back-to-back frames through.
        let t1 = t0 + Duration::from_millis(100);
        assert!(p.admit(t1));
        assert!(!p.admit(t1 + Duration::from_millis(1)));
        assert!(!p.admit(t1 + Duration::from_millis(2)));
    }
}
