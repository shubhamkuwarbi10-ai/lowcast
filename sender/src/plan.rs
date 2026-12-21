//! Picks the encoded resolution, frame rate, codec and bitrate for a receiver.
//!
//! Rules:
//! * Keep the PC's aspect ratio; fit it inside the receiver's panel (letterbox, never stretch).
//! * By default never upscale: a 1080p desktop on a 4K TV is sent at 1080p and the TV
//!   scales it, which costs nothing extra on the wire. With `upscale`, the PC scales up to
//!   fill the panel instead: more bits for no new detail, but the PC's bicubic scaler can
//!   look sharper than a phone's or TV's simple bilinear one.
//! * Only use sizes/rates the receiver's hardware decoder reported it can handle.
//!   Many TV chips decode 4K60 HEVC but only 4K30 H.264, so HEVC is the fallback.

use crate::capture::Plan;
use crate::protocol::{Codec, Hello};

fn even(x: f64) -> u32 {
    ((x / 2.0).floor() as u32 * 2).max(2)
}

/// Fit (w, h) inside (bw, bh) keeping aspect ratio, without upscaling.
pub fn fit(w: u32, h: u32, bw: u32, bh: u32) -> (u32, u32) {
    if w <= bw && h <= bh {
        return (w & !1, h & !1);
    }
    let s = (bw as f64 / w as f64).min(bh as f64 / h as f64);
    (even(w as f64 * s), even(h as f64 * s))
}

/// Scale (w, h) to fill (bw, bh) keeping aspect ratio, up or down.
pub fn fill(w: u32, h: u32, bw: u32, bh: u32) -> (u32, u32) {
    let s = (bw as f64 / w as f64).min(bh as f64 / h as f64);
    (even(w as f64 * s), even(h as f64 * s))
}

pub fn auto_kbps(codec: Codec, w: u32, h: u32, fps: u32) -> u32 {
    // bits per pixel tuned for screen content at low latency; HEVC needs ~1/3 less.
    let bpp = if codec == Codec::H264 { 0.12 } else { 0.08 };
    ((w as f64 * h as f64 * fps as f64 * bpp / 1000.0) as u32).clamp(3_000, 50_000)
}

pub struct Prefs {
    pub fps: Option<u32>,
    pub kbps: Option<u32>,
    pub codec: Option<Codec>,
    pub max_size: Option<(u32, u32)>,
    /// Scale small screens up to the receiver's resolution.
    pub upscale: bool,
}

/// Plans in order of preference (best quality first, H.264 first on ties).
pub fn choose(hello: &Hello, src: (u32, u32), prefs: &Prefs) -> Vec<Plan> {
    let d = &hello.display;
    let (mut bw, mut bh) = (d.w.max(d.h).max(2), d.w.min(d.h).max(2)); // receivers run landscape
    if let Some((mw, mh)) = prefs.max_size {
        bw = bw.min(mw);
        bh = bh.min(mh);
    }
    let panel_fps = if d.fps == 0 { 60 } else { d.fps };
    let want_fps = prefs.fps.unwrap_or(panel_fps).clamp(1, 240);
    let (tw, th) = if prefs.upscale { fill(src.0, src.1, bw, bh) } else { fit(src.0, src.1, bw, bh) };
    let codecs: Vec<Codec> = match prefs.codec {
        Some(c) => vec![c],
        None => vec![Codec::H264, Codec::Hevc],
    };

    // Rank: reaching the wanted frame rate first (smooth motion and low latency matter
    // more than pixels for casting), then pixels per second.
    let rank = |w: u32, h: u32, fps: u32| (fps >= want_fps, w as u64 * h as u64 * fps as u64);
    let mut scored: Vec<((bool, u64), Plan)> = Vec::new();
    for codec in codecs {
        let modes: Vec<_> = hello.modes.iter().filter(|m| m.codec == codec).collect();
        let (w, h, fps) = if hello.modes.is_empty() {
            (tw, th, want_fps) // receiver did not report limits; trust the panel size
        } else if modes.is_empty() {
            continue; // receiver cannot decode this codec
        } else {
            // best (size x rate) this decoder supports for our target
            modes
                .iter()
                .map(|m| {
                    let (w, h) = fit(tw, th, m.w, m.h);
                    (w, h, want_fps.min(m.fps))
                })
                .max_by_key(|&(w, h, f)| rank(w, h, f))
                .unwrap()
        };
        let kbps = prefs.kbps.unwrap_or_else(|| auto_kbps(codec, w, h, fps));
        scored.push((rank(w, h, fps), Plan { codec, w, h, fps, kbps }));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0)); // stable: keeps H.264 ahead on ties
    scored.into_iter().map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{DisplayInfo, Mode};

    fn hello(w: u32, h: u32, fps: u32, modes: Vec<Mode>) -> Hello {
        Hello { proto: 1, name: "tv".into(), display: DisplayInfo { w, h, fps }, modes, audio: false }
    }
    fn none() -> Prefs {
        Prefs { fps: None, kbps: None, codec: None, max_size: None, upscale: false }
    }

    #[test]
    fn fits_without_upscaling() {
        assert_eq!(fit(1920, 1080, 3840, 2160), (1920, 1080));
        assert_eq!(fit(2560, 1600, 1920, 1080), (1728, 1080)); // 16:10 into 16:9 -> pillarbox
        assert_eq!(fit(3840, 2160, 1280, 720), (1280, 720));
    }

    #[test]
    fn upscales_to_the_panel_within_decoder_limits() {
        let up = Prefs { upscale: true, ..none() };
        let p = choose(&hello(3840, 2160, 60, vec![]), (1920, 1080), &up);
        assert_eq!((p[0].w, p[0].h), (3840, 2160));
        // 16:10 laptop on a 16:9 4K TV: as large as fits, aspect kept.
        let p = choose(&hello(3840, 2160, 60, vec![]), (1920, 1200), &up);
        assert_eq!((p[0].w, p[0].h), (3456, 2160));
        // Decoder does 4K only at 30 fps: the chosen 60 fps wins over pixels.
        let modes = vec![
            Mode { codec: Codec::H264, w: 3840, h: 2160, fps: 30 },
            Mode { codec: Codec::H264, w: 1920, h: 1080, fps: 60 },
        ];
        let p = choose(&hello(3840, 2160, 60, modes), (1280, 720), &Prefs { fps: Some(60), ..up });
        assert_eq!((p[0].w, p[0].h, p[0].fps), (1920, 1080, 60));
    }

    #[test]
    fn portrait_phone_reported_as_landscape() {
        let p = choose(&hello(1080, 2400, 120, vec![]), (1920, 1080), &none());
        assert_eq!((p[0].w, p[0].h, p[0].fps), (1920, 1080, 120));
    }

    #[test]
    fn falls_back_to_hevc_for_4k60() {
        let modes = vec![
            Mode { codec: Codec::H264, w: 3840, h: 2160, fps: 30 },
            Mode { codec: Codec::H264, w: 1920, h: 1080, fps: 60 },
            Mode { codec: Codec::Hevc, w: 3840, h: 2160, fps: 60 },
        ];
        let p = choose(&hello(3840, 2160, 60, modes), (3840, 2160), &none());
        assert_eq!((p[0].codec, p[0].w, p[0].fps), (Codec::Hevc, 3840, 60));
        assert_eq!(p[1].codec, Codec::H264);
    }

    #[test]
    fn prefers_h264_when_it_is_enough() {
        let modes = vec![
            Mode { codec: Codec::H264, w: 1920, h: 1080, fps: 60 },
            Mode { codec: Codec::Hevc, w: 1920, h: 1080, fps: 60 },
        ];
        let p = choose(&hello(1920, 1080, 60, modes), (2560, 1440), &none());
        assert_eq!((p[0].codec, p[0].w, p[0].h), (Codec::H264, 1920, 1080));
    }
}
