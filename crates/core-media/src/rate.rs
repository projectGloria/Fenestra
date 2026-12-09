//! Bitrate adherence governor (Phase 3, D4 disposition).
//!
//! Some hardware MFTs (notably Intel Quick Sync) treat `MeanBitRate` as
//! advisory and can overshoot CBR targets by 20–53 % on full-motion content.
//! When emitted bitrate stays above `1.15 * target` for 5 consecutive 1-second
//! windows, [`RateGovernor`] steps down frame rate (`60 -> 48 -> 40 -> 30`)
//! and then resolution (`1080p -> 720p -> 540p` at 30 fps) while keeping the
//! original target bitrate. There is intentionally no automatic step-up within
//! a session (avoids oscillation against an advisory rate controller).

use std::time::{Duration, Instant};

use crate::profile::Preset;

const WINDOW: Duration = Duration::from_secs(1);
const SETTLE: Duration = Duration::from_secs(2);
const OVER_STREAK_LIMIT: u32 = 5;

#[derive(Debug, Clone)]
pub struct RateGovernor {
    target_bps: u32,
    window_start: Option<Instant>,
    window_bytes: u64,
    settle_until: Instant,
    over_streak: u32,
    pub stepdowns: u32,
}

impl RateGovernor {
    pub fn new(target_bps: u32, now: Instant) -> Self {
        Self {
            target_bps,
            window_start: None,
            window_bytes: 0,
            settle_until: now + SETTLE,
            over_streak: 0,
            stepdowns: 0,
        }
    }

    pub fn reset(&mut self, target_bps: u32, now: Instant) {
        self.target_bps = target_bps;
        self.window_start = None;
        self.window_bytes = 0;
        self.settle_until = now + SETTLE;
        self.over_streak = 0;
    }

    /// Record one emitted access unit. Returns `Some(next_preset)` when
    /// sustained overshoot triggers a step-down.
    pub fn observe(&mut self, bytes: usize, now: Instant, current: Preset) -> Option<Preset> {
        if now < self.settle_until {
            return None;
        }
        let start = *self.window_start.get_or_insert(now);
        self.window_bytes += bytes as u64;
        let dt = now.duration_since(start);
        if dt < WINDOW {
            return None;
        }
        let bps = (self.window_bytes as f64 * 8.0) / dt.as_secs_f64();
        let limit = self.target_bps as f64 * 1.15;
        self.window_start = Some(now);
        self.window_bytes = 0;
        if bps > limit {
            self.over_streak += 1;
        } else {
            self.over_streak = 0;
        }
        if self.over_streak >= OVER_STREAK_LIMIT {
            self.over_streak = 0;
            if let Some(next) = step_down(current, self.target_bps) {
                self.settle_until = now + SETTLE;
                self.window_start = None;
                self.stepdowns += 1;
                return Some(next);
            }
        }
        None
    }
}

pub fn step_down(p: Preset, target_bps: u32) -> Option<Preset> {
    let next_fps = match p.fps {
        50.. => Some(48),
        41..=49 => Some(40),
        31..=40 => Some(30),
        _ => None,
    };
    if let Some(fps) = next_fps {
        return Some(Preset { name: p.name, width: p.width, height: p.height, fps, bitrate: target_bps });
    }
    let (w, h) = match (p.width, p.height) {
        (1920, 1080) => (1280, 720),
        (1280, 720) => (960, 540),
        _ => return None,
    };
    Some(Preset { name: p.name, width: w, height: h, fps: 30, bitrate: target_bps })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_window(gov: &mut RateGovernor, preset: &mut Preset, t: &mut Instant, bps: u64) -> Option<Preset> {
        let bytes_per_tick = (bps / 8 / 10) as usize;
        for _ in 0..10 {
            *t += Duration::from_millis(100);
            if let Some(next) = gov.observe(bytes_per_tick, *t, *preset) {
                *preset = next;
                return Some(next);
            }
        }
        None
    }

    #[test]
    fn under_threshold_and_brief_spikes_stay_steady() {
        let t0 = Instant::now();
        let mut t = t0 + Duration::from_secs(3);
        let mut p = Preset::LAN;
        let mut gov = RateGovernor::new(p.bitrate, t0);
        // 4 s over 1.15x (7.5 Mbps), then 1 s under (6.0 Mbps) -> resets streak.
        for _ in 0..4 {
            assert_eq!(feed_window(&mut gov, &mut p, &mut t, 7_500_000), None);
        }
        assert_eq!(feed_window(&mut gov, &mut p, &mut t, 6_000_000), None);
        for _ in 0..4 {
            assert_eq!(feed_window(&mut gov, &mut p, &mut t, 7_500_000), None);
        }
        assert_eq!(gov.stepdowns, 0);
        assert_eq!(p, Preset::LAN);
    }

    #[test]
    fn sustained_overshoot_walks_full_ladder() {
        let t0 = Instant::now();
        let mut t = t0 + Duration::from_secs(3);
        let mut p = Preset::LAN;
        let mut gov = RateGovernor::new(p.bitrate, t0);
        let expected = [(1920, 1080, 48), (1920, 1080, 40), (1920, 1080, 30), (1280, 720, 30), (960, 540, 30)];
        for &(w, h, fps) in &expected {
            let mut stepped = None;
            for _ in 0..10 {
                if let Some(n) = feed_window(&mut gov, &mut p, &mut t, 8_000_000) {
                    stepped = Some(n);
                    break;
                }
            }
            let n = stepped.expect("should step down");
            assert_eq!((n.width, n.height, n.fps, n.bitrate), (w, h, fps, 6_000_000));
            t += Duration::from_secs(2); // settle window
        }
        // Floor reached: no further step-down.
        for _ in 0..8 {
            assert_eq!(feed_window(&mut gov, &mut p, &mut t, 8_000_000), None);
        }
    }
}
