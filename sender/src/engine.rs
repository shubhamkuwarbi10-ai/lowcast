//! One cast session: connect, negotiate, capture + encode, stream until stopped.
//! Shared by the command-line program and the window app; it reports through events
//! instead of printing.

use crate::capture::{self, CaptureOpts, Plan};
use crate::protocol::*;
use crate::{audio, flv, plan};
use anyhow::{anyhow, bail, Context, Result};
use std::io::BufReader;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub ffmpeg: String,
    pub monitor: u32,
    /// None = the receiver's refresh rate.
    pub fps: Option<u32>,
    /// None = chosen from resolution and frame rate.
    pub kbps: Option<u32>,
    pub codec: Option<Codec>,
    pub max_size: Option<(u32, u32)>,
    pub upscale: bool,
    /// Only encoders whose name or label contains this.
    pub encoder: Option<String>,
    pub audio: bool,
    pub audio_device: Option<String>,
    pub burst_frames: u32,
    pub verbose: bool,
}

impl Settings {
    pub fn capture_opts(&self) -> CaptureOpts {
        CaptureOpts { ffmpeg: self.ffmpeg.clone(), monitor: self.monitor, verbose: self.verbose, burst_frames: self.burst_frames }
    }
}

/// Once a second while casting.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub fps: f64,
    pub video_mbps: f64,
    pub audio_mbps: f64,
    /// Share of time spent waiting for the network to take data, 0-100. Near 0 on a
    /// healthy link; high values mean the link is slower than the stream (frames get
    /// delayed, then dropped by the encoder): lower the bitrate or move closer.
    pub net_wait_pct: f64,
}

#[derive(Clone, Debug)]
pub enum Event {
    Connected { addr: SocketAddr, display: DisplayInfo },
    Casting { src: (u32, u32), plan: Plan, encoder: String },
    Audio(std::result::Result<String, String>),
    Stats(Stats),
}

pub fn connect(addrs: &[SocketAddr]) -> Result<(TcpStream, SocketAddr)> {
    let mut errors = Vec::new();
    for a in addrs {
        match TcpStream::connect_timeout(a, Duration::from_secs(2)) {
            Ok(s) => return Ok((s, *a)),
            Err(e) => errors.push(format!("{a}: {e}")),
        }
    }
    bail!("cannot connect ({})", errors.join("; "))
}

/// Cast until `stop()` returns true (checked every frame) or the connection fails.
/// `preferred` remembers the encoder that worked so reconnects start instantly.
/// `volume` (0-100) can change while casting; it scales the sound before it is sent.
pub fn session(
    s: &Settings,
    src: (u32, u32),
    addrs: &[SocketAddr],
    preferred: &mut Option<String>,
    volume: &Arc<AtomicU32>,
    stop: &mut dyn FnMut() -> bool,
    on: &mut dyn FnMut(Event),
) -> Result<()> {
    let opts = s.capture_opts();
    let (stream, addr) = connect(addrs)?;
    stream.set_nodelay(true)?;
    // A small send buffer keeps congestion from silently queueing seconds of video:
    // FFmpeg blocks instead, so frames are skipped rather than delayed.
    let _ = socket2::SockRef::from(&stream).set_send_buffer_size(512 * 1024);
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let hello: Hello = read_json_line(&mut BufReader::new(stream.try_clone()?)).context("receiver did not send its capabilities")?;
    if hello.proto != PROTO_VERSION {
        bail!("receiver speaks protocol v{}, this sender v{PROTO_VERSION}; update both", hello.proto);
    }
    on(Event::Connected { addr, display: hello.display.clone() });

    let prefs = plan::Prefs { fps: s.fps, kbps: s.kbps, codec: s.codec, max_size: s.max_size, upscale: s.upscale };
    let plans = plan::choose(&hello, src, &prefs);
    if plans.is_empty() {
        bail!("the receiver reports no hardware decoder for the requested codec");
    }
    let cands = capture::candidates(&opts, &plans, src, s.encoder.as_deref(), preferred.as_deref());
    if cands.is_empty() {
        bail!("no encoder matches \"{}\"", s.encoder.clone().unwrap_or_default());
    }
    let (mut pipe, first) = capture::start_first_working(&opts, &cands)?;
    let c = pipe.candidate.clone();
    *preferred = Some(c.label.clone());
    on(Event::Casting { src, plan: c.plan, encoder: c.label.clone() });

    // Audio only if the receiver asked for it (older receivers do not know the packet type).
    let audio = if hello.audio && s.audio {
        match audio::start(&s.ffmpeg, s.audio_device.as_deref()) {
            Ok(cap) => {
                on(Event::Audio(Ok(format!("{} ({} Hz, {} ch, uncompressed)", cap.source, cap.info.rate, cap.info.channels))));
                Some(cap)
            }
            Err(e) => {
                on(Event::Audio(Err(format!("{e:#}"))));
                None
            }
        }
    } else {
        None
    };

    let mut w = stream;
    let p = c.plan;
    write_json_line(
        &mut w,
        &Start {
            proto: PROTO_VERSION,
            codec: p.codec,
            w: p.w,
            h: p.h,
            fps: p.fps,
            sender: crate::hostname(),
            encoder: c.label.clone(),
            audio: audio.as_ref().map(|c| c.info.clone()),
        },
    )?;
    let mut scratch = Vec::with_capacity(1 << 20);
    let mut send = |w: &mut TcpStream, pkt: &flv::Packet| -> std::io::Result<()> {
        let flags = if pkt.config { FLAG_CONFIG } else { 0 } | if pkt.key { FLAG_KEY } else { 0 };
        write_frame(w, flags, now_us(), &pkt.data, &mut scratch)
    };
    for pkt in &first {
        send(&mut w, pkt)?;
    }

    // From here video and audio share the socket; the mutex keeps each frame's bytes together.
    let w = Arc::new(Mutex::new(w));
    let audio_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let _audio_keep_alive = audio.map(|cap| {
        let w = w.clone();
        let rx = cap.rx;
        let counter = audio_bytes.clone();
        let volume = volume.clone();
        std::thread::spawn(move || {
            let mut scratch = Vec::new();
            // Ends when the capture is dropped (session over) or the socket fails.
            for mut chunk in rx {
                audio::apply_volume(&mut chunk.pcm, volume.load(Ordering::Relaxed));
                let mut s = w.lock().unwrap();
                if write_frame(&mut *s, FLAG_AUDIO, chunk.ts_us, &chunk.pcm, &mut scratch).is_err() {
                    break;
                }
                counter.fetch_add(chunk.pcm.len() as u64, Ordering::Relaxed);
            }
        });
        cap.keep_alive
    });

    let (mut frames, mut bytes, mut waited, mut tick) = (0u64, 0u64, Duration::ZERO, Instant::now());
    loop {
        if stop() {
            return Ok(());
        }
        let pkt = pipe
            .demux
            .next_packet()?
            .ok_or_else(|| anyhow!("encoder stopped: {}", pipe.last_errors()))?;
        let t0 = Instant::now();
        send(&mut *w.lock().unwrap(), &pkt).context("receiver closed the connection")?;
        waited += t0.elapsed();
        frames += !pkt.config as u64;
        bytes += pkt.data.len() as u64;
        let dt = tick.elapsed();
        if dt >= Duration::from_secs(1) {
            let secs = dt.as_secs_f64();
            let ab = audio_bytes.swap(0, Ordering::Relaxed);
            on(Event::Stats(Stats {
                fps: frames as f64 / secs,
                video_mbps: bytes as f64 * 8.0 / secs / 1e6,
                audio_mbps: ab as f64 * 8.0 / secs / 1e6,
                net_wait_pct: (waited.as_secs_f64() / secs * 100.0).min(100.0),
            }));
            (frames, bytes, waited, tick) = (0, 0, Duration::ZERO, Instant::now());
        }
    }
}
