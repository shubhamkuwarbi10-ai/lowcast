//! One cast session: connect, negotiate, capture + encode, stream until stopped.
//! Shared by the command-line program and the window app; it reports through events
//! instead of printing.

use crate::capture::{CaptureOpts, Plan};
use crate::protocol::*;
use crate::{plan, share};
use anyhow::{bail, Context, Result};
use std::io::BufReader;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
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
    /// Capture this display (see `displays::list`) instead of `monitor`.
    pub target: Option<crate::displays::CaptureTarget>,
    /// No duplicate frames while the screen is still.
    pub skip_static: bool,
}

impl Settings {
    pub fn capture_opts(&self) -> CaptureOpts {
        CaptureOpts {
            ffmpeg: self.ffmpeg.clone(),
            monitor: self.monitor,
            verbose: self.verbose,
            burst_frames: self.burst_frames,
            target: self.target,
            skip_static: self.skip_static,
        }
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
    stream.set_read_timeout(None)?;
    // Receivers that show the same screen in a stream they can all decode share one
    // capture and encoder (see share.rs).
    let member = share::join(
        share::JoinArgs {
            key: share::SourceKey { capture: s.capture_opts(), encoder: s.encoder.clone(), audio_device: s.audio_device.clone() },
            src,
            plans,
            preferred: preferred.clone(),
            wants_audio: hello.audio && s.audio,
            volume: volume.clone(),
        },
        stream,
    );
    let _leave = Leave(member.clone());

    let mut announced = false;
    let (mut last, mut tick) = ((0u64, 0u64, 0u64, 0u64), Instant::now());
    loop {
        if stop() {
            return Ok(());
        }
        if let Some(e) = member.error() {
            bail!(e);
        }
        if !announced {
            if let Some(st) = member.started() {
                *preferred = Some(st.encoder.clone());
                on(Event::Casting { src, plan: st.plan, encoder: st.encoder.clone() });
                if let Some(a) = &st.audio {
                    on(Event::Audio(a.clone()));
                }
                announced = true;
                tick = Instant::now();
            }
        }
        let dt = tick.elapsed();
        if announced && dt >= Duration::from_secs(1) {
            let now = (
                member.frames.load(Ordering::Relaxed),
                member.video_bytes.load(Ordering::Relaxed),
                member.audio_bytes.load(Ordering::Relaxed),
                member.wait_us.load(Ordering::Relaxed),
            );
            let secs = dt.as_secs_f64();
            on(Event::Stats(Stats {
                fps: (now.0 - last.0) as f64 / secs,
                video_mbps: (now.1 - last.1) as f64 * 8.0 / secs / 1e6,
                audio_mbps: (now.2 - last.2) as f64 * 8.0 / secs / 1e6,
                net_wait_pct: ((now.3 - last.3) as f64 / 1e6 / secs * 100.0).min(100.0),
            }));
            (last, tick) = (now, Instant::now());
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Leaves the hub when the session ends for any reason.
struct Leave(Arc<share::Member>);

impl Drop for Leave {
    fn drop(&mut self) {
        self.0.close();
    }
}
