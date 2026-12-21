//! Minimal FLV demuxer that turns FFmpeg's `-f flv` output into Annex-B access units.
//!
//! Why FLV and not raw `-f h264`? A raw elementary stream has no frame boundaries: you only
//! know a frame ended when the next one starts, which costs one full frame of latency
//! (16.7 ms at 60 fps). FLV carries an explicit size per frame, and FFmpeg's FLV muxer
//! writes each packet immediately (MP4/MKV muxers buffer fragments or clusters).
//!
//! Supports legacy FLV AVC (codec id 7) and "enhanced RTMP" FourCC tags (avc1 / hvc1),
//! which is what FFmpeg >= 6.1 emits for HEVC.

use crate::protocol::Codec;
use std::io::{self, ErrorKind, Read};

const START_CODE: [u8; 4] = [0, 0, 0, 1];

#[derive(Debug)]
pub struct Packet {
    /// Parameter sets (SPS/PPS, plus VPS for HEVC) rather than a picture.
    pub config: bool,
    pub key: bool,
    /// Annex-B bytes.
    pub data: Vec<u8>,
}

pub struct FlvDemuxer<R: Read> {
    r: R,
    header_read: bool,
    nal_len_size: usize,
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg.to_string())
}

impl<R: Read> FlvDemuxer<R> {
    pub fn new(r: R) -> Self {
        Self { r, header_read: false, nal_len_size: 4 }
    }

    fn read_header(&mut self) -> io::Result<()> {
        let mut h = [0u8; 9];
        self.r.read_exact(&mut h)?;
        if &h[0..3] != b"FLV" {
            return Err(bad("encoder output is not FLV"));
        }
        let offset = u32::from_be_bytes(h[5..9].try_into().unwrap()) as u64;
        // skip any extra header bytes, then PreviousTagSize0
        io::copy(&mut self.r.by_ref().take(offset.saturating_sub(9) + 4), &mut io::sink())?;
        self.header_read = true;
        Ok(())
    }

    /// Next video packet, or `None` when the encoder closed its output.
    pub fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        if !self.header_read {
            match self.read_header() {
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
                r => r?,
            }
        }
        loop {
            let mut tag = [0u8; 11];
            match self.r.read_exact(&mut tag) {
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
                r => r?,
            }
            let tag_type = tag[0] & 0x1f;
            let size = u32::from_be_bytes([0, tag[1], tag[2], tag[3]]) as usize;
            let mut data = vec![0u8; size + 4]; // + PreviousTagSize
            match self.r.read_exact(&mut data) {
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
                r => r?,
            }
            data.truncate(size);
            if tag_type == 9 {
                if let Some(p) = self.parse_video(&data)? {
                    return Ok(Some(p));
                }
            }
        }
    }

    fn parse_video(&mut self, d: &[u8]) -> io::Result<Option<Packet>> {
        if d.len() < 5 {
            return Ok(None);
        }
        let b0 = d[0];
        enum Kind {
            Config,
            Frames,
        }
        let (codec, key, kind, body) = if b0 & 0x80 != 0 {
            // Enhanced RTMP: [IsExHeader|FrameType(3)|PacketType(4)] [FourCC]
            let frame_type = (b0 >> 4) & 0x07;
            let codec = match &d[1..5] {
                b"avc1" => Codec::H264,
                b"hvc1" => Codec::Hevc,
                _ => return Ok(None),
            };
            match b0 & 0x0f {
                0 => (codec, frame_type == 1, Kind::Config, &d[5..]),
                1 if d.len() >= 8 => (codec, frame_type == 1, Kind::Frames, &d[8..]), // + 3-byte composition time
                3 => (codec, frame_type == 1, Kind::Frames, &d[5..]),
                _ => return Ok(None),
            }
        } else {
            // Legacy: [FrameType(4)|CodecId(4)] [AVCPacketType] [CompositionTime(3)]
            let codec = match b0 & 0x0f {
                7 => Codec::H264,
                12 => Codec::Hevc,
                _ => return Ok(None),
            };
            let key = (b0 >> 4) == 1;
            match d[1] {
                0 => (codec, key, Kind::Config, &d[5..]),
                1 => (codec, key, Kind::Frames, &d[5..]),
                _ => return Ok(None),
            }
        };
        let data = match kind {
            Kind::Config => {
                let (len_size, nals) = match codec {
                    Codec::H264 => parse_avcc(body)?,
                    Codec::Hevc => parse_hvcc(body)?,
                };
                self.nal_len_size = len_size;
                let mut out = Vec::new();
                for n in nals {
                    out.extend_from_slice(&START_CODE);
                    out.extend_from_slice(n);
                }
                return Ok(Some(Packet { config: true, key: false, data: out }));
            }
            Kind::Frames => length_prefixed_to_annexb(body, self.nal_len_size)?,
        };
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(Packet { config: false, key, data }))
    }
}

struct Cursor<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn u8(&mut self) -> io::Result<u8> {
        let v = *self.d.get(self.pos).ok_or_else(|| bad("truncated config record"))?;
        self.pos += 1;
        Ok(v)
    }
    fn u16(&mut self) -> io::Result<usize> {
        Ok(((self.u8()? as usize) << 8) | self.u8()? as usize)
    }
    fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let s = self.d.get(self.pos..self.pos + n).ok_or_else(|| bad("truncated config record"))?;
        self.pos += n;
        Ok(s)
    }
}

/// AVCDecoderConfigurationRecord (ISO/IEC 14496-15 5.3.3.1)
fn parse_avcc(b: &[u8]) -> io::Result<(usize, Vec<&[u8]>)> {
    let mut c = Cursor { d: b, pos: 4 };
    let len_size = (c.u8()? & 0x03) as usize + 1;
    let mut nals = Vec::new();
    let num_sps = c.u8()? & 0x1f;
    for _ in 0..num_sps {
        let n = c.u16()?;
        nals.push(c.bytes(n)?);
    }
    let num_pps = c.u8()?;
    for _ in 0..num_pps {
        let n = c.u16()?;
        nals.push(c.bytes(n)?);
    }
    Ok((len_size, nals))
}

/// HEVCDecoderConfigurationRecord (ISO/IEC 14496-15 8.3.3.1)
fn parse_hvcc(b: &[u8]) -> io::Result<(usize, Vec<&[u8]>)> {
    let mut c = Cursor { d: b, pos: 21 };
    let len_size = (c.u8()? & 0x03) as usize + 1;
    let arrays = c.u8()?;
    let mut nals = Vec::new();
    for _ in 0..arrays {
        let _nal_type = c.u8()?;
        let count = c.u16()?;
        for _ in 0..count {
            let n = c.u16()?;
            nals.push(c.bytes(n)?);
        }
    }
    Ok((len_size, nals))
}

fn length_prefixed_to_annexb(mut b: &[u8], len_size: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(b.len() + 16);
    while !b.is_empty() {
        if b.len() < len_size {
            return Err(bad("truncated NAL length"));
        }
        let n = b[..len_size].iter().fold(0usize, |acc, &x| (acc << 8) | x as usize);
        b = &b[len_size..];
        if n > b.len() {
            return Err(bad("NAL length past end of frame"));
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&b[..n]);
        b = &b[n..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(body: &[u8]) -> Vec<u8> {
        let mut t = vec![9u8];
        t.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        t.extend_from_slice(&[0; 7]);
        t.extend_from_slice(body);
        t.extend_from_slice(&((body.len() + 11) as u32).to_be_bytes());
        t
    }

    #[test]
    fn legacy_avc_config_and_frame() {
        let mut s = b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        // sequence header: avcC with 1 SPS [0x67,0xAA] and 1 PPS [0x68,0xBB]
        let avcc = [1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 2, 0x67, 0xAA, 1, 0, 2, 0x68, 0xBB];
        let mut cfg = vec![0x17, 0, 0, 0, 0];
        cfg.extend_from_slice(&avcc);
        s.extend(tag(&cfg));
        // keyframe with one 3-byte NAL
        s.extend(tag(&[0x17, 1, 0, 0, 0, 0, 0, 0, 3, 0x65, 1, 2]));
        let mut d = FlvDemuxer::new(s.as_slice());
        let p = d.next_packet().unwrap().unwrap();
        assert!(p.config);
        assert_eq!(p.data, [0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x68, 0xBB]);
        let p = d.next_packet().unwrap().unwrap();
        assert!(p.key && !p.config);
        assert_eq!(p.data, [0, 0, 0, 1, 0x65, 1, 2]);
        assert!(d.next_packet().unwrap().is_none());
    }
}
