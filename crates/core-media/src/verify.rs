//! Session-start bitstream verification (spec §3.A): MFT attributes are not
//! trusted; the emitted SPS / PPS / slice headers are. A violation triggers
//! the profile fallback chain.

use crate::h264::{nal_type, split_annex_b, StreamStats};
use crate::profile::Profile;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Violation(String),
}

/// Check the encoder's output against the profile it was configured for.
pub fn check(stats: &StreamStats, p: Profile) -> Option<String> {
    let mut problems = vec![];
    if stats.b_slices > 0 {
        problems.push(format!("{} B-slices", stats.b_slices));
    }
    if let Some(sps) = &stats.sps {
        let ok = match p {
            Profile::ConstrainedBaseline => sps.is_constrained_baseline(),
            Profile::High => sps.profile_idc == 100,
            Profile::Main => sps.profile_idc == 77,
        };
        if !ok {
            problems.push(format!("emitted {} ({}) instead of {:?}", sps.profile_name(), sps.profile_level_id(), p));
        }
        if sps.level_idc > 42 {
            problems.push(format!("level {} exceeds 4.2", sps.level_idc));
        }
    }
    if p == Profile::ConstrainedBaseline && stats.pps.as_ref().is_some_and(|pps| pps.entropy_coding_mode_flag) {
        problems.push("CABAC enabled in Constrained Baseline".into());
    }
    (!problems.is_empty()).then(|| problems.join(", "))
}

pub struct StreamVerifier {
    profile: Profile,
    window: u64,
    pub stats: StreamStats,
    verdict: Option<Verdict>,
}

impl StreamVerifier {
    /// Verify the first `window` access units (must include the first IDR).
    pub fn new(profile: Profile, window: u64) -> Self {
        Self { profile, window, stats: StreamStats::default(), verdict: None }
    }

    pub fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref()
    }

    /// Feed one AU; returns the verdict the moment it is decided.
    pub fn observe(&mut self, au: &[u8]) -> Option<Verdict> {
        if self.verdict.is_some() {
            return None;
        }
        self.stats.observe_au(au);
        if let Some(problem) = check(&self.stats, self.profile) {
            self.verdict = Some(Verdict::Violation(problem));
        } else if self.stats.access_units >= self.window {
            self.verdict = Some(if self.stats.sps.is_none() {
                Verdict::Violation("no SPS in verification window".into())
            } else {
                Verdict::Pass
            });
        }
        self.verdict.clone()
    }
}

/// Latest SPS / PPS seen in the stream (or from the MFT sequence header),
/// used to guarantee SPS+PPS precede every IDR and BT.709 VUI tags are
/// present on SPS NALs (Intel QSV omits colour description).
#[derive(Default, Debug, Clone)]
pub struct ParamSets {
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub prepended: u64,
    pub vui_rewritten: u64,
}

impl ParamSets {
    pub fn learn(&mut self, annex_b: &[u8]) {
        for nal in split_annex_b(annex_b) {
            match nal.nal_type() {
                nal_type::SPS => {
                    let sps = crate::h264::ensure_sps_bt709_vui(nal.0).unwrap_or_else(|| nal.0.to_vec());
                    self.sps = Some(sps);
                }
                nal_type::PPS => self.pps = Some(nal.0.to_vec()),
                _ => {}
            }
        }
    }

    /// Learn from `au`, rewrite any SPS lacking BT.709 studio VUI tags, and
    /// prepend SPS+PPS if `au` is an IDR access unit that lacks them.
    pub fn fix(&mut self, au: Vec<u8>) -> Vec<u8> {
        self.learn(&au);
        let mut au = if split_annex_b(&au).any(|n| n.nal_type() == nal_type::SPS && crate::h264::ensure_sps_bt709_vui(n.0).is_some()) {
            let mut out = Vec::with_capacity(au.len() + 16);
            for nal in split_annex_b(&au) {
                out.extend_from_slice(&[0, 0, 0, 1]);
                if nal.nal_type() == nal_type::SPS {
                    if let Some(rewritten) = crate::h264::ensure_sps_bt709_vui(nal.0) {
                        self.vui_rewritten += 1;
                        out.extend_from_slice(&rewritten);
                        continue;
                    }
                }
                out.extend_from_slice(nal.0);
            }
            out
        } else {
            au
        };
        if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
            if let Some(fixed) = crate::h264::ensure_parameter_sets(&au, sps, pps) {
                self.prepended += 1;
                au = fixed;
            }
        }
        au
    }
}

/// Does this AU contain an IDR slice?
pub fn is_idr(au: &[u8]) -> bool {
    split_annex_b(au).any(|n| n.nal_type() == nal_type::IDR)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS_CB: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe8, 0x06, 0xd0, 0xa1, 0x35];
    const PPS_CAVLC: &[u8] = &[0x68, 0xce, 0x06, 0xe2];
    const IDR: &[u8] = &[0x65, 0b1000_1000, 0x80];
    const P: &[u8] = &[0x41, 0b1110_0000]; // first_mb 0, slice_type 0 = P, pps 0
    const B: &[u8] = &[0x41, 0b1010_1000]; // slice_type 1 = B

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| [&[0u8, 0, 0, 1][..], n].concat()).collect()
    }

    #[test]
    fn cb_stream_passes_after_window() {
        let mut v = StreamVerifier::new(Profile::ConstrainedBaseline, 3);
        assert_eq!(v.observe(&au(&[SPS_CB, PPS_CAVLC, IDR])), None);
        assert_eq!(v.observe(&au(&[P])), None);
        assert_eq!(v.observe(&au(&[P])), Some(Verdict::Pass));
    }

    #[test]
    fn b_slice_is_a_violation() {
        let mut v = StreamVerifier::new(Profile::ConstrainedBaseline, 30);
        v.observe(&au(&[SPS_CB, PPS_CAVLC, IDR]));
        assert!(matches!(v.observe(&au(&[B])), Some(Verdict::Violation(m)) if m.contains("B-slices")));
    }

    #[test]
    fn wrong_profile_is_a_violation() {
        let mut v = StreamVerifier::new(Profile::High, 30);
        assert!(matches!(v.observe(&au(&[SPS_CB, PPS_CAVLC, IDR])), Some(Verdict::Violation(m)) if m.contains("instead of High")));
    }

    #[test]
    fn missing_sps_is_a_violation() {
        let mut v = StreamVerifier::new(Profile::ConstrainedBaseline, 2);
        v.observe(&au(&[IDR]));
        assert!(matches!(v.observe(&au(&[P])), Some(Verdict::Violation(_))));
    }

    #[test]
    fn param_sets_prepended_on_bare_idr() {
        let mut ps = ParamSets::default();
        ps.learn(&au(&[SPS_CB, PPS_CAVLC]));
        let fixed = ps.fix(au(&[IDR]));
        let types: Vec<u8> = split_annex_b(&fixed).map(|n| n.nal_type()).collect();
        assert_eq!(types, vec![7, 8, 5]);
        assert_eq!(ps.prepended, 1);
        assert!(is_idr(&fixed));
        assert!(!is_idr(&au(&[P])));
        assert_eq!(ps.fix(au(&[P])), au(&[P]));
    }
}
