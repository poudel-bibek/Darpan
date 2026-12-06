//! H.264 Annex-B elementary-stream scanner, SPS chroma parser, and AVCC converter
//! (`PROTOCOL.md` §3.2).

use std::ops::Range;

pub mod nal_type {
    pub const SLICE: u8 = 1;
    pub const IDR: u8 = 5;
    pub const SEI: u8 = 6;
    pub const SPS: u8 = 7;
    pub const PPS: u8 = 8;
    pub const AUD: u8 = 9;
}

/// One parsed Annex-B access unit: extracted parameter sets and length-prefixed AVCC payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    /// 4-byte big-endian length-prefixed slice (and SEI) NAL units; SPS, PPS, and AUD omitted.
    pub avcc: Vec<u8>,
    pub nal_types: Vec<u8>,
    pub has_idr: bool,
    pub has_nonref_slice: bool,
}

/// Splits an Annex-B buffer into NAL unit byte ranges (start codes excluded).
/// Handles 3- and 4-byte start codes; trailing zero bytes belonging to a following 4-byte
/// start code are excluded from the preceding NAL.
pub fn split(b: &[u8]) -> Vec<Range<usize>> {
    let mut out = Vec::with_capacity(8);
    let n = b.len();
    let mut i = 0usize;
    let mut start: Option<usize> = None;
    while i + 2 < n {
        let c = b[i + 2];
        if c > 1 {
            i += 3;
            continue;
        }
        if c == 1 && b[i] == 0 && b[i + 1] == 0 {
            if let Some(s) = start {
                let mut end = i;
                while end > s && b[end - 1] == 0 {
                    end -= 1;
                }
                if end > s {
                    out.push(s..end);
                }
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        if s < n {
            out.push(s..n);
        }
    }
    out
}

/// Splits an Annex-B access unit into SPS/PPS parameter sets and an AVCC payload.
pub fn access_unit(b: &[u8]) -> AccessUnit {
    let nals = split(b);
    let mut avcc_len = 0usize;
    let mut sps_range: Option<Range<usize>> = None;
    let mut pps_range: Option<Range<usize>> = None;
    let mut nal_types = Vec::with_capacity(nals.len());
    let mut has_idr = false;
    let mut has_nonref_slice = false;

    for r in &nals {
        let hdr = b[r.start];
        let t = hdr & 0x1F;
        nal_types.push(t);
        if t == nal_type::IDR {
            has_idr = true;
        } else if t == nal_type::SLICE && (hdr & 0x60) == 0 {
            has_nonref_slice = true;
        }
        match t {
            nal_type::SPS => sps_range = Some(r.clone()),
            nal_type::PPS => pps_range = Some(r.clone()),
            nal_type::AUD => {}
            _ => avcc_len += 4 + r.len(),
        }
    }

    let mut avcc = Vec::with_capacity(avcc_len);
    for (r, &t) in nals.iter().zip(nal_types.iter()) {
        if matches!(t, nal_type::SPS | nal_type::PPS | nal_type::AUD) {
            continue;
        }
        avcc.extend_from_slice(&(r.len() as u32).to_be_bytes());
        avcc.extend_from_slice(&b[r.clone()]);
    }

    AccessUnit {
        sps: sps_range.map(|r| b[r].to_vec()),
        pps: pps_range.map(|r| b[r].to_vec()),
        avcc,
        nal_types,
        has_idr,
        has_nonref_slice,
    }
}

/// Converts length-prefixed AVCC data back to Annex-B with 4-byte start codes, optionally
/// prepending parameter sets (e.g. SPS, PPS).
pub fn from_avcc(d: &[u8], length_size: usize, prepend: &[&[u8]]) -> Vec<u8> {
    const SC: [u8; 4] = [0, 0, 0, 1];
    let mut out = Vec::with_capacity(d.len() + 16 * (prepend.len() + 4));
    for p in prepend {
        out.extend_from_slice(&SC);
        out.extend_from_slice(p);
    }
    if length_size == 0 || length_size > 4 {
        return out;
    }
    let mut o = 0usize;
    while o + length_size <= d.len() {
        let mut len = 0usize;
        for &byte in &d[o..o + length_size] {
            len = (len << 8) | (byte as usize);
        }
        o += length_size;
        if len == 0 || o + len > d.len() {
            break;
        }
        out.extend_from_slice(&SC);
        out.extend_from_slice(&d[o..o + len]);
        o += len;
    }
    out
}

/// Splits an Annex-B elementary stream with AUD NALs into access units.
pub fn split_access_units_by_aud(d: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for r in split(d) {
        if (d[r.start] & 0x1F) == nal_type::AUD && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        cur.extend_from_slice(&[0, 0, 0, 1]);
        cur.extend_from_slice(&d[r]);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Splits an Annex-B stream without AUDs into one access unit per picture (slice/IDR),
/// keeping preceding parameter sets / SEI attached to the next slice.
pub fn split_pictures(d: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    for r in split(d) {
        cur.extend_from_slice(&[0, 0, 0, 1]);
        cur.extend_from_slice(&d[r.clone()]);
        let t = d[r.start] & 0x1F;
        if t == nal_type::SLICE || t == nal_type::IDR {
            out.push(std::mem::take(&mut cur));
        }
    }
    out
}

/// Builds an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` (`avcC`) for one SPS/PPS pair,
/// 4-byte NAL lengths. Supports both High 4:2:0 and High 4:4:4 Predictive (profile 244).
pub fn avcc_decoder_config(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    if sps.len() < 4 || pps.is_empty() || sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
        return Vec::new();
    }
    let profile = sps[1];
    let high = matches!(profile, 100 | 110 | 122 | 144 | 244);
    let mut b = Vec::with_capacity(11 + sps.len() + pps.len() + if high { 4 } else { 0 });
    b.extend_from_slice(&[
        1,
        sps[1],
        sps[2],
        sps[3],
        0xFF,
        0xE1,
        (sps.len() >> 8) as u8,
        (sps.len() & 0xFF) as u8,
    ]);
    b.extend_from_slice(sps);
    b.extend_from_slice(&[1, (pps.len() >> 8) as u8, (pps.len() & 0xFF) as u8]);
    b.extend_from_slice(pps);
    if high {
        let chroma = sps_chroma_format(sps) & 0x03;
        b.extend_from_slice(&[0xFC | chroma, 0xF8, 0xF8, 0]);
    }
    b
}

/// Returns `chroma_format_idc` from an H.264 SPS NAL unit (1 = 4:2:0, 3 = 4:4:4).
/// Returns 1 for Baseline/Main profiles or truncated inputs.
pub fn sps_chroma_format(sps: &[u8]) -> u8 {
    if sps.len() < 2 {
        return 1;
    }
    let mut r = BitReader::unescaping(&sps[1..]);
    let Some(profile) = r.bits(8) else {
        return 1;
    };
    let _ = r.bits(16); // constraint flags + level_idc
    let _ = r.ue(); // seq_parameter_set_id
    let is_high = matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    );
    if !is_high {
        return 1;
    }
    r.ue().map(|v| v as u8).unwrap_or(1)
}

struct BitReader {
    bytes: Vec<u8>,
    pos: usize,
}

impl BitReader {
    fn unescaping(data: &[u8]) -> Self {
        let mut out = Vec::with_capacity(data.len());
        let mut zeros = 0u8;
        for &b in data {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            out.push(b);
            zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
        }
        Self { bytes: out, pos: 0 }
    }

    fn bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            if self.pos >= self.bytes.len() * 8 {
                return None;
            }
            let bit = (self.bytes[self.pos / 8] >> (7 - (self.pos % 8))) & 1;
            v = (v << 1) | (bit as u32);
            self.pos += 1;
        }
        Some(v)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        loop {
            let b = self.bits(1)?;
            if b == 1 {
                break;
            }
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.bits(zeros)?;
        Some(((1u32 << zeros) - 1) + rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../linux/tools/fixtures")
    }

    #[test]
    fn split_and_avcc_roundtrip_matches_mac_vectors() {
        let s: Vec<u8> = vec![
            0, 0, 0, 1, 0x67, 1, 2, 3, // 4-byte SC, SPS
            0, 0, 1, 0x68, 4, 5, // 3-byte SC, PPS
            0, 0, 0, 1, 0x65, 0, 0, 3, 0, 9, // 4-byte SC, IDR with EPB
            0, 0, 1, 0x06, 7, 0, 0, // 3-byte SC, SEI with trailing zeros
        ];
        let ranges = split(&s);
        assert_eq!(ranges.len(), 4);
        assert_eq!(&s[ranges[0].clone()], &[0x67, 1, 2, 3]);
        assert_eq!(&s[ranges[1].clone()], &[0x68, 4, 5]);
        assert_eq!(&s[ranges[2].clone()], &[0x65, 0, 0, 3, 0, 9]);
        assert_eq!(&s[ranges[3].clone()], &[0x06, 7, 0, 0]);

        let au = access_unit(&s);
        assert_eq!(au.sps.as_deref(), Some(&[0x67, 1, 2, 3][..]));
        assert_eq!(au.pps.as_deref(), Some(&[0x68, 4, 5][..]));
        assert_eq!(au.nal_types, vec![7, 8, 5, 6]);
        assert!(au.has_idr);
        assert!(!au.has_nonref_slice);
        assert_eq!(
            hex(&au.avcc),
            "000000066500000300090000000406070000"
        );

        let with_aud = [0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x41, 0xAA, 0xBB];
        let au2 = access_unit(&with_aud);
        assert_eq!(au2.nal_types, vec![9, 1]);
        assert_eq!(hex(&au2.avcc), "0000000341aabb");
        assert!(!au2.has_idr);

        assert!(split(&[1, 2, 3]).is_empty());
        assert!(split(&[]).is_empty());

        let annex = from_avcc(&au.avcc, 4, &[au.sps.as_deref().unwrap(), au.pps.as_deref().unwrap()]);
        let back = access_unit(&annex);
        assert_eq!(back.avcc, au.avcc);
        assert_eq!(back.sps, au.sps);
        assert_eq!(back.pps, au.pps);
    }

    #[test]
    fn sps_chroma_and_avcc_record() {
        let sps_444 = [
            0x67, 0xf4, 0x00, 0x33, 0x91, 0x85, 0x95, 0x00, 0x50, 0x01, 0x6b, 0x4d, 0x40, 0x43,
            0x40, 0x41, 0xe9, 0x54,
        ];
        assert_eq!(sps_chroma_format(&sps_444), 3);
        let pps_444 = [0x68, 0xce, 0x3c, 0xb0];
        let rec_444 = avcc_decoder_config(&sps_444, &pps_444);
        assert_eq!(&rec_444[rec_444.len() - 4..], &[0xFF, 0xF8, 0xF8, 0]);

        let hd_sps = unhex("6764002aacb403c0113f2e02d4043405000003000100000300788f1832a0");
        let hd_pps = unhex("68ef0f2c8b");
        assert_eq!(sps_chroma_format(&hd_sps), 1);
        let rec_hd = avcc_decoder_config(&hd_sps, &hd_pps);
        assert_eq!(&rec_hd[..6], &[1, 0x64, 0x00, 0x2a, 0xFF, 0xE1]);
        assert_eq!(&rec_hd[rec_hd.len() - 4..], &[0xFD, 0xF8, 0xF8, 0]);

        assert_eq!(sps_chroma_format(&[0x67, 0x42, 0x00, 0x1e, 0x95]), 1);
        assert_eq!(sps_chroma_format(&[0x67]), 1);
        assert!(avcc_decoder_config(&[0x67], &hd_pps).is_empty());
    }

    #[test]
    fn parses_all_three_real_host_fixtures() {
        let fixtures = [
            ("nonref-thin-line-640x360", 1u8),
            ("vulkan-640x360", 1u8),
            ("vulkan-444-2560x1440", 3u8),
        ];
        for (name, expected_chroma) in fixtures {
            let dir = fixture_dir();
            let stream = std::fs::read(dir.join(format!("{name}.h264")))
                .unwrap_or_else(|e| panic!("read {name}.h264: {e}"));
            let meta_bytes = std::fs::read(dir.join(format!("{name}.json")))
                .unwrap_or_else(|e| panic!("read {name}.json: {e}"));
            let meta: serde_json::Value = serde_json::from_slice(&meta_bytes).unwrap();

            let expected_frames = meta["frames"].as_u64().unwrap() as usize;
            let expected_bytes = meta["bytes"].as_u64().unwrap() as usize;
            assert_eq!(stream.len(), expected_bytes, "{name}: file size");

            let expected_idr: Vec<usize> = meta["idr"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap() as usize)
                .collect();
            let expected_nonref: Vec<usize> = meta["nonref"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap() as usize)
                .collect();

            let pics = split_pictures(&stream);
            assert_eq!(pics.len(), expected_frames, "{name}: picture count");

            let mut idr_idx = Vec::new();
            let mut nonref_idx = Vec::new();
            for (idx, pic) in pics.iter().enumerate() {
                let au = access_unit(pic);
                assert!(!au.avcc.is_empty(), "{name} frame {idx}: non-empty AVCC");
                if idx == 0 {
                    let sps = au.sps.as_deref().expect("IDR carries SPS");
                    let pps = au.pps.as_deref().expect("IDR carries PPS");
                    assert_eq!(sps_chroma_format(sps), expected_chroma, "{name}: chroma");
                    let avcc_cfg = avcc_decoder_config(sps, pps);
                    assert!(!avcc_cfg.is_empty(), "{name}: valid avcC");
                    // Verify AVCC -> Annex-B -> AVCC round-trip on the real keyframe.
                    let rebuilt = from_avcc(&au.avcc, 4, &[sps, pps]);
                    let au_back = access_unit(&rebuilt);
                    assert_eq!(au_back.avcc, au.avcc, "{name}: keyframe roundtrip");
                }
                if au.has_idr {
                    idr_idx.push(idx);
                }
                if au.has_nonref_slice {
                    nonref_idx.push(idx);
                }
            }
            assert_eq!(idr_idx, expected_idr, "{name}: IDR indices");
            assert_eq!(nonref_idx, expected_nonref, "{name}: non-reference indices");
        }
    }
}
