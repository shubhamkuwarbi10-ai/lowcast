//! Annex-B / NAL unit parsing used by the hard checks: start codes, NAL types, parameter
//! sets, keyframes (IDR/IRAP) and the picture size coded in the SPS. Also a minimal SPS
//! writer so the self test and the unit tests can produce valid streams without FFmpeg.

use lowcast::protocol::Codec;

pub fn has_start_code(d: &[u8]) -> bool {
    d.starts_with(&[0, 0, 1]) || d.starts_with(&[0, 0, 0, 1])
}

/// NAL units (header first, start code removed) of an Annex-B buffer.
pub fn split(d: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = if k + 1 < starts.len() { starts[k + 1] - 3 } else { d.len() };
        // RBSP ends with a stop bit, so trailing zero bytes belong to the next start code.
        while e > s && d[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&d[s..e]);
        }
    }
    out
}

pub fn nal_type(codec: Codec, nal: &[u8]) -> u8 {
    match codec {
        Codec::H264 => nal[0] & 0x1f,
        Codec::Hevc => (nal[0] >> 1) & 0x3f,
    }
}

pub fn types(codec: Codec, d: &[u8]) -> Vec<u8> {
    split(d).into_iter().map(|n| nal_type(codec, n)).collect()
}

/// A picture a decoder can start from: H.264 IDR (5); HEVC BLA/IDR/CRA (16..=21).
pub fn is_irap(codec: Codec, t: u8) -> bool {
    match codec {
        Codec::H264 => t == 5,
        Codec::Hevc => (16..=21).contains(&t),
    }
}

/// Parameter sets a decoder needs before the first picture: H.264 SPS+PPS, HEVC VPS+SPS+PPS.
pub fn required_param_sets(codec: Codec) -> &'static [(u8, &'static str)] {
    match codec {
        Codec::H264 => &[(7, "SPS"), (8, "PPS")],
        Codec::Hevc => &[(32, "VPS"), (33, "SPS"), (34, "PPS")],
    }
}

/// Names of required parameter sets that are missing (empty = all present).
pub fn missing_param_sets(codec: Codec, types: &[u8]) -> Vec<&'static str> {
    required_param_sets(codec).iter().filter(|(t, _)| !types.contains(t)).map(|(_, n)| *n).collect()
}

/// Picture size (after cropping) coded in the first SPS of the buffer.
pub fn sps_size(codec: Codec, d: &[u8]) -> Option<(u32, u32)> {
    let sps_type = if codec == Codec::H264 { 7 } else { 33 };
    let nal = split(d).into_iter().find(|n| nal_type(codec, n) == sps_type)?;
    match codec {
        Codec::H264 => h264_sps_size(nal),
        Codec::Hevc => hevc_sps_size(nal),
    }
}

fn unescape(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len());
    let mut zeros = 0;
    for &b in d {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 8);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(d: &'a [u8]) -> Self {
        Bits { d, pos: 0 }
    }
    fn bit(&mut self) -> Option<u32> {
        let b = *self.d.get(self.pos / 8)?;
        let v = (b >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(v as u32)
    }
    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos += n;
        (self.pos <= self.d.len() * 8).then_some(())
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + self.u(zeros)? as u64) as u32)
    }
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { ((k + 1) / 2) as i32 } else { (-(k / 2)) as i32 })
    }
}

fn h264_sps_size(nal: &[u8]) -> Option<(u32, u32)> {
    let rbsp = unescape(nal.get(1..)?);
    let mut b = Bits::new(&rbsp);
    let profile = b.u(8)?;
    b.u(16)?; // constraint flags + level
    b.ue()?; // seq_parameter_set_id
    let mut chroma = 1;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        chroma = b.ue()?;
        if chroma == 3 && b.u(1)? == 1 {
            chroma = 0; // separate colour planes: ChromaArrayType 0
        }
        b.ue()?; // bit_depth_luma_minus8
        b.ue()?; // bit_depth_chroma_minus8
        b.u(1)?; // qpprime_y_zero_transform_bypass
        if b.u(1)? == 1 {
            let lists = if chroma != 3 { 8 } else { 12 };
            for i in 0..lists {
                if b.u(1)? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + b.se()? + 256) % 256;
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.u(1)?;
            b.se()?;
            b.se()?;
            for _ in 0..b.ue()? {
                b.se()?;
            }
        }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames
    b.u(1)?; // gaps_in_frame_num_value_allowed
    let w_mbs = b.ue()? + 1;
    let h_units = b.ue()? + 1;
    let frame_mbs_only = b.u(1)?;
    if frame_mbs_only == 0 {
        b.u(1)?;
    }
    b.u(1)?; // direct_8x8_inference
    let (mut l, mut r, mut t, mut bo) = (0, 0, 0, 0);
    if b.u(1)? == 1 {
        (l, r, t, bo) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
    }
    let (sub_w, sub_h) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let (cx, cy) = if chroma == 0 { (1, 2 - frame_mbs_only) } else { (sub_w, sub_h * (2 - frame_mbs_only)) };
    let w = (w_mbs * 16).checked_sub(cx * (l + r))?;
    let h = ((2 - frame_mbs_only) * h_units * 16).checked_sub(cy * (t + bo))?;
    Some((w, h))
}

fn hevc_sps_size(nal: &[u8]) -> Option<(u32, u32)> {
    let rbsp = unescape(nal.get(2..)?);
    let mut b = Bits::new(&rbsp);
    b.u(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = b.u(3)? as usize;
    b.u(1)?; // temporal_id_nesting
    b.skip(88)?; // general profile: space, tier, idc, 32 compat flags, 48 constraint bits
    b.u(8)?; // general_level_idc
    let mut present = [(false, false); 8];
    for p in present.iter_mut().take(max_sub_layers_minus1) {
        *p = (b.u(1)? == 1, b.u(1)? == 1);
    }
    if max_sub_layers_minus1 > 0 {
        b.skip(2 * (8 - max_sub_layers_minus1))?;
    }
    for &(prof, lvl) in present.iter().take(max_sub_layers_minus1) {
        if prof {
            b.skip(88)?;
        }
        if lvl {
            b.skip(8)?;
        }
    }
    b.ue()?; // sps_seq_parameter_set_id
    let chroma = b.ue()?;
    if chroma == 3 {
        b.u(1)?;
    }
    let w = b.ue()?;
    let h = b.ue()?;
    let (sub_w, sub_h) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let (mut l, mut r, mut t, mut bo) = (0, 0, 0, 0);
    if b.u(1)? == 1 {
        (l, r, t, bo) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
    }
    Some((w.checked_sub(sub_w * (l + r))?, h.checked_sub(sub_h * (t + bo))?))
}

#[derive(Default)]
struct Writer {
    out: Vec<u8>,
    n: u32,
}

impl Writer {
    fn u(&mut self, bits: u32, v: u32) {
        for i in (0..bits).rev() {
            if self.n % 8 == 0 {
                self.out.push(0);
            }
            let bit = ((v >> i) & 1) as u8;
            *self.out.last_mut().unwrap() |= bit << (7 - self.n % 8);
            self.n += 1;
        }
    }
    fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        self.u(len - 1, 0);
        for i in (0..len).rev() {
            self.u(1, ((x >> i) & 1) as u32);
        }
    }
    fn finish(mut self) -> Vec<u8> {
        self.u(1, 1); // rbsp_stop_one_bit, then zero alignment
        while self.n % 8 != 0 {
            self.u(1, 0);
        }
        self.out
    }
}

/// A minimal valid H.264 Baseline SPS NAL (header 0x67, no start code) for w x h, 4:2:0.
pub fn h264_sps(w: u32, h: u32) -> Vec<u8> {
    let (wm, hm) = (w.div_ceil(16), h.div_ceil(16));
    let mut b = Writer::default();
    b.u(8, 66); // Baseline
    b.u(8, 0);
    b.u(8, 40); // level 4.0
    b.ue(0);
    b.ue(0); // log2_max_frame_num_minus4
    b.ue(2); // pic_order_cnt_type
    b.ue(1); // max_num_ref_frames
    b.u(1, 0);
    b.ue(wm - 1);
    b.ue(hm - 1);
    b.u(1, 1); // frame_mbs_only
    b.u(1, 1); // direct_8x8_inference
    let (cr, cb) = ((wm * 16 - w) / 2, (hm * 16 - h) / 2);
    if cr > 0 || cb > 0 {
        b.u(1, 1);
        b.ue(0);
        b.ue(cr);
        b.ue(0);
        b.ue(cb);
    } else {
        b.u(1, 0);
    }
    b.u(1, 0); // no VUI
    let mut nal = vec![0x67];
    nal.extend(escape(&b.finish()));
    nal
}

/// A minimal HEVC Main SPS NAL (2-byte header, no start code) for w x h, 4:2:0, 8x8 min CU.
#[cfg(test)]
pub fn hevc_sps(w: u32, h: u32, sub_layers_minus1: u32) -> Vec<u8> {
    let (cw, ch) = (w.div_ceil(8) * 8, h.div_ceil(8) * 8);
    let mut b = Writer::default();
    b.u(4, 0);
    b.u(3, sub_layers_minus1);
    b.u(1, 1);
    // profile_tier_level: Main profile, compat flag for Main, progressive + frame-only.
    b.u(2, 0);
    b.u(1, 0);
    b.u(5, 1);
    b.u(32, 0x6000_0000);
    b.u(4, 0b1001);
    b.u(32, 0);
    b.u(12, 0);
    b.u(8, 120); // level 4.0
    for _ in 0..sub_layers_minus1 {
        b.u(1, 1); // sub_layer_profile_present
        b.u(1, 1); // sub_layer_level_present
    }
    if sub_layers_minus1 > 0 {
        for _ in sub_layers_minus1..8 {
            b.u(2, 0);
        }
    }
    for _ in 0..sub_layers_minus1 {
        b.u(32, 0x0100_0000);
        b.u(32, 0);
        b.u(24, 0);
        b.u(8, 90);
    }
    b.ue(0); // sps_seq_parameter_set_id
    b.ue(1); // chroma 4:2:0
    b.ue(cw);
    b.ue(ch);
    if cw != w || ch != h {
        b.u(1, 1);
        b.ue(0);
        b.ue((cw - w) / 2);
        b.ue(0);
        b.ue((ch - h) / 2);
    } else {
        b.u(1, 0);
    }
    b.ue(0); // bit_depth_luma_minus8 (rest of the SPS is not needed by the parser)
    let mut nal = vec![0x42, 0x01];
    nal.extend(escape(&b.finish()));
    nal
}

#[cfg(test)]
mod tests {
    use super::*;

    fn annexb(nals: &[&[u8]], long: bool) -> Vec<u8> {
        let mut out = Vec::new();
        for n in nals {
            out.extend_from_slice(if long { &[0, 0, 0, 1] } else { &[0, 0, 1] });
            out.extend_from_slice(n);
        }
        out
    }

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let d = [0, 0, 0, 1, 0x67, 0xAA, 0, 0, 1, 0x68, 0xBB, 0xCC, 0, 0, 0, 1, 0x65, 0x88];
        let n = split(&d);
        assert_eq!(n, vec![&[0x67, 0xAA][..], &[0x68, 0xBB, 0xCC][..], &[0x65, 0x88][..]]);
        assert_eq!(types(Codec::H264, &d), vec![7, 8, 5]);
        assert!(has_start_code(&d) && has_start_code(&d[1..]) && !has_start_code(&d[4..]));
        assert!(split(&[0x65, 0x88]).is_empty());
    }

    #[test]
    fn hevc_types_and_irap() {
        // VPS(32)=0x40 0x01, SPS(33)=0x42 0x01, PPS(34)=0x44 0x01, IDR_W_RADL(19)=0x26 0x01, TRAIL_R(1)=0x02 0x01
        let d = annexb(&[&[0x40, 1, 9], &[0x42, 1, 9], &[0x44, 1, 9], &[0x26, 1, 9], &[0x02, 1, 9]], true);
        let t = types(Codec::Hevc, &d);
        assert_eq!(t, vec![32, 33, 34, 19, 1]);
        assert!(missing_param_sets(Codec::Hevc, &t).is_empty());
        assert_eq!(missing_param_sets(Codec::Hevc, &[33, 34]), vec!["VPS"]);
        assert!(is_irap(Codec::Hevc, 19) && is_irap(Codec::Hevc, 21) && !is_irap(Codec::Hevc, 1));
        assert!(is_irap(Codec::H264, 5) && !is_irap(Codec::H264, 1));
        assert_eq!(missing_param_sets(Codec::H264, &[7]), vec!["PPS"]);
    }

    #[test]
    fn exp_golomb_and_emulation_prevention() {
        let mut w = Writer::default();
        for v in [0, 1, 2, 7, 254, 1919, 65535] {
            w.ue(v);
        }
        let d = w.finish();
        let mut b = Bits::new(&d);
        for v in [0, 1, 2, 7, 254, 1919, 65535] {
            assert_eq!(b.ue(), Some(v));
        }
        assert_eq!(escape(&[0, 0, 1, 0, 0, 0]), vec![0, 0, 3, 1, 0, 0, 3, 0]);
        assert_eq!(unescape(&escape(&[0, 0, 2, 0, 0, 3, 7])), vec![0, 0, 2, 0, 0, 3, 7]);
        // se(): codeNum 1 -> +1, 2 -> -1
        let mut w = Writer::default();
        w.ue(1);
        w.ue(2);
        let d = w.finish();
        let mut b = Bits::new(&d);
        assert_eq!((b.se(), b.se()), (Some(1), Some(-1)));
    }

    #[test]
    fn sps_size_roundtrip() {
        for (w, h) in [(1920, 1080), (1280, 720), (1366, 768), (3840, 2160), (2560, 1600), (720, 1612)] {
            let d = annexb(&[&h264_sps(w, h), &[0x68, 0xce, 0x38, 0x80]], false);
            assert_eq!(sps_size(Codec::H264, &d), Some((w, h)), "h264 {w}x{h}");
            for sl in [0, 2] {
                let d = annexb(&[&[0x40, 1, 0x0c], &hevc_sps(w, h, sl), &[0x44, 1, 0xc1]], true);
                assert_eq!(sps_size(Codec::Hevc, &d), Some((w, h)), "hevc {w}x{h} sub_layers {sl}");
            }
        }
    }

    /// SPS NAL units captured from FFmpeg 9.1 (gyan.dev build) encoders on the development PC
    /// (`ffmpeg -f lavfi -i testsrc2=size=WxH -frames:v 1 -c:v ENCODER out`).
    #[test]
    fn real_encoder_sps() {
        let x264_1080: &[u8] = &[
            0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
            0x00, 0x03, 0x00, 0xf0, 0x3c, 0x60, 0xc6, 0x58,
        ];
        let nvenc_h264_1080: &[u8] = &[
            0x67, 0x64, 0x00, 0x28, 0xac, 0x2c, 0xa5, 0x01, 0xe0, 0x08, 0x9f, 0x97, 0x01, 0x10, 0x00, 0x00, 0x3e, 0x80, 0x00,
            0x0e, 0xa6, 0x0e, 0x00, 0x00, 0x03, 0x01, 0x6e, 0x36, 0x00, 0x00, 0x7a, 0x12, 0x0b, 0xbc, 0xa2, 0x3e, 0x38, 0x53,
            0x2c,
        ];
        let x265_1366x768: &[u8] = &[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78, 0xa0,
            0x02, 0xac, 0x80, 0x30, 0x1d, 0x79, 0x65, 0x66, 0x92, 0x4c, 0xaf, 0x01, 0x68, 0x08, 0x00, 0x00, 0x03, 0x00, 0x08,
            0x00, 0x00, 0x03, 0x00, 0xf0, 0x40,
        ];
        let nvenc_hevc_720: &[u8] = &[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x5d, 0xa0,
            0x02, 0x80, 0x80, 0x2e, 0x1f, 0x13, 0x96, 0x67, 0x4a, 0x42, 0x11, 0x91, 0xbf, 0x50, 0xc0, 0x40, 0x40, 0x00, 0x00,
            0x03, 0x00, 0x40, 0x00, 0x00, 0x07, 0x98, 0x01, 0x77, 0x94, 0x40, 0x00, 0x2d, 0xc6, 0xc0, 0x00, 0x0f, 0x42, 0x40,
            0x40,
        ];
        assert_eq!(h264_sps_size(x264_1080), Some((1920, 1080)));
        assert_eq!(h264_sps_size(nvenc_h264_1080), Some((1920, 1080)));
        assert_eq!(hevc_sps_size(x265_1366x768), Some((1366, 768)));
        assert_eq!(hevc_sps_size(nvenc_hevc_720), Some((1280, 720)));
    }

    #[test]
    fn truncated_sps_is_rejected_not_panicking() {
        let sps = h264_sps(1920, 1080);
        for n in 1..sps.len() - 1 {
            let _ = h264_sps_size(&sps[..n]);
        }
        assert_eq!(h264_sps_size(&sps[..4]), None);
        assert_eq!(hevc_sps_size(&[0x42, 0x01, 0x01]), None);
    }
}
