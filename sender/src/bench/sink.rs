//! A fake receiver ("sink"): speaks the real handshake, records every packet with its
//! arrival time, and afterwards turns the recording into measurements and hard checks.

use crate::nal;
use crate::stats::{self, Summary};
use lowcast::protocol::*;
use serde::Serialize;
use std::io::{self, BufReader};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct SinkCfg {
    pub index: usize,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    /// Measurement window, counted from the first video frame.
    pub measure: Duration,
    pub connect_timeout: Duration,
    pub start_timeout: Duration,
    pub first_frame_timeout: Duration,
}

impl SinkCfg {
    pub fn hello(&self) -> Hello {
        Hello {
            proto: PROTO_VERSION,
            name: format!("bench-sink-{}", self.index),
            display: DisplayInfo { w: self.w, h: self.h, fps: self.fps },
            modes: vec![
                Mode { codec: Codec::H264, w: self.w, h: self.h, fps: self.fps },
                Mode { codec: Codec::Hevc, w: self.w, h: self.h, fps: self.fps },
            ],
            audio: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FrameRec {
    /// Seconds since the connection was accepted (monotonic clock).
    pub t: f64,
    /// Arrival wall clock minus the sender's timestamp, microseconds.
    pub lat_us: i64,
    pub len: usize,
    pub flags: u8,
    pub irap: bool,
    pub annexb: bool,
}

#[derive(Clone, Debug)]
pub struct ConfigRec {
    pub annexb: bool,
    pub types: Vec<u8>,
    pub sps: Option<(u32, u32)>,
}

#[derive(Clone, Debug, Default)]
pub struct Raw {
    pub port: u16,
    pub connected_after: Option<f64>,
    /// Seconds from connection to Start.
    pub start_after: Option<f64>,
    pub start: Option<Start>,
    pub first_packet_flags: Option<u8>,
    pub configs: Vec<ConfigRec>,
    pub frames: Vec<FrameRec>,
    pub audio_packets: u64,
    /// Video payloads seen before any config packet.
    pub frames_before_config: u64,
    /// Seconds since connection when the window started (first video frame).
    pub window_start: Option<f64>,
    pub window_complete: bool,
    pub end: String,
}

/// Shared with the orchestrator, which starts load sampling once every sink streams.
#[derive(Default)]
pub struct Live {
    pub streaming: AtomicBool,
    pub done: AtomicBool,
}

pub fn spawn(cfg: SinkCfg) -> io::Result<(u16, Arc<Live>, JoinHandle<Raw>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let live = Arc::new(Live::default());
    let l2 = live.clone();
    let h = std::thread::Builder::new().name(format!("sink{}", cfg.index)).spawn(move || {
        let mut raw = Raw { port, ..Default::default() };
        if let Err(e) = serve(&listener, &cfg, &l2, &mut raw) {
            if raw.end.is_empty() {
                raw.end = e.to_string();
            }
        }
        l2.done.store(true, Ordering::Relaxed);
        raw
    })?;
    Ok((port, live, h))
}

fn accept(listener: &TcpListener, timeout: Duration) -> io::Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false)?;
                return Ok(s);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, format!("no sender connected within {} s", timeout.as_secs())));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

fn serve(listener: &TcpListener, cfg: &SinkCfg, live: &Live, raw: &mut Raw) -> io::Result<()> {
    let t_listen = Instant::now();
    let stream = accept(listener, cfg.connect_timeout)?;
    let t0 = Instant::now();
    raw.connected_after = Some(t_listen.elapsed().as_secs_f64());
    stream.set_nodelay(true)?;
    let mut w = stream.try_clone()?;
    write_json_line(&mut w, &cfg.hello())?;
    stream.set_read_timeout(Some(cfg.start_timeout))?;
    let mut r = BufReader::with_capacity(1 << 20, stream.try_clone()?);
    let start: Start = read_json_line(&mut r).map_err(|e| {
        raw.end = format!("no Start: {e}");
        e
    })?;
    raw.start_after = Some(t0.elapsed().as_secs_f64());
    let codec = start.codec;
    raw.start = Some(start);
    stream.set_read_timeout(Some(cfg.first_frame_timeout))?;
    let mut buf = Vec::new();
    let result = loop {
        let (flags, ts) = match read_frame(&mut r, &mut buf) {
            Ok(v) => v,
            Err(e) => break Err(e),
        };
        let lat_us = now_us() as i64 - ts as i64;
        let t = t0.elapsed().as_secs_f64();
        if raw.first_packet_flags.is_none() {
            raw.first_packet_flags = Some(flags);
        }
        if flags & FLAG_AUDIO != 0 {
            raw.audio_packets += 1;
            continue;
        }
        if flags & FLAG_CONFIG != 0 {
            raw.configs.push(ConfigRec { annexb: nal::has_start_code(&buf), types: nal::types(codec, &buf), sps: nal::sps_size(codec, &buf) });
            continue;
        }
        if raw.configs.is_empty() {
            raw.frames_before_config += 1;
        }
        let ws = *raw.window_start.get_or_insert_with(|| {
            live.streaming.store(true, Ordering::Relaxed);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            t
        });
        if t - ws >= cfg.measure.as_secs_f64() {
            raw.window_complete = true;
            break Ok(());
        }
        let irap = nal::types(codec, &buf).into_iter().any(|ty| nal::is_irap(codec, ty));
        raw.frames.push(FrameRec { t, lat_us, len: buf.len(), flags, irap, annexb: nal::has_start_code(&buf) });
    };
    raw.end = match &result {
        Ok(()) => "window complete".into(),
        Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
            if raw.window_start.is_some() { "no data for 5 s".into() } else { format!("no video within {} s of Start", cfg.first_frame_timeout.as_secs()) }
        }
        Err(e) => format!("connection ended: {e}"),
    };
    // Closing tells a `--once` sender to stop.
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

#[derive(Serialize, Clone, Debug)]
pub struct Check {
    pub name: &'static str,
    pub pass: bool,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct CheckOpts {
    pub codec: Option<Codec>,
    pub expect_motion: bool,
    pub min_fps_ratio: f64,
    pub max_gap_ms: f64,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct SinkResult {
    pub index: usize,
    pub port: u16,
    pub monitor: Option<u32>,
    pub codec: Option<&'static str>,
    pub size: Option<(u32, u32)>,
    pub start_fps: Option<u32>,
    pub encoder: Option<String>,
    pub sps_size: Option<(u32, u32)>,
    pub connect_s: Option<f64>,
    pub start_ms: Option<f64>,
    pub first_frame_ms: Option<f64>,
    pub frames: usize,
    pub window_s: f64,
    pub fps: f64,
    pub fps_ratio: f64,
    pub mbps: f64,
    pub keyframes: usize,
    pub irap_frames: usize,
    /// Frames flagged key without an IDR/IRAP NAL, or the reverse.
    pub key_flag_mismatch: usize,
    pub configs: usize,
    pub max_gap_ms: f64,
    pub latency_ms: Option<Summary>,
    pub frame_kb: Option<Summary>,
    pub key_kb_mean: Option<f64>,
    pub end: String,
    pub checks: Vec<Check>,
    pub passed: bool,
}

pub fn analyze(raw: &Raw, cfg: &SinkCfg, o: &CheckOpts) -> SinkResult {
    let mut c: Vec<Check> = Vec::new();
    macro_rules! add {
        ($n:expr, $p:expr, $d:expr $(,)?) => {
            c.push(Check { name: $n, pass: $p, detail: $d })
        };
    }
    let mut r = SinkResult { index: cfg.index, port: raw.port, end: raw.end.clone(), configs: raw.configs.len(), ..Default::default() };
    r.connect_s = raw.connected_after;
    r.start_ms = raw.start_after.map(|s| s * 1e3);

    add!(
        "connected",
        raw.connected_after.is_some(),
        raw.connected_after.map_or_else(|| raw.end.clone(), |s| format!("sender connected after {s:.2} s")),
    );
    let start_limit = cfg.start_timeout.as_secs_f64();
    add!(
        "start_within_10s",
        raw.start_after.is_some_and(|s| s <= start_limit),
        raw.start_after.map_or_else(|| format!("no Start ({})", raw.end), |s| format!("Start {:.0} ms after Hello", s * 1e3)),
    );
    let Some(st) = &raw.start else {
        r.checks = c;
        r.passed = false;
        return r;
    };
    r.codec = Some(st.codec.as_str());
    r.size = Some((st.w, st.h));
    r.start_fps = Some(st.fps);
    r.encoder = Some(st.encoder.clone());
    {
        let mut bad = Vec::new();
        if st.proto != PROTO_VERSION {
            bad.push(format!("proto {} != {PROTO_VERSION}", st.proto));
        }
        if o.codec.is_some_and(|want| want != st.codec) {
            bad.push(format!("codec {} but {} was requested", st.codec.as_str(), o.codec.unwrap().as_str()));
        }
        if !cfg.hello().modes.iter().any(|m| m.codec == st.codec) {
            bad.push("codec not offered".into());
        }
        if st.w == 0 || st.h == 0 || st.w > cfg.w || st.h > cfg.h {
            bad.push(format!("size {}x{} outside 1..={}x{}", st.w, st.h, cfg.w, cfg.h));
        }
        if st.fps == 0 || st.fps > cfg.fps {
            bad.push(format!("fps {} outside 1..={}", st.fps, cfg.fps));
        }
        if st.audio.is_some() {
            bad.push("audio announced although Hello said audio=false".into());
        }
        let ok = bad.is_empty();
        add!(
            "start_matches_hello",
            ok,
            if ok { format!("{} {}x{} @ {} via {}", st.codec.as_str(), st.w, st.h, st.fps, st.encoder) } else { bad.join("; ") },
        );
    }

    let first_cfg = raw.configs.first();
    {
        let first_is_cfg = raw.first_packet_flags.is_some_and(|f| f & FLAG_CONFIG != 0);
        let missing = first_cfg.map(|cf| nal::missing_param_sets(st.codec, &cf.types)).unwrap_or_default();
        let ok = first_is_cfg && first_cfg.is_some() && missing.is_empty() && raw.frames_before_config == 0;
        let detail = match (raw.first_packet_flags, first_cfg) {
            (None, _) => "no packets".to_string(),
            _ if !first_is_cfg => format!("first packet flags 0x{:02x}, not CONFIG", raw.first_packet_flags.unwrap()),
            (_, Some(cf)) if !missing.is_empty() => format!("config NAL types {:?}, missing {}", cf.types, missing.join("+")),
            (_, Some(cf)) => format!("config NAL types {:?}", cf.types),
            _ => "no config".into(),
        };
        add!("first_packet_config", ok, detail);
        let later_bad = raw.configs.iter().skip(1).filter(|cf| !nal::missing_param_sets(st.codec, &cf.types).is_empty()).count();
        if later_bad > 0 {
            add!("later_configs_complete", false, format!("{later_bad} later config packets lack parameter sets"));
        }
    }
    r.sps_size = first_cfg.and_then(|cf| cf.sps);
    match r.sps_size {
        Some(s) => add!("sps_size_matches_start", s == (st.w, st.h), format!("SPS {}x{}, Start {}x{}", s.0, s.1, st.w, st.h)),
        None if first_cfg.is_some() => add!("sps_size_matches_start", true, "SPS not parsed (check skipped)".into()),
        None => {}
    }

    let bad_ac = raw.frames.iter().filter(|f| !f.annexb).count() + raw.configs.iter().filter(|cf| !cf.annexb).count();
    add!(
        "annexb_start_codes",
        bad_ac == 0 && !(raw.frames.is_empty() && raw.configs.is_empty()),
        format!("{bad_ac} of {} payloads lack a start code", raw.frames.len() + raw.configs.len()),
    );

    r.frames = raw.frames.len();
    r.keyframes = raw.frames.iter().filter(|f| f.flags & FLAG_KEY != 0).count();
    r.irap_frames = raw.frames.iter().filter(|f| f.irap).count();
    r.key_flag_mismatch = raw.frames.iter().filter(|f| (f.flags & FLAG_KEY != 0) != f.irap).count();
    {
        let first_irap = raw.frames.first().is_some_and(|f| f.irap);
        add!(
            "keyframe",
            first_irap && r.keyframes > 0,
            format!(
                "first frame {}; {} flagged key, {} with IDR/IRAP NAL",
                if first_irap { "is IDR/IRAP" } else { "is NOT decodable on its own" },
                r.keyframes,
                r.irap_frames
            ),
        );
    }

    let measure = cfg.measure.as_secs_f64();
    let ws = raw.window_start.unwrap_or(0.0);
    r.first_frame_ms = raw.window_start.zip(raw.start_after).map(|(w, s)| (w - s) * 1e3);
    r.window_s = if raw.window_complete { measure } else { raw.frames.last().map_or(0.0, |f| f.t - ws) };
    add!(
        "full_window",
        raw.window_complete,
        if raw.window_complete { format!("streamed {measure:.1} s") } else { format!("stopped after {:.1} s: {}", r.window_s, raw.end) },
    );
    if r.window_s > 0.0 {
        r.fps = r.frames as f64 / r.window_s;
        r.mbps = raw.frames.iter().map(|f| f.len).sum::<usize>() as f64 * 8.0 / r.window_s / 1e6;
    }
    r.fps_ratio = r.fps / cfg.fps as f64;
    let mut gap: f64 = raw.frames.windows(2).map(|w| w[1].t - w[0].t).fold(0.0, f64::max);
    if let Some(last) = raw.frames.last() {
        let end = if raw.window_complete { ws + measure } else { last.t };
        gap = gap.max(end - last.t);
    }
    r.max_gap_ms = gap * 1e3;
    add!("no_stall", !raw.frames.is_empty() && r.max_gap_ms <= o.max_gap_ms, format!("longest gap {:.0} ms (limit {:.0})", r.max_gap_ms, o.max_gap_ms));
    if o.expect_motion {
        add!(
            "fps",
            r.fps_ratio >= o.min_fps_ratio,
            format!("{:.1} fps = {:.0} % of {} (need {:.0} %)", r.fps, r.fps_ratio * 100.0, cfg.fps, o.min_fps_ratio * 100.0),
        );
    }

    r.latency_ms = stats::summarize(raw.frames.iter().map(|f| f.lat_us as f64 / 1e3).collect());
    r.frame_kb = stats::summarize(raw.frames.iter().map(|f| f.len as f64 / 1024.0).collect());
    let keys: Vec<f64> = raw.frames.iter().filter(|f| f.irap).map(|f| f.len as f64 / 1024.0).collect();
    r.key_kb_mean = (!keys.is_empty()).then(|| keys.iter().sum::<f64>() / keys.len() as f64);
    r.passed = c.iter().all(|k| k.pass);
    r.checks = c;
    r
}
