//! Live checks of shared encoding (needs FFmpeg and a screen; run with
//! `cargo test --test share_live -- --ignored --test-threads=1`).
//!
//! Real cast sessions (the same code the app uses) stream to fake receivers in this
//! process; the asserts are on what the receivers actually got.

use lowcast::engine::{self, Settings};
use lowcast::protocol::*;
use lowcast::{capture, share};
use std::io::BufReader;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct Got {
    start: Option<(Codec, u32, u32, u32, String)>,
    frames: u64,
    keyframes: u64,
    configs: u64,
    /// Largest gap between video frames after the first one.
    max_gap_ms: f64,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Got {
    /// Frame rate from the first frame to the last (start-up time excluded).
    fn fps(&self) -> f64 {
        match (self.first, self.last) {
            (Some(a), Some(b)) if b > a => (self.frames - 1) as f64 / b.duration_since(a).as_secs_f64(),
            _ => 0.0,
        }
    }
}

/// A fake receiver: advertises 1920x1080@60 (H.264 and HEVC), records what arrives.
fn sink(stop: Arc<AtomicBool>) -> (SocketAddr, thread::JoinHandle<Got>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let h = thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let hello = Hello {
            proto: PROTO_VERSION,
            name: "test sink".into(),
            display: DisplayInfo { w: 1920, h: 1080, fps: 60 },
            modes: vec![Mode { codec: Codec::H264, w: 1920, h: 1080, fps: 60 }, Mode { codec: Codec::Hevc, w: 1920, h: 1080, fps: 60 }],
            audio: false,
        };
        write_json_line(&mut s, &hello).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut r = BufReader::new(s);
        let mut got = Got::default();
        let t0 = Instant::now();
        let start: Start = loop {
            match read_json_line(&mut r) {
                Ok(st) => break st,
                Err(_) if t0.elapsed() < Duration::from_secs(15) && !stop.load(Ordering::Relaxed) => continue,
                Err(e) => panic!("no Start: {e}"),
            }
        };
        got.start = Some((start.codec, start.w, start.h, start.fps, start.encoder.clone()));
        let mut buf = Vec::new();
        let mut last: Option<Instant> = None;
        while !stop.load(Ordering::Relaxed) {
            match read_frame(&mut r, &mut buf) {
                Ok((flags, _ts)) => {
                    if flags & FLAG_AUDIO != 0 {
                        continue;
                    }
                    if flags & FLAG_CONFIG != 0 {
                        got.configs += 1;
                        continue;
                    }
                    assert!(buf.starts_with(&[0, 0, 0, 1]) || buf.starts_with(&[0, 0, 1]), "video payload is not Annex-B");
                    got.frames += 1;
                    if flags & FLAG_KEY != 0 {
                        got.keyframes += 1;
                    }
                    let now = Instant::now();
                    if let Some(l) = last {
                        got.max_gap_ms = got.max_gap_ms.max(now.duration_since(l).as_secs_f64() * 1000.0);
                    }
                    last = Some(now);
                    got.first.get_or_insert(now);
                    got.last = Some(now);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(_) => break,
            }
        }
        got
    });
    (addr, h)
}

fn settings(codec: Codec) -> Settings {
    Settings {
        ffmpeg: lowcast::find_tool("ffmpeg").expect("FFmpeg not found").to_string_lossy().into_owned(),
        monitor: 0,
        fps: Some(30),
        kbps: None,
        codec: Some(codec),
        max_size: None,
        upscale: false,
        encoder: None,
        audio: false,
        audio_device: None,
        burst_frames: 8,
        verbose: false,
        target: None,
        skip_static: false,
    }
}

/// Cast to `addr` in a thread until `stop`.
fn cast(s: Settings, src: (u32, u32), addr: SocketAddr, stop: Arc<AtomicBool>) -> thread::JoinHandle<anyhow::Result<()>> {
    thread::spawn(move || {
        let vol = Arc::new(AtomicU32::new(100));
        let mut preferred = None;
        engine::session(&s, src, &[addr], &mut preferred, &vol, &mut || stop.load(Ordering::Relaxed), &mut |_| {})
    })
}

#[test]
#[ignore]
fn two_receivers_share_one_encoder_and_a_late_join_causes_no_gap() {
    let s = settings(Codec::H264);
    let src = capture::probe_source_size(&s.capture_opts()).unwrap();
    let stop_cast = Arc::new(AtomicBool::new(false));
    let stop_sinks = Arc::new(AtomicBool::new(false));

    let (a_addr, a_sink) = sink(stop_sinks.clone());
    let a = cast(s.clone(), src, a_addr, stop_cast.clone());
    thread::sleep(Duration::from_secs(3));
    assert_eq!(share::hub_count(), 1, "one receiver: one encoder");

    let (b_addr, b_sink) = sink(stop_sinks.clone());
    let b = cast(s.clone(), src, b_addr, stop_cast.clone());
    thread::sleep(Duration::from_secs(4));
    let hubs_with_two = share::hub_count();

    stop_cast.store(true, Ordering::Relaxed);
    a.join().unwrap().unwrap();
    b.join().unwrap().unwrap();
    stop_sinks.store(true, Ordering::Relaxed);
    let (ga, gb) = (a_sink.join().unwrap(), b_sink.join().unwrap());
    println!("A: {ga:?}\nB: {gb:?}");

    assert_eq!(hubs_with_two, 1, "two receivers of the same stream must share one encoder");
    assert_eq!(ga.start.as_ref().map(|s| (s.0, s.1, s.2, s.3)), gb.start.as_ref().map(|s| (s.0, s.1, s.2, s.3)), "same stream for both");
    assert!(gb.keyframes >= 1 && gb.configs >= 1, "the late receiver needs parameter sets and a keyframe");
    // ~30 fps for ~4 s, allowing for start-up and a static screen being re-sent at the
    // set rate by ddagrab (dup frames on).
    assert!(gb.frames >= 80, "late receiver got only {} frames", gb.frames);
    assert!(ga.frames >= 150, "first receiver got only {} frames", ga.frames);
    println!("fps A {:.1}, B {:.1}", ga.fps(), gb.fps());
    assert!(ga.fps() >= 24.0 && gb.fps() >= 24.0, "shared stream must run near 30 fps (A {:.1}, B {:.1})", ga.fps(), gb.fps());
    assert!(ga.max_gap_ms < 400.0, "first receiver froze for {:.0} ms when the second joined", ga.max_gap_ms);
    assert!(ga.configs >= 2, "first receiver should have switched to the new stream (configs {})", ga.configs);

    // Everything is cleaned up: no encoder left running.
    let t = Instant::now();
    while share::hub_count() > 0 && t.elapsed() < Duration::from_secs(3) {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(share::hub_count(), 0, "encoder still running after both casts stopped");
}

#[test]
#[ignore]
fn receivers_needing_different_streams_get_their_own_encoders() {
    let src = capture::probe_source_size(&settings(Codec::H264).capture_opts()).unwrap();
    let stop_cast = Arc::new(AtomicBool::new(false));
    let stop_sinks = Arc::new(AtomicBool::new(false));
    let (a_addr, a_sink) = sink(stop_sinks.clone());
    let (b_addr, b_sink) = sink(stop_sinks.clone());
    let a = cast(settings(Codec::H264), src, a_addr, stop_cast.clone());
    let b = cast(settings(Codec::Hevc), src, b_addr, stop_cast.clone());
    thread::sleep(Duration::from_secs(6));
    let hubs = share::hub_count();
    stop_cast.store(true, Ordering::Relaxed);
    a.join().unwrap().unwrap();
    b.join().unwrap().unwrap();
    stop_sinks.store(true, Ordering::Relaxed);
    let (ga, gb) = (a_sink.join().unwrap(), b_sink.join().unwrap());
    println!("A: {ga:?}\nB: {gb:?}");
    assert_eq!(hubs, 2, "H.264 and HEVC receivers cannot share");
    assert_eq!(ga.start.as_ref().unwrap().0, Codec::H264);
    assert_eq!(gb.start.as_ref().unwrap().0, Codec::Hevc);
    println!("fps A {:.1}, B {:.1}", ga.fps(), gb.fps());
    assert!(ga.fps() >= 24.0 && gb.fps() >= 24.0, "both streams must run near 30 fps (A {:.1}, B {:.1})", ga.fps(), gb.fps());
}
