//! Keyframe policy (spec §3.A Keyframe Recovery): on-demand IDR requests are
//! coalesced to at most one forced IDR per `min_gap`, and a periodic safety
//! net forces an IDR if none has been emitted for `periodic`.

use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct KeyframePolicy {
    pub periodic: Duration,
    pub min_gap: Duration,
    last_idr: Option<Instant>,
    last_forced: Option<Instant>,
    pending: bool,
    pub requests: u64,
    pub forced: u64,
}

impl KeyframePolicy {
    pub fn new(periodic: Duration, min_gap: Duration) -> Self {
        Self { periodic, min_gap, last_idr: None, last_forced: None, pending: false, requests: 0, forced: 0 }
    }

    /// A viewer asked for a keyframe (PLI/FIR, late join).
    pub fn request(&mut self) {
        self.pending = true;
        self.requests += 1;
    }

    /// The encoder emitted an IDR (forced or natural).
    pub fn on_idr(&mut self, now: Instant) {
        self.last_idr = Some(now);
        self.pending = false;
    }

    /// Restart (new encoder instance always starts with an IDR).
    pub fn reset(&mut self) {
        self.last_idr = None;
        self.pending = false;
    }

    /// Should the next submitted frame be forced to IDR? Marks it forced if so.
    pub fn take_force(&mut self, now: Instant) -> bool {
        let gap_ok = self.last_forced.is_none_or(|t| now.duration_since(t) >= self.min_gap);
        let periodic_due = self.last_idr.is_some_and(|t| now.duration_since(t) >= self.periodic);
        if gap_ok && (self.pending || periodic_due) {
            self.pending = false;
            self.last_forced = Some(now);
            self.forced += 1;
            true
        } else {
            false
        }
    }

    /// Whether an IDR is owed (requested or periodic) even if no new frame arrives.
    pub fn owed(&self, now: Instant) -> bool {
        self.pending || self.last_idr.is_some_and(|t| now.duration_since(t) >= self.periodic)
    }

    /// Earliest instant at which `take_force` could next return true.
    pub fn next_deadline(&self, _now: Instant) -> Option<Instant> {
        let gap_end = self.last_forced.map(|t| t + self.min_gap);
        let periodic = self.last_idr.map(|t| t + self.periodic);
        let want = if self.pending { gap_end.or(Some(_now)) } else { periodic };
        match (want, gap_end) {
            (Some(w), Some(g)) => Some(w.max(g)),
            (w, _) => w,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn coalesces_bursts_of_requests() {
        let mut k = KeyframePolicy::new(Duration::from_secs(4), 500 * MS);
        let t0 = Instant::now();
        k.on_idr(t0);
        k.request();
        assert!(k.take_force(t0 + 10 * MS));
        // 20 PLIs over the next 400 ms produce no further forced IDRs...
        for i in 0..20 {
            k.request();
            assert!(!k.take_force(t0 + (30 + i * 20) * MS));
        }
        // ...but the pending one is honoured once the 500 ms gap has elapsed.
        assert!(k.take_force(t0 + 510 * MS));
        assert!(!k.take_force(t0 + 520 * MS));
        assert_eq!(k.forced, 2);
    }

    #[test]
    fn natural_idr_satisfies_pending_request() {
        let mut k = KeyframePolicy::new(Duration::from_secs(4), 500 * MS);
        let t0 = Instant::now();
        k.on_idr(t0);
        k.request();
        k.on_idr(t0 + MS);
        assert!(!k.take_force(t0 + 2 * MS));
    }

    #[test]
    fn periodic_safety_net() {
        let mut k = KeyframePolicy::new(Duration::from_secs(4), 500 * MS);
        let t0 = Instant::now();
        k.on_idr(t0);
        assert!(!k.take_force(t0 + 3999 * MS));
        assert!(k.owed(t0 + 4000 * MS));
        assert!(k.take_force(t0 + 4000 * MS));
        k.on_idr(t0 + 4016 * MS);
        assert!(!k.take_force(t0 + 5000 * MS));
        assert_eq!(k.next_deadline(t0 + 5000 * MS), Some(t0 + 8016 * MS));
    }

    #[test]
    fn deadline_for_pending_respects_gap() {
        let mut k = KeyframePolicy::new(Duration::from_secs(4), 500 * MS);
        let t0 = Instant::now();
        k.on_idr(t0);
        k.request();
        assert!(k.take_force(t0));
        k.request();
        assert_eq!(k.next_deadline(t0 + 100 * MS), Some(t0 + 500 * MS));
    }
}
