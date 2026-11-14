//! Reading an HEVC Annex-B elementary stream (an external encoder's output): NAL units, the
//! parameter-set fields the container needs, picture order counts, and the `hvcC` record.
//!
//! From ITU-T H.265 (V8, 08/2021): 7.3.1 (NAL unit header), 7.3.2.2 (SPS), 7.3.2.3 (PPS),
//! 7.3.3 (profile_tier_level), 7.3.6.1 (slice segment header), 8.3.1 (picture order count);
//! ISO/IEC 14496-15 §8.3.3.1 (HEVCDecoderConfigurationRecord).

use crate::{Error, Result};

pub const NAL_IDR_W_RADL: u8 = 19;
pub const NAL_IDR_N_LP: u8 = 20;
pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;

fn bad(msg: &str) -> Error {
    Error::Encoder(format!("the encoder's stream is not usable: {msg}"))
}

/// The NAL units of an Annex-B stream (start codes removed, trailing zero bytes dropped).
pub fn split_annexb(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 && stream[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map_or(stream.len(), |&n| n - 3);
        let mut nal = stream.get(s..end).unwrap_or_default();
        while let [rest @ .., 0] = nal {
            nal = rest;
        }
        if nal.len() >= 2 {
            out.push(nal);
        }
    }
    out
}

pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0xff, |b| (b >> 1) & 0x3f)
}

fn temporal_id(nal: &[u8]) -> u8 {
    nal.get(1).map_or(0, |b| (b & 7).saturating_sub(1))
}

/// The RBSP of a NAL unit after its 2-byte header (emulation prevention bytes removed).
pub fn rbsp(nal: &[u8]) -> Vec<u8> {
    let body = nal.get(2..).unwrap_or_default();
    let mut out = Vec::with_capacity(body.len());
    let mut zeros = 0;
    for &b in body {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn u(&mut self, n: u32) -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = self.data.get(self.pos / 8).ok_or_else(|| bad("a parameter set ends early"))?;
            v = v << 1 | ((byte >> (7 - self.pos % 8)) & 1) as u32;
            self.pos += 1;
        }
        Ok(v)
    }
    fn flag(&mut self) -> Result<bool> {
        Ok(self.u(1)? == 1)
    }
    fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(bad("an Exp-Golomb code is too long"));
            }
        }
        Ok(((1u64 << zeros) - 1 + self.u(zeros)? as u64).min(u32::MAX as u64) as u32)
    }
    fn skip(&mut self, n: usize) {
        self.pos += n;
    }
}

/// The SPS fields the container needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sps {
    pub max_sub_layers: u8,
    pub temporal_id_nesting: bool,
    /// general_profile_space … general_level_idc: the 12 bytes the `hvcC` record repeats.
    pub ptl: [u8; 12],
    pub chroma_format_idc: u32,
    pub width: u32,
    pub height: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_poc_lsb: u32,
    /// sps_max_num_reorder_pics of the highest sub-layer.
    pub max_num_reorder: u32,
}

impl Sps {
    pub fn level_idc(&self) -> u8 {
        self.ptl[11]
    }
    pub fn profile_idc(&self) -> u8 {
        self.ptl[0] & 0x1f
    }
}

pub fn parse_sps(nal: &[u8]) -> Result<Sps> {
    let data = rbsp(nal);
    let mut b = Bits { data: &data, pos: 0 };
    b.u(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = b.u(3)?;
    let temporal_id_nesting = b.flag()?;
    let mut ptl = [0u8; 12];
    ptl.copy_from_slice(data.get(1..13).ok_or_else(|| bad("the SPS is too short"))?);
    b.skip(96);
    // Sub-layer profile / level flags, then the sub-layer entries they announce (7.3.3).
    let mut present = vec![];
    for _ in 0..max_sub_layers_minus1 {
        present.push((b.flag()?, b.flag()?));
    }
    if max_sub_layers_minus1 > 0 {
        b.skip(2 * (8 - max_sub_layers_minus1 as usize));
    }
    for (profile, level) in present {
        b.skip(if profile { 88 } else { 0 } + if level { 8 } else { 0 });
    }
    b.ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = b.ue()?;
    if chroma_format_idc == 3 {
        b.u(1)?;
    }
    let (width, height) = (b.ue()?, b.ue()?);
    if b.flag()? {
        for _ in 0..4 {
            b.ue()?;
        }
    }
    let (bit_depth_luma, bit_depth_chroma) = (b.ue()? + 8, b.ue()? + 8);
    let log2_max_poc_lsb = b.ue()? + 4;
    let ordering_all = b.flag()?;
    let mut max_num_reorder = 0;
    for _ in if ordering_all { 0 } else { max_sub_layers_minus1 }..=max_sub_layers_minus1 {
        b.ue()?;
        max_num_reorder = b.ue()?;
        b.ue()?;
    }
    if log2_max_poc_lsb > 16 {
        return Err(bad("log2_max_pic_order_cnt_lsb is out of range"));
    }
    Ok(Sps {
        max_sub_layers: max_sub_layers_minus1 as u8 + 1,
        temporal_id_nesting,
        ptl,
        chroma_format_idc,
        width,
        height,
        bit_depth_luma,
        bit_depth_chroma,
        log2_max_poc_lsb,
        max_num_reorder,
    })
}

/// The PPS fields that come before the POC in a slice header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pps {
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u32,
}

pub fn parse_pps(nal: &[u8]) -> Result<Pps> {
    let data = rbsp(nal);
    let mut b = Bits { data: &data, pos: 0 };
    b.ue()?;
    b.ue()?;
    b.flag()?; // dependent_slice_segments_enabled_flag
    Ok(Pps { output_flag_present: b.flag()?, num_extra_slice_header_bits: b.u(3)? })
}

/// `(first_slice_segment_in_pic_flag, slice_pic_order_cnt_lsb)` of a VCL NAL unit (0 for IDR).
fn slice_poc_lsb(nal: &[u8], sps: &Sps, pps: &Pps) -> Result<(bool, u32)> {
    let t = nal_type(nal);
    let data = rbsp(nal);
    let mut b = Bits { data: &data, pos: 0 };
    let first = b.flag()?;
    if (16..=23).contains(&t) {
        b.u(1)?;
    }
    b.ue()?; // slice_pic_parameter_set_id
    if !first {
        // A later slice of the same picture: the picture's POC came with its first slice.
        return Ok((false, 0));
    }
    b.u(pps.num_extra_slice_header_bits)?;
    b.ue()?; // slice_type
    if pps.output_flag_present {
        b.u(1)?;
    }
    if t == NAL_IDR_W_RADL || t == NAL_IDR_N_LP {
        return Ok((true, 0));
    }
    Ok((true, b.u(sps.log2_max_poc_lsb)?))
}

/// One access unit in decode order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessUnit {
    /// Length-prefixed VCL NAL units (4-byte big-endian lengths).
    pub data: Vec<u8>,
    pub idr: bool,
    /// Picture order count since the last IDR.
    pub poc: i32,
}

/// A parsed stream: the parameter sets and the pictures in decode order.
#[derive(Clone, Debug)]
pub struct Stream {
    pub vps: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub sps_info: Sps,
    pub units: Vec<AccessUnit>,
}

/// Split an Annex-B stream into access units and work out each picture's POC (8.3.1). Only
/// the first VPS, SPS and PPS are kept (the stream must not change them); SEI, AUD and
/// end-of-sequence units are dropped.
pub fn parse_stream(stream: &[u8]) -> Result<Stream> {
    let (mut vps, mut sps, mut pps) = (None, None, None);
    let mut parsed: Option<(Sps, Pps)> = None;
    let mut units: Vec<AccessUnit> = vec![];
    let (mut prev_tid0_poc, mut ok) = (0i32, true);
    for nal in split_annexb(stream) {
        let t = nal_type(nal);
        match t {
            NAL_VPS => ok &= vps.get_or_insert_with(|| nal.to_vec()).as_slice() == nal,
            NAL_SPS => ok &= sps.get_or_insert_with(|| nal.to_vec()).as_slice() == nal,
            NAL_PPS => ok &= pps.get_or_insert_with(|| nal.to_vec()).as_slice() == nal,
            0..=31 => {
                if parsed.is_none() {
                    let s = parse_sps(sps.as_deref().ok_or_else(|| bad("a picture comes before the SPS"))?)?;
                    let p = parse_pps(pps.as_deref().ok_or_else(|| bad("a picture comes before the PPS"))?)?;
                    parsed = Some((s, p));
                }
                let Some((s, p)) = &parsed else { continue };
                let (first, lsb) = slice_poc_lsb(nal, s, p)?;
                let len = u32::try_from(nal.len()).map_err(|_| bad("a NAL unit is too large"))?;
                if first {
                    let idr = t == NAL_IDR_W_RADL || t == NAL_IDR_N_LP;
                    let poc = if idr { 0 } else { poc_from_lsb(lsb, prev_tid0_poc, s.log2_max_poc_lsb) };
                    // Sub-layer non-reference pictures (even types below 16), RASL and RADL do
                    // not move the POC anchor.
                    let anchor = temporal_id(nal) == 0 && !(t <= 14 && t.is_multiple_of(2)) && !(6..=9).contains(&t);
                    if idr || anchor {
                        prev_tid0_poc = poc;
                    }
                    units.push(AccessUnit { data: vec![], idr, poc });
                }
                let au = units.last_mut().ok_or_else(|| bad("a slice comes before the first slice of a picture"))?;
                au.data.extend_from_slice(&len.to_be_bytes());
                au.data.extend_from_slice(nal);
            }
            _ => {}
        }
    }
    if !ok {
        return Err(bad("the parameter sets change within the stream"));
    }
    let (Some(vps), Some(sps), Some(pps), Some((sps_info, _))) = (vps, sps, pps, parsed) else {
        return Err(bad("it has no parameter sets or no pictures"));
    };
    Ok(Stream { vps, sps, pps, sps_info, units })
}

fn poc_from_lsb(lsb: u32, prev: i32, log2_max: u32) -> i32 {
    let max = 1i32 << log2_max;
    let prev_lsb = prev & (max - 1);
    let prev_msb = prev - prev_lsb;
    let lsb = lsb as i32;
    let msb = if lsb < prev_lsb && prev_lsb - lsb >= max / 2 {
        prev_msb + max
    } else if lsb > prev_lsb && lsb - prev_lsb > max / 2 {
        prev_msb - max
    } else {
        prev_msb
    };
    msb + lsb
}

/// The HEVCDecoderConfigurationRecord for a stream's parameter sets, 4-byte NAL lengths.
pub fn hvcc(vps: &[u8], sps: &[u8], pps: &[u8], info: &Sps) -> Result<Vec<u8>> {
    let mut out = vec![1u8];
    out.extend_from_slice(&info.ptl);
    out.extend_from_slice(&[0xF0, 0x00]); // reserved, min_spatial_segmentation_idc 0
    out.push(0xFC); // reserved, parallelismType 0
    out.push(0xFC | (info.chroma_format_idc & 3) as u8);
    out.push(0xF8 | (info.bit_depth_luma.saturating_sub(8) & 7) as u8);
    out.push(0xF8 | (info.bit_depth_chroma.saturating_sub(8) & 7) as u8);
    out.extend_from_slice(&[0, 0]); // avgFrameRate unspecified
    out.push((info.max_sub_layers & 7) << 3 | u8::from(info.temporal_id_nesting) << 2 | 3);
    out.push(3);
    for (t, nal) in [(NAL_VPS, vps), (NAL_SPS, sps), (NAL_PPS, pps)] {
        out.push(0x80 | t);
        out.extend_from_slice(&1u16.to_be_bytes());
        let len = u16::try_from(nal.len()).map_err(|_| bad("a parameter set is too large"))?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}

/// The parameter sets of an `hvcC` record, in record order.
pub fn hvcc_nals(hvcc: &[u8]) -> Option<Vec<Vec<u8>>> {
    let arrays = *hvcc.get(22)?;
    let mut at = 23usize;
    let mut out = vec![];
    for _ in 0..arrays {
        let n = u16::from_be_bytes([*hvcc.get(at + 1)?, *hvcc.get(at + 2)?]);
        at += 3;
        for _ in 0..n {
            let len = u16::from_be_bytes([*hvcc.get(at)?, *hvcc.get(at + 1)?]) as usize;
            out.push(hvcc.get(at + 2..at + 2 + len)?.to_vec());
            at += 2 + len;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poc_msb_wraps_both_ways() {
        assert_eq!(poc_from_lsb(5, 3, 8), 5);
        assert_eq!(poc_from_lsb(2, 250, 8), 258);
        assert_eq!(poc_from_lsb(250, 260, 8), 250);
    }

    #[test]
    fn emulation_prevention_is_removed() {
        assert_eq!(rbsp(&[0x40, 0x01, 0, 0, 3, 1, 0, 0, 3]), vec![0, 0, 1, 0, 0]);
    }

    #[test]
    fn annexb_splits_on_three_and_four_byte_start_codes() {
        let s = [0, 0, 0, 1, 0x40, 1, 9, 0, 0, 1, 0x42, 1, 7, 0, 0];
        assert_eq!(split_annexb(&s), vec![&[0x40, 1, 9][..], &[0x42, 1, 7][..]]);
    }
}
