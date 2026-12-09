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
    pub fn pos(&self) -> usize {
        self.bit
    }
    pub fn remaining(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.bit)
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

/// MSB-first bit writer for building an RBSP.
struct BitWriter {
    buf: Vec<u8>,
    bit_in_byte: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self { buf: Vec::new(), bit_in_byte: 0 }
    }
    fn write_bit(&mut self, b: u32) {
        if self.bit_in_byte == 0 {
            self.buf.push(0);
        }
        if b & 1 != 0 {
            let last = self.buf.last_mut().unwrap();
            *last |= 1 << (7 - self.bit_in_byte);
        }
        self.bit_in_byte = (self.bit_in_byte + 1) & 7;
    }
    fn write_bits(&mut self, val: u32, n: u32) {
        for i in (0..n).rev() {
            self.write_bit((val >> i) & 1);
        }
    }
    fn copy_bits(&mut self, src: &[u8], start: usize, end: usize) {
        for bit in start..end {
            let b = (src[bit / 8] >> (7 - (bit % 8))) & 1;
            self.write_bit(b as u32);
        }
    }
    fn finish_rbsp(mut self) -> Vec<u8> {
        self.write_bit(1); // rbsp_stop_one_bit
        self.buf
    }
}

/// Re-insert H.264 emulation-prevention bytes (`00 00 03`) into an RBSP and
/// prepend the 1-byte NAL header.
pub fn rbsp_to_nal(header: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 8);
    out.push(header);
    let mut zeros = 0u32;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Ensure an SPS NAL signals BT.709 studio range (`video_full_range_flag = 0`,
/// `colour_primaries = 1`, `transfer_characteristics = 1`, `matrix_coefficients = 1`).
/// Returns `None` if the SPS already carries those exact VUI tags (so NVIDIA
/// streams pass through untouched) or cannot be parsed.
pub fn ensure_sps_bt709_vui(sps_nal: &[u8]) -> Option<Vec<u8>> {
    if sps_nal.first().map(|h| h & 0x1f) != Some(nal_type::SPS) {
        return None;
    }
    let rbsp = nal_to_rbsp(&sps_nal[1..]);
    let last_nz = rbsp.iter().rposition(|&b| b != 0)?;
    let rbsp_bits = last_nz * 8 + (7 - rbsp[last_nz].trailing_zeros() as usize);

    let mut r = BitReader::new(&rbsp);
    let profile_idc = r.u(8).ok()? as u8;
    let _constraint_flags = r.u(8).ok()?;
    let _level_idc = r.u(8).ok()?;
    let _sps_id = r.ue().ok()?;
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma_format_idc = r.ue().ok()?;
        if chroma_format_idc == 3 {
            r.u1().ok()?;
        }
        r.ue().ok()?;
        r.ue().ok()?;
        r.u1().ok()?;
        if r.flag().ok()? {
            let n = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..n {
                if r.flag().ok()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 }).ok()?;
                }
            }
        }
    }
    r.ue().ok()?; // log2_max_frame_num_minus4
    match r.ue().ok()? {
        0 => {
            r.ue().ok()?;
        }
        1 => {
            r.u1().ok()?;
            r.se().ok()?;
            r.se().ok()?;
            let n = r.ue().ok()?;
            for _ in 0..n {
                r.se().ok()?;
            }
        }
        _ => {}
    }
    r.ue().ok()?; // max_num_ref_frames
    r.u1().ok()?; // gaps_in_frame_num_value_allowed_flag
    r.ue().ok()?; // pic_width_in_mbs_minus1
    r.ue().ok()?; // pic_height_in_map_units_minus1
    let frame_mbs_only = r.flag().ok()?;
    if !frame_mbs_only {
        r.u1().ok()?;
    }
    r.u1().ok()?; // direct_8x8_inference_flag
    if r.flag().ok()? {
        r.ue().ok()?;
        r.ue().ok()?;
        r.ue().ok()?;
        r.ue().ok()?;
    }

    let vui_flag_pos = r.pos();
    if vui_flag_pos >= rbsp_bits {
        return None;
    }
    let vui_present = r.flag().ok()?;
    let mut w = BitWriter::new();
    if !vui_present {
        w.copy_bits(&rbsp, 0, vui_flag_pos);
        w.write_bit(1); // vui_parameters_present_flag
        w.write_bit(0); // aspect_ratio_info_present_flag
        w.write_bit(0); // overscan_info_present_flag
        w.write_bit(1); // video_signal_type_present_flag
        w.write_bits(5, 3); // video_format = Unspecified
        w.write_bit(0); // video_full_range_flag = studio (16-235)
        w.write_bit(1); // colour_description_present_flag
        w.write_bits(1, 8); // colour_primaries = BT.709
        w.write_bits(1, 8); // transfer_characteristics = BT.709
        w.write_bits(1, 8); // matrix_coefficients = BT.709
        w.write_bit(0); // chroma_loc_info_present_flag
        w.write_bit(0); // timing_info_present_flag
        w.write_bit(0); // nal_hrd_parameters_present_flag
        w.write_bit(0); // vcl_hrd_parameters_present_flag
        w.write_bit(0); // pic_struct_present_flag
        w.write_bit(0); // bitstream_restriction_flag
        return Some(rbsp_to_nal(sps_nal[0], &w.finish_rbsp()));
    }

    if r.flag().ok()? {
        // aspect_ratio_info_present_flag
        if r.u(8).ok()? == 255 {
            r.u(16).ok()?;
            r.u(16).ok()?;
        }
    }
    if r.flag().ok()? {
        // overscan_info_present_flag
        r.u1().ok()?;
    }
    let vst_pos = r.pos();
    let vst_present = r.flag().ok()?;
    let (video_format, rest_start) = if vst_present {
        let vf = r.u(3).ok()?;
        let full_range = r.flag().ok()?;
        let colour_desc = r.flag().ok()?;
        let (p, t, m) = if colour_desc { (r.u(8).ok()?, r.u(8).ok()?, r.u(8).ok()?) } else { (0, 0, 0) };
        if !full_range && colour_desc && (p, t, m) == (1, 1, 1) {
            return None;
        }
        (vf, r.pos())
    } else {
        (5, r.pos())
    };
    if rest_start > rbsp_bits {
        return None;
    }
    w.copy_bits(&rbsp, 0, vst_pos);
    w.write_bit(1); // video_signal_type_present_flag
    w.write_bits(video_format, 3);
    w.write_bit(0); // video_full_range_flag = studio (16-235)
    w.write_bit(1); // colour_description_present_flag
    w.write_bits(1, 8); // colour_primaries = BT.709
    w.write_bits(1, 8); // transfer_characteristics = BT.709
    w.write_bits(1, 8); // matrix_coefficients = BT.709
    w.copy_bits(&rbsp, rest_start, rbsp_bits);
    Some(rbsp_to_nal(sps_nal[0], &w.finish_rbsp()))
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

    fn build_sps_with_vui(vui: Option<&[u8]>) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_bits(66, 8); // profile_idc = Baseline
        w.write_bits(0xc0, 8); // constraint_set0+1
        w.write_bits(42, 8); // level_idc = 4.2
        w.write_bit(1); // sps_id = 0 (ue)
        w.write_bit(1); // log2_max_frame_num_minus4 = 0
        w.write_bit(1); // pic_order_cnt_type = 0
        w.write_bit(1); // log2_max_pic_order_cnt_lsb_minus4 = 0
        w.write_bits(0b010, 3); // max_num_ref_frames = 1
        w.write_bit(0); // gaps_in_frame_num_value_allowed_flag
        // 1920x1080 -> 120x68 MBs (119, 67 -> ue)
        // ue(119): 120 = 0b0111_1000 (7 bits -> 6 leading zeros)
        w.write_bits(120, 13);
        // ue(67): 68 = 0b0100_0100 (7 bits -> 6 leading zeros)
        w.write_bits(68, 13);
        w.write_bit(1); // frame_mbs_only_flag = 1
        w.write_bit(1); // direct_8x8_inference_flag = 1
        w.write_bit(0); // frame_cropping_flag = 0
        match vui {
            None => w.write_bit(0),
            Some(bits) => {
                w.write_bit(1);
                for &b in bits {
                    w.write_bit(b as u32);
                }
            }
        }
        rbsp_to_nal(0x67, &w.finish_rbsp())
    }

    #[test]
    fn vui_rewrites_intel_style_and_preserves_geometry() {
        // Intel style: aspect=0, overscan=0, vst=1, vf=5 (101), full=0, colour_desc=0, trailing=000000
        let sps = build_sps_with_vui(Some(&[0, 0, 1, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]));
        let rewritten = ensure_sps_bt709_vui(&sps).expect("should rewrite");
        let parsed = parse_sps(&rewritten).unwrap();
        assert_eq!((parsed.profile_idc, parsed.level_idc, parsed.width, parsed.height), (66, 42, 1920, 1088));
        assert!(parsed.is_constrained_baseline());
        // Already BT.709 studio -> second pass is a no-op (None).
        assert_eq!(ensure_sps_bt709_vui(&rewritten), None);
    }

    #[test]
    fn vui_inserts_when_absent() {
        let sps = build_sps_with_vui(None);
        let rewritten = ensure_sps_bt709_vui(&sps).expect("should insert VUI");
        let parsed = parse_sps(&rewritten).unwrap();
        assert_eq!((parsed.profile_idc, parsed.level_idc, parsed.width, parsed.height), (66, 42, 1920, 1088));
        assert_eq!(ensure_sps_bt709_vui(&rewritten), None);
    }
}
