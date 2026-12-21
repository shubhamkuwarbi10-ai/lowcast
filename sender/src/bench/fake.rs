//! In-process fake sender for the self test: the real handshake plus synthetic Annex-B
//! H.264 packets at an exact rate, so the sink's measurements can be checked against
//! known truth without FFmpeg, a GPU or a screen.

use crate::nal;
use lowcast::protocol::*;
use std::io::{self, BufReader};
use std::net::TcpStream;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fake {
    /// Config first, IDR every `fps` frames, start codes everywhere.
    Good,
    /// No config packet, no start codes, no keyframes: every format check must fail.
    Broken,
    /// Like Good, but goes silent for `pause` after `after` frames.
    Stall { after: u64, pause: Duration },
}

pub const KEY_BYTES: usize = 20_000;
pub const DELTA_BYTES: usize = 3_000;

/// Bytes of one synthetic access unit as sent (start code + NAL header + filler).
pub fn au_len(key: bool) -> usize {
    if key { 4 + 1 + KEY_BYTES } else { 3 + 1 + DELTA_BYTES }
}

/// Sends until the sink closes the connection or `max` elapses. Returns frames sent.
pub fn send(port: u16, fps: u32, max: Duration, mode: Fake) -> io::Result<u64> {
    let mut s = TcpStream::connect(("127.0.0.1", port))?;
    s.set_nodelay(true)?;
    let hello: Hello = read_json_line(&mut BufReader::new(s.try_clone()?))?;
    let (w, h) = (hello.display.w, hello.display.h);
    let start = Start { proto: PROTO_VERSION, codec: Codec::H264, w, h, fps, sender: "selftest".into(), encoder: "synthetic".into(), audio: None };
    write_json_line(&mut s, &start)?;
    let mut scratch = Vec::new();
    if mode != Fake::Broken {
        let mut cfg = vec![0, 0, 0, 1];
        cfg.extend(nal::h264_sps(w, h));
        cfg.extend([0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80]);
        write_frame(&mut s, FLAG_CONFIG, now_us(), &cfg, &mut scratch)?;
    }
    let t0 = Instant::now();
    let period = Duration::from_secs_f64(1.0 / fps as f64);
    let mut extra = Duration::ZERO;
    for i in 0u64.. {
        if let Fake::Stall { after, pause } = mode {
            if i == after {
                extra = pause;
            }
        }
        let due = t0 + period * i as u32 + extra;
        if due > t0 + max {
            return Ok(i);
        }
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
        let key = i % fps as u64 == 0;
        let mut au = Vec::with_capacity(au_len(key));
        let flags = match (mode, key) {
            (Fake::Broken, _) => {
                au.push(0x41);
                au.resize(DELTA_BYTES + 1, 0xAB);
                0
            }
            (_, true) => {
                au.extend([0, 0, 0, 1, 0x65]);
                au.resize(au_len(true), 0x88);
                FLAG_KEY
            }
            (_, false) => {
                au.extend([0, 0, 1, 0x41]);
                au.resize(au_len(false), 0x9A);
                0
            }
        };
        if write_frame(&mut s, flags, now_us(), &au, &mut scratch).is_err() {
            return Ok(i);
        }
    }
    Ok(0)
}
