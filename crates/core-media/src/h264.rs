//! H.264 Annex-B bitstream utilities: NAL splitting, emulation-prevention
//! removal, Exp-Golomb bit reading, and SPS / PPS / slice-header parsing.
//!
//! Used to *prove* what a hardware MFT actually emits (spec §3.A, Phase 0:
//! "parse actual emitted SPS and slice headers rather than blindly trusting
//! MFT attributes") and by the RTP packetizer to locate NAL boundaries.

use std::fmt;

/// NAL unit types we care about (ITU-T H.264 Table 7-1).
pub mod nal_type {
    pub const SLICE: u8 = 1;
    pub const IDR: u8 = 5;
    pub const SEI: u8 = 6;
    pub const SPS: u8 = 7;
    pub const PPS: u8 = 8;
    pub const AUD: u8 = 9;
    pub const STAP_A: u8 = 24;
    pub const FU_A: u8 = 28;
}

/// A NAL unit borrowed from an Annex-B buffer (start code stripped).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Nal<'a>(pub &'a [u8]);

impl<'a> Nal<'a> {
    pub fn header(&self) -> u8 {
        self.0.first().copied().unwrap_or(0)
    }
    pub fn nal_type(&self) -> u8 {
        self.header() & 0x1f
    }
    pub fn nri(&self) -> u8 {
        (self.header() >> 5) & 0x3
    }
    pub fn data(&self) -> &'a [u8] {
        self.0
    }
}

impl fmt::Debug for Nal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Nal(type={}, len={})", self.nal_type(), self.0.len())
    }
}

/// Iterate NAL units in an Annex-B byte stream (3- or 4-byte start codes).
/// Trailing zero bytes belonging to the next 4-byte start code are trimmed.
pub fn split_annex_b(buf: &[u8]) -> impl Iterator<Item = Nal<'_>> {
    AnnexBIter { buf, pos: find_start(buf, 0).map(|(_, s)| s) }
}

struct AnnexBIter<'a> {
    buf: &'a [u8],
    /// Index of the first byte *after* the current start code.
    pos: Option<usize>,
}

impl<'a> Iterator for AnnexBIter<'a> {
    type Item = Nal<'a>;
    fn next(&mut self) -> Option<Nal<'a>> {
        loop {
            let start = self.pos?;
            let (end, next) = match find_start(self.buf, start) {
                Some((sc, after)) => (sc, Some(after)),
                None => (self.buf.len(), None),
            };
            self.pos = next;
            let mut e = end;
            while e > start && self.buf[e - 1] == 0 {
                e -= 1;
            }
            if e > start {
                return Some(Nal(&self.buf[start..e]));
            }
            // empty NAL (e.g. 00 00 01 00 00 01): skip
        }
    }
}

/// Find the next `00 00 01` at or after `from`. Returns (index of the first
/// zero, index after the `01`).
fn find_start(buf: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= buf.len() {
        if buf[i + 2] > 1 {
            i += 3;
        } else if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            return Some((i, i + 3));
        } else {
            i += 1;
        }
    }
    None
}

/// Remove emulation-prevention bytes (`00 00 03` -> `00 00`) to obtain RBSP.
pub fn nal_to_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    Eof,
    Invalid(&'static str),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::Eof => write!(f, "unexpected end of bitstream"),
            ParseError::Invalid(s) => write!(f, "invalid bitstream: {s}"),
        }
    }
}
impl std::error::Error for ParseError {}

/// MSB-first bit reader over an RBSP.
pub struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }
    pub fn u1(&mut self) -> Result<u32, ParseError> {
        let byte = *self.data.get(self.bit / 8).ok_or(ParseError::Eof)?;
        let v = (byte >> (7 - (self.bit % 8))) & 1;
        self.bit += 1;
        Ok(v as u32)
    }
    pub fn flag(&mut self) -> Result<bool, ParseError> {
        Ok(self.u1()? == 1)
    }
    pub fn u(&mut self, n: u32) -> Result<u32, ParseError> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.u1()?;
        }
        Ok(v)
    }
    pub fn ue(&mut self) -> Result<u32, ParseError> {
        let mut zeros = 0;
        while self.u1()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(ParseError::Invalid("exp-golomb overflow"));
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        Ok(((1u64 << zeros) - 1 + self.u(zeros)? as u64) as u32)
    }
    pub fn se(&mut self) -> Result<i32, ParseError> {
        let k = self.ue()? as i64;
        Ok(if k % 2 == 1 { ((k + 1) / 2) as i32 } else { (-(k / 2)) as i32 })
    }
}

/// Profile identifiers (profile_idc).
pub mod profile {
    pub const BASELINE: u8 = 66;
    pub const MAIN: u8 = 77;
    pub const HIGH: u8 = 100;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub profile_idc: u8,
    /// constraint_set0..5 flags packed as the second byte of profile-level-id.
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub sps_id: u32,
    pub chroma_format_idc: u32,
    pub pic_order_cnt_type: u32,
    pub max_num_ref_frames: u32,
    pub frame_mbs_only: bool,
    pub width: u32,
    pub height: u32,
}

impl Sps {
    /// The 3-byte `profile-level-id` (RFC 6184) as a lowercase hex string.
    pub fn profile_level_id(&self) -> String {
        format!("{:02x}{:02x}{:02x}", self.profile_idc, self.constraint_flags, self.level_idc)
    }
    /// Constrained Baseline = Baseline with constraint_set1 (0x40) set.
    pub fn is_constrained_baseline(&self) -> bool {
        self.profile_idc == profile::BASELINE && self.constraint_flags & 0x40 != 0
    }
    pub fn profile_name(&self) -> &'static str {
        match self.profile_idc {
            profile::BASELINE if self.is_constrained_baseline() => "Constrained Baseline",
            profile::BASELINE => "Baseline",
            profile::MAIN => "Main",
            88 => "Extended",
            profile::HIGH => "High",
            110 => "High 10",
            122 => "High 4:2:2",
            244 => "High 4:4:4",
            _ => "Unknown",
        }
    }
}

/// Parse an SPS NAL (including its 1-byte header).
pub fn parse_sps(nal: &[u8]) -> Result<Sps, ParseError> {
    if nal.first().map(|h| h & 0x1f) != Some(nal_type::SPS) {
        return Err(ParseError::Invalid("not an SPS"));
    }
    let rbsp = nal_to_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let profile_idc = r.u(8)? as u8;
    let constraint_flags = r.u(8)? as u8;
    let level_idc = r.u(8)? as u8;
    let sps_id = r.ue()?;
    let mut chroma_format_idc = 1;
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.u1()?; // separate_colour_plane_flag
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.u1()?; // qpprime_y_zero_transform_bypass_flag
        if r.flag()? {
            // seq_scaling_matrix_present_flag
            let n = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..n {
                if r.flag()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    let pic_order_cnt_type = r.ue()?;
    match pic_order_cnt_type {
        0 => {
            r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.u1()?;
            r.se()?;
            r.se()?;
            let n = r.ue()?;
            for _ in 0..n {
                r.se()?;
            }
        }
        _ => {}
    }
    let max_num_ref_frames = r.ue()?;
    r.u1()?; // gaps_in_frame_num_value_allowed_flag
    let w_mbs = r.ue()? + 1;
    let h_map = r.ue()? + 1;
    let frame_mbs_only = r.flag()?;
    if !frame_mbs_only {
        r.u1()?; // mb_adaptive_frame_field_flag
    }
    r.u1()?; // direct_8x8_inference_flag
    let mut width = w_mbs * 16;
    let mut height = h_map * 16 * if frame_mbs_only { 1 } else { 2 };
    if r.flag()? {
        // frame_cropping_flag
        let (l, rt, t, b) = (r.ue()?, r.ue()?, r.ue()?, r.ue()?);
        let (cx, cy) = match chroma_format_idc {
            0 => (1, if frame_mbs_only { 1 } else { 2 }),
            1 => (2, 2 * if frame_mbs_only { 1 } else { 2 }),
            2 => (2, if frame_mbs_only { 1 } else { 2 }),
            _ => (1, if frame_mbs_only { 1 } else { 2 }),
        };
        width = width.saturating_sub((l + rt) * cx);
        height = height.saturating_sub((t + b) * cy);
    }
    Ok(Sps {
        profile_idc,
        constraint_flags,
        level_idc,
        sps_id,
        chroma_format_idc,
        pic_order_cnt_type,
        max_num_ref_frames,
        frame_mbs_only,
        width,
        height,
    })
}

fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Result<(), ParseError> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let delta = r.se()?;
            next = (last + delta + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pps {
    pub pps_id: u32,
    pub sps_id: u32,
    /// true = CABAC, false = CAVLC.
    pub entropy_coding_mode_flag: bool,
}

pub fn parse_pps(nal: &[u8]) -> Result<Pps, ParseError> {
    if nal.first().map(|h| h & 0x1f) != Some(nal_type::PPS) {
        return Err(ParseError::Invalid("not a PPS"));
    }
    let rbsp = nal_to_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    Ok(Pps { pps_id: r.ue()?, sps_id: r.ue()?, entropy_coding_mode_flag: r.flag()? })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceType {
    P,
    B,
    I,
    Sp,
    Si,
}

impl SliceType {
    fn from_raw(v: u32) -> Self {
        match v % 5 {
            0 => SliceType::P,
            1 => SliceType::B,
            2 => SliceType::I,
            3 => SliceType::Sp,
            _ => SliceType::Si,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceHeader {
    pub first_mb_in_slice: u32,
    pub slice_type: SliceType,
    pub pps_id: u32,
}

/// Parse the leading fields of a coded-slice NAL (types 1 and 5).
pub fn parse_slice_header(nal: &[u8]) -> Result<SliceHeader, ParseError> {
    let t = nal.first().map(|h| h & 0x1f).unwrap_or(0);
    if t != nal_type::SLICE && t != nal_type::IDR {
        return Err(ParseError::Invalid("not a coded slice"));
    }
    // Only the first few bytes are needed; avoid un-escaping the whole slice.
    let head = &nal[1..nal.len().min(32)];
    let rbsp = nal_to_rbsp(head);
    let mut r = BitReader::new(&rbsp);
    Ok(SliceHeader {
        first_mb_in_slice: r.ue()?,
        slice_type: SliceType::from_raw(r.ue()?),
        pps_id: r.ue()?,
    })
}

/// Running statistics over an encoded stream, used to verify encoder policy.
#[derive(Debug, Default, Clone)]
pub struct StreamStats {
    pub access_units: u64,
    pub idr_count: u64,
    pub p_slices: u64,
    pub i_slices: u64,
    pub b_slices: u64,
    pub other_slices: u64,
    pub sps: Option<Sps>,
    pub pps: Option<Pps>,
    pub idr_without_sps_pps: u64,
    pub bytes: u64,
}

impl StreamStats {
    /// Feed one encoder output buffer (one access unit, Annex-B).
    pub fn observe_au(&mut self, au: &[u8]) {
        self.access_units += 1;
        self.bytes += au.len() as u64;
        let (mut saw_sps, mut saw_pps, mut saw_idr) = (false, false, false);
        for nal in split_annex_b(au) {
            match nal.nal_type() {
                nal_type::SPS => {
                    saw_sps = true;
                    if let Ok(s) = parse_sps(nal.0) {
                        self.sps = Some(s);
                    }
                }
                nal_type::PPS => {
                    saw_pps = true;
                    if let Ok(p) = parse_pps(nal.0) {
                        self.pps = Some(p);
                    }
                }
                nal_type::SLICE | nal_type::IDR => {
                    if nal.nal_type() == nal_type::IDR {
                        saw_idr = true;
                    }
                    match parse_slice_header(nal.0).map(|h| h.slice_type) {
                        Ok(SliceType::P) => self.p_slices += 1,
                        Ok(SliceType::B) => self.b_slices += 1,
                        Ok(SliceType::I) => self.i_slices += 1,
                        _ => self.other_slices += 1,
                    }
                }
                _ => {}
            }
        }
        if saw_idr {
            self.idr_count += 1;
            if !(saw_sps && saw_pps) {
                self.idr_without_sps_pps += 1;
            }
        }
    }
}

/// Ensure an access unit carrying an IDR slice is preceded by SPS and PPS.
/// Returns the AU unchanged when it already contains them (or has no IDR).
pub fn ensure_parameter_sets(au: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let mut has_idr = false;
    let (mut has_sps, mut has_pps) = (false, false);
    for nal in split_annex_b(au) {
        match nal.nal_type() {
            nal_type::IDR => has_idr = true,
            nal_type::SPS => has_sps = true,
            nal_type::PPS => has_pps = true,
            _ => {}
        }
    }
    if !has_idr || (has_sps && has_pps) {
        return None;
    }
    let mut out = Vec::with_capacity(au.len() + sps.len() + pps.len() + 8);
    for ps in [sps, pps] {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(ps);
    }
    out.extend_from_slice(au);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real SPS/PPS emitted by x264 for 1280x720 Constrained Baseline 3.1.
    const SPS_CB: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe8, 0x06, 0xd0, 0xa1, 0x35];
    const PPS_CAVLC: &[u8] = &[0x68, 0xce, 0x06, 0xe2];

    #[test]
    fn annex_b_split_mixed_start_codes() {
        let buf = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9];
        let nals: Vec<_> = split_annex_b(&buf).collect();
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0].0, &[0x67, 1, 2]);
        assert_eq!(nals[1].0, &[0x68, 3]);
        assert_eq!(nals[2].0, &[0x65, 9, 9]);
        assert_eq!(nals[2].nal_type(), nal_type::IDR);
    }

    #[test]
    fn emulation_prevention_removed() {
        assert_eq!(nal_to_rbsp(&[0, 0, 3, 1, 0, 0, 3, 0]), vec![0, 0, 1, 0, 0, 0]);
    }

    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100 -> 0,1,2,3
        let data = [0b1010_0110, 0b0100_0000];
        let mut r = BitReader::new(&data);
        assert_eq!([r.ue().unwrap(), r.ue().unwrap(), r.ue().unwrap(), r.ue().unwrap()], [0, 1, 2, 3]);
    }

    #[test]
    fn parses_constrained_baseline_sps() {
        let sps = parse_sps(SPS_CB).unwrap();
        assert_eq!(sps.profile_idc, 66);
        assert!(sps.is_constrained_baseline());
        assert_eq!(sps.level_idc, 31);
        assert_eq!((sps.width, sps.height), (1280, 720));
        assert_eq!(sps.profile_level_id(), "42c01f");
    }

    #[test]
    fn parses_pps_entropy_mode() {
        let pps = parse_pps(PPS_CAVLC).unwrap();
        assert_eq!((pps.pps_id, pps.sps_id), (0, 0));
        assert!(!pps.entropy_coding_mode_flag);
    }

    #[test]
    fn slice_type_from_header() {
        // first_mb=0 ('1'), slice_type=7 ('0001000' => I), pps_id=0 ('1')
        let nal = [0x65, 0b1000_1000, 0b1000_0000];
        let h = parse_slice_header(&nal).unwrap();
        assert_eq!(h.slice_type, SliceType::I);
        // slice_type=1 => B ('010')
        let nal = [0x41, 0b1010_1000];
        assert_eq!(parse_slice_header(&nal).unwrap().slice_type, SliceType::B);
    }

    #[test]
    fn parameter_sets_prepended_before_idr() {
        let idr_only = [0, 0, 0, 1, 0x65, 0x88, 0x80];
        let out = ensure_parameter_sets(&idr_only, SPS_CB, PPS_CAVLC).unwrap();
        let types: Vec<u8> = split_annex_b(&out).map(|n| n.nal_type()).collect();
        assert_eq!(types, vec![7, 8, 5]);
        // Already complete -> untouched.
        assert!(ensure_parameter_sets(&out, SPS_CB, PPS_CAVLC).is_none());
        // Non-IDR -> untouched.
        assert!(ensure_parameter_sets(&[0, 0, 1, 0x41, 0x9a], SPS_CB, PPS_CAVLC).is_none());
    }

    #[test]
    fn stats_count_b_frames() {
        let mut s = StreamStats::default();
        let mut au = vec![0, 0, 0, 1];
        au.extend_from_slice(SPS_CB);
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(PPS_CAVLC);
        au.extend_from_slice(&[0, 0, 0, 1, 0x65, 0b1000_1000, 0x80]);
        s.observe_au(&au);
        s.observe_au(&[0, 0, 0, 1, 0x41, 0b1010_1000]);
        assert_eq!((s.idr_count, s.i_slices, s.b_slices, s.idr_without_sps_pps), (1, 1, 1, 0));
    }
}
