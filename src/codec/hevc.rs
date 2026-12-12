//! The HEVC pieces HEIC needs before ffmpeg sees a byte: the `hvcC` decoder
//! configuration, conversion of length-prefixed NAL units to an Annex B
//! stream, and the colour description in the sequence parameter set's VUI.
//! All of it is bounded parsing in safe Rust.

use crate::bytes::Reader;
use crate::error::{Error, Result};

/// NAL unit types (H.265 table 7-1).
const NAL_VPS: u8 = 32;
const NAL_SPS: u8 = 33;
const NAL_PPS: u8 = 34;

/// Start code in front of every NAL unit of an Annex B stream.
const START: [u8; 4] = [0, 0, 0, 1];

/// The decoder configuration record (ISO/IEC 14496-15, 8.3.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HvcC {
    /// 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
    pub(crate) chroma_format: u8,
    pub(crate) bit_depth_luma: u8,
    pub(crate) bit_depth_chroma: u8,
    /// Size of the length field in front of each NAL unit: 1, 2 or 4.
    length_size: usize,
    /// Parameter sets (VPS, SPS, PPS, and any SEI), in record order.
    nals: Vec<Vec<u8>>,
}

/// Colour description from the VUI. H.273 codes; `2` means unspecified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Vui {
    pub(crate) primaries: u16,
    pub(crate) transfer: u16,
    pub(crate) matrix: u16,
    pub(crate) full_range: bool,
}

impl Vui {
    /// What a stream without a video signal description means: limited
    /// range, everything unspecified.
    pub(crate) const DEFAULT: Vui = Vui {
        primaries: 2,
        transfer: 2,
        matrix: 2,
        full_range: false,
    };
}

fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0xFF, |b| (b >> 1) & 0x3F)
}

impl HvcC {
    /// Parse an `hvcC` payload.
    pub(crate) fn parse(b: &[u8]) -> Result<Self> {
        let mut r = Reader::new(b, "hevc config");
        if r.u8()? != 1 {
            return Err(Error::corrupt("hevc config version"));
        }
        // Profile, tier, compatibility and constraint flags, level, spatial
        // segmentation and parallelism: 15 bytes the decoder reads itself.
        r.skip(15)?;
        let chroma_format = r.u8()? & 0x03;
        let bit_depth_luma = (r.u8()? & 0x07) + 8;
        let bit_depth_chroma = (r.u8()? & 0x07) + 8;
        r.skip(2)?; // average frame rate
        let length_size = usize::from(r.u8()? & 0x03) + 1;
        if length_size == 3 {
            return Err(Error::corrupt("hevc config length size"));
        }
        let arrays = r.u8()?;
        let mut nals = Vec::new();
        for _ in 0..arrays {
            let _kind = r.u8()?;
            let count = r.u16_be()?;
            for _ in 0..count {
                let n = usize::from(r.u16_be()?);
                let nal = r.take(n)?;
                if nal.len() < 2 {
                    return Err(Error::corrupt("hevc config: empty parameter set"));
                }
                nals.push(nal.to_vec());
            }
        }
        let has = |t| nals.iter().any(|n| nal_type(n) == t);
        if !(has(NAL_VPS) && has(NAL_SPS) && has(NAL_PPS)) {
            return Err(Error::corrupt("hevc config: missing parameter sets"));
        }
        Ok(Self {
            chroma_format,
            bit_depth_luma,
            bit_depth_chroma,
            length_size,
            nals,
        })
    }

    /// Append one picture as Annex B: the parameter sets, then the item's
    /// NAL units with start codes in place of their length fields.
    pub(crate) fn append_annex_b(&self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        for nal in &self.nals {
            out.extend_from_slice(&START);
            out.extend_from_slice(nal);
        }
        let mut r = Reader::new(data, "hevc picture");
        let mut any = false;
        while !r.is_empty() {
            let n = usize::try_from(r.uint_be(self.length_size as u8)?)
                .map_err(|_| Error::corrupt("hevc nal length"))?;
            let nal = r.take(n)?;
            if nal.len() < 2 {
                return Err(Error::corrupt("hevc: empty nal unit"));
            }
            out.extend_from_slice(&START);
            out.extend_from_slice(nal);
            any = true;
        }
        if !any {
            return Err(Error::corrupt("hevc: picture without data"));
        }
        Ok(())
    }

    /// The colour description in the first SPS's VUI, or the default for a
    /// stream that has none (or an SPS this reader cannot follow).
    pub(crate) fn vui(&self) -> Vui {
        self.nals
            .iter()
            .find(|n| nal_type(n) == NAL_SPS)
            .and_then(|n| sps_vui(n))
            .unwrap_or(Vui::DEFAULT)
    }
}

/// Exp-Golomb bit reader over an RBSP (emulation prevention removed).
struct Bits {
    data: Vec<u8>,
    pos: usize,
}

impl Bits {
    fn new(nal_payload: &[u8]) -> Self {
        let mut data = Vec::with_capacity(nal_payload.len());
        let mut zeros = 0;
        for &b in nal_payload {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            data.push(b);
        }
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(v))
    }

    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.bit()? == 1)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos = self.pos.checked_add(n)?;
        (self.pos <= self.data.len() * 8).then_some(())
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.u(zeros)?;
        Some(((1u64 << zeros) - 1 + u64::from(rest)).min(u64::from(u32::MAX)) as u32)
    }

    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        let mag = i32::try_from(k.div_ceil(2)).ok()?;
        Some(if k % 2 == 1 { mag } else { -mag })
    }
}

/// `profile_tier_level(1, max_sub_layers_minus1)`.
fn skip_profile_tier_level(r: &mut Bits, max_sub_layers_minus1: u32) -> Option<()> {
    r.skip(88)?; // general profile space .. general_inbld/reserved
    r.skip(8)?; // general_level_idc
    let mut present = Vec::new();
    for _ in 0..max_sub_layers_minus1 {
        present.push((r.flag()?, r.flag()?));
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip(2)?;
        }
    }
    for (profile, level) in present {
        if profile {
            r.skip(88)?;
        }
        if level {
            r.skip(8)?;
        }
    }
    Some(())
}

fn skip_scaling_list_data(r: &mut Bits) -> Option<()> {
    for size_id in 0..4u32 {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0;
        while matrix_id < 6 {
            if !r.flag()? {
                r.ue()?; // scaling_list_pred_matrix_id_delta
            } else {
                let coefs = 64.min(1 << (4 + (size_id << 1)));
                if size_id > 1 {
                    r.se()?; // dc coefficient
                }
                for _ in 0..coefs {
                    r.se()?;
                }
            }
            matrix_id += step;
        }
    }
    Some(())
}

/// `st_ref_pic_set(idx)` in an SPS. `sets` holds the delta POCs of the sets
/// parsed so far, which inter-set prediction refers to.
fn skip_st_ref_pic_set(r: &mut Bits, idx: usize, sets: &mut Vec<Vec<i32>>) -> Option<()> {
    let predicted = idx != 0 && r.flag()?;
    let mut deltas = Vec::new();
    if predicted {
        // In an SPS the reference is always the previous set.
        let reference = sets.get(idx - 1)?.clone();
        let sign = r.flag()?;
        let abs = i32::try_from(r.ue()?.checked_add(1)?).ok()?;
        let delta_rps = if sign { -abs } else { abs };
        for j in 0..=reference.len() {
            let used = r.flag()?;
            let use_delta = if used { true } else { r.flag()? };
            if use_delta {
                let d = match reference.get(j) {
                    Some(&p) => p.checked_add(delta_rps)?,
                    None => delta_rps,
                };
                if d != 0 {
                    deltas.push(d);
                }
            }
        }
    } else {
        let negative = r.ue()?;
        let positive = r.ue()?;
        if negative > 16 || positive > 16 {
            return None;
        }
        let mut poc = 0i32;
        for _ in 0..negative {
            poc = poc.checked_sub(i32::try_from(r.ue()?.checked_add(1)?).ok()?)?;
            r.flag()?;
            deltas.push(poc);
        }
        poc = 0;
        for _ in 0..positive {
            poc = poc.checked_add(i32::try_from(r.ue()?.checked_add(1)?).ok()?)?;
            r.flag()?;
            deltas.push(poc);
        }
    }
    if deltas.len() > 32 {
        return None;
    }
    sets.push(deltas);
    Some(())
}

/// Walk an SPS NAL unit up to the VUI's video signal description.
fn sps_vui(nal: &[u8]) -> Option<Vui> {
    let mut r = Bits::new(nal.get(2..)?);
    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.u(3)?;
    r.skip(1)?; // temporal id nesting
    skip_profile_tier_level(&mut r, max_sub_layers_minus1)?;
    r.ue()?; // sps_seq_parameter_set_id
    if r.ue()? == 3 {
        r.skip(1)?; // separate_colour_plane_flag
    }
    r.ue()?; // width
    r.ue()?; // height
    if r.flag()? {
        for _ in 0..4 {
            r.ue()?; // conformance window
        }
    }
    r.ue()?; // bit_depth_luma_minus8
    r.ue()?; // bit_depth_chroma_minus8
    let poc_lsb_bits = r.ue()?.checked_add(4)?;
    if poc_lsb_bits > 16 {
        return None;
    }
    let all_sub_layers = r.flag()?;
    let first = if all_sub_layers {
        0
    } else {
        max_sub_layers_minus1
    };
    for _ in first..=max_sub_layers_minus1 {
        r.ue()?;
        r.ue()?;
        r.ue()?;
    }
    for _ in 0..6 {
        r.ue()?; // coding block, transform block sizes and depths
    }
    if r.flag()? && r.flag()? {
        skip_scaling_list_data(&mut r)?;
    }
    r.skip(2)?; // amp, sample adaptive offset
    if r.flag()? {
        r.skip(8)?; // pcm sample bit depths
        r.ue()?;
        r.ue()?;
        r.skip(1)?;
    }
    let sets = r.ue()?;
    if sets > 64 {
        return None;
    }
    let mut parsed = Vec::new();
    for i in 0..sets as usize {
        skip_st_ref_pic_set(&mut r, i, &mut parsed)?;
    }
    if r.flag()? {
        let long_term = r.ue()?;
        if long_term > 32 {
            return None;
        }
        for _ in 0..long_term {
            r.skip(poc_lsb_bits as usize + 1)?;
        }
    }
    r.skip(2)?; // temporal mvp, strong intra smoothing
    if !r.flag()? {
        return Some(Vui::DEFAULT);
    }
    if r.flag()? && r.u(8)? == 255 {
        r.skip(32)?; // sample aspect ratio
    }
    if r.flag()? {
        r.skip(1)?; // overscan appropriate
    }
    if !r.flag()? {
        return Some(Vui::DEFAULT);
    }
    r.skip(3)?; // video_format
    let full_range = r.flag()?;
    let mut vui = Vui {
        full_range,
        ..Vui::DEFAULT
    };
    if r.flag()? {
        vui.primaries = r.u(8)? as u16;
        vui.transfer = r.u(8)? as u16;
        vui.matrix = r.u(8)? as u16;
    }
    Some(vui)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Split an Annex B stream into NAL units.
    pub(crate) fn nal_units(stream: &[u8]) -> Vec<&[u8]> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 <= stream.len() {
            if stream[i..i + 3] == [0, 0, 1] {
                starts.push(i + 3);
                i += 3;
            } else {
                i += 1;
            }
        }
        let mut out = Vec::new();
        for (k, &s) in starts.iter().enumerate() {
            let mut e = starts.get(k + 1).map_or(stream.len(), |&n| n - 3);
            while e > s && stream[e - 1] == 0 {
                e -= 1;
            }
            out.push(&stream[s..e]);
        }
        out
    }

    /// Turn an encoder's Annex B stream into an `hvcC` payload and one
    /// length-prefixed item per picture, as a HEIF writer would.
    pub(crate) fn to_items(stream: &[u8], chroma: u8, depth: u8) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut params = Vec::new();
        let mut pictures: Vec<Vec<u8>> = Vec::new();
        for nal in nal_units(stream) {
            let t = nal_type(nal);
            if matches!(t, NAL_VPS | NAL_SPS | NAL_PPS) {
                params.push(nal);
            } else if t < 32 {
                // A slice; first_slice_segment_in_pic_flag starts a picture.
                if nal[2] & 0x80 != 0 || pictures.is_empty() {
                    pictures.push(Vec::new());
                }
                let p = pictures.last_mut().unwrap();
                p.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                p.extend_from_slice(nal);
            }
        }
        let mut c = vec![1, 1, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 90, 0xF0, 0, 0xFC];
        c.push(0xFC | chroma);
        c.push(0xF8 | (depth - 8));
        c.push(0xF8 | (depth - 8));
        c.extend_from_slice(&[0, 0, 0x0F, params.len() as u8]);
        for p in params {
            c.extend_from_slice(&[0x80 | nal_type(p), 0, 1]);
            c.extend_from_slice(&(p.len() as u16).to_be_bytes());
            c.extend_from_slice(p);
        }
        (c, pictures)
    }

    const TILES8: &[u8] = include_bytes!("testdata/tiles8.hevc");
    const TILE10: &[u8] = include_bytes!("testdata/tile10.hevc");

    #[test]
    fn test_hvcc_round_trip_and_annex_b() {
        let (cfg, pics) = to_items(TILES8, 1, 8);
        assert_eq!(pics.len(), 2);
        let h = HvcC::parse(&cfg).unwrap();
        assert_eq!((h.chroma_format, h.bit_depth_luma), (1, 8));
        let mut out = Vec::new();
        h.append_annex_b(&pics[0], &mut out).unwrap();
        assert_eq!(&out[..4], &START);
        // Parameter sets plus the picture's slices, nothing lost.
        let n = nal_units(&out).len();
        assert!(n >= 4, "{n}");
    }

    #[test]
    fn test_vui_colour_is_read() {
        // tiles8 was encoded with no colour description.
        let (cfg, _) = to_items(TILES8, 1, 8);
        assert_eq!(HvcC::parse(&cfg).unwrap().vui(), Vui::DEFAULT);
        // tile10 says BT.709, full range.
        let (cfg, _) = to_items(TILE10, 1, 10);
        let v = HvcC::parse(&cfg).unwrap().vui();
        assert_eq!(
            v,
            Vui {
                primaries: 1,
                transfer: 1,
                matrix: 1,
                full_range: true
            }
        );
    }

    #[test]
    fn test_hevc_parsers_survive_hostile_bytes() {
        let (cfg, pics) = to_items(TILE10, 1, 10);
        for n in 0..cfg.len() {
            let _ = HvcC::parse(&cfg[..n]);
        }
        let h = HvcC::parse(&cfg).unwrap();
        for n in 0..pics[0].len() {
            let _ = h.append_annex_b(&pics[0][..n], &mut Vec::new());
        }
        for nal in &h.nals {
            for i in 0..nal.len() * 8 {
                let mut m = nal.clone();
                m[i / 8] ^= 1 << (i % 8);
                let _ = sps_vui(&m);
            }
            for n in 0..nal.len() {
                let _ = sps_vui(&nal[..n]);
            }
        }
        assert!(HvcC::parse(&[1]).is_err());
        assert!(h.append_annex_b(&[], &mut Vec::new()).is_err());
        assert!(h.append_annex_b(&[0, 0, 0, 9, 1], &mut Vec::new()).is_err());
    }
}
