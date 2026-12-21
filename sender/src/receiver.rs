//! Desktop receiver: lets you test the whole pipeline (discovery, handshake, encoder,
//! wire format) without a phone, or cast PC-to-PC. Plays with ffplay or saves to a file.

use crate::protocol::*;
use crate::{discovery, link, netinfo};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use anyhow::{Context, Result};
use std::fs::File;
use std::io::{BufReader, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::process::{Command, Stdio};
use std::time::Instant;

pub struct RecvArgs {
    pub name: String,
    pub port: u16,
    pub size: (u32, u32),
    pub fps: u32,
    pub output: Option<String>,
    pub audio_output: Option<String>,
    pub audio: bool,
    pub ffplay: String,
    pub max_frames: Option<u64>,
}

/// LAN address shown for manual connection. Connecting a UDP socket sends no packets.
pub fn lan_ip() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").map(|_| s)) // TEST-NET-1, never routed
        .and_then(|s| s.local_addr())
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "this-pc".into())
}

pub fn run(a: RecvArgs) -> Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", a.port))
        .or_else(|_| TcpListener::bind(("0.0.0.0", 0)))
        .context("cannot open a TCP port")?;
    let port = listener.local_addr()?.port();
    let _mdns = discovery::advertise(
        &a.name,
        port,
        &[
            ("w", a.size.0.to_string()),
            ("h", a.size.1.to_string()),
            ("fps", a.fps.to_string()),
            ("v", PROTO_VERSION.to_string()),
            ("kind", "pc".to_string()),
        ],
    )?;
    let busy = Arc::new(AtomicBool::new(false));
    let b2 = busy.clone();
    // Link check for senders (round-trip time + this PC's own Wi-Fi/Ethernet status).
    if let Err(e) = link::serve(port, move || {
        let n = netinfo::local();
        ReceiverStatus { busy: b2.load(Ordering::Relaxed), net: n.kind, wifi: n.wifi }
    }) {
        eprintln!("link check unavailable: {e}");
    }
    println!("Receiver \"{}\" ready on {}:{port} ({}x{} @ {} Hz). Waiting for a sender...", a.name, lan_ip(), a.size.0, a.size.1, a.fps);
    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(e) => {
                eprintln!("accept failed: {e}");
                continue;
            }
        };
        let peer = stream.peer_addr().map(|p| p.to_string()).unwrap_or_default();
        busy.store(true, Ordering::Relaxed);
        let res = session(stream, &a);
        busy.store(false, Ordering::Relaxed);
        match res {
            Ok(n) => println!("\nSession with {peer} ended after {n} frames."),
            Err(e) => println!("\nSession with {peer} ended: {e}"),
        }
        if a.max_frames.is_some() {
            break;
        }
    }
    Ok(())
}

fn session(mut stream: TcpStream, a: &RecvArgs) -> Result<u64> {
    stream.set_nodelay(true)?;
    let hello = Hello {
        proto: PROTO_VERSION,
        name: a.name.clone(),
        display: DisplayInfo { w: a.size.0, h: a.size.1, fps: a.fps },
        modes: vec![
            Mode { codec: Codec::H264, w: a.size.0, h: a.size.1, fps: a.fps },
            Mode { codec: Codec::Hevc, w: a.size.0, h: a.size.1, fps: a.fps },
        ],
        audio: a.audio,
    };
    write_json_line(&mut stream, &hello)?;
    let mut r = BufReader::with_capacity(1 << 20, stream);
    let start: Start = read_json_line(&mut r)?;
    println!("Streaming from {} : {} {}x{} @ {} fps via {}", start.sender, start.codec.as_str(), start.w, start.h, start.fps, start.encoder);

    let mut players = Vec::new();
    // Audio: a second ffplay (no window) when playing, or a raw PCM file when asked.
    let mut audio_sink: Option<Box<dyn Write>> = match (&start.audio, &a.output, &a.audio_output) {
        (None, _, _) => None,
        (Some(_), _, Some(path)) => Some(Box::new(File::create(path)?)),
        (Some(_), Some(_), None) => None,
        (Some(ai), None, None) => {
            println!("Audio: {} Hz, {} ch PCM", ai.rate, ai.channels);
            let mut child = Command::new(&a.ffplay)
                .args(["-hide_banner", "-loglevel", "error", "-nodisp", "-fflags", "nobuffer", "-flags", "low_delay"])
                .args(["-probesize", "32", "-analyzeduration", "0", "-f", "s16le", "-ar", &ai.rate.to_string()])
                .args(["-ch_layout", if ai.channels == 1 { "mono" } else { "stereo" }, "-i", "-"])
                .stdin(Stdio::piped())
                .spawn()?;
            let stdin = child.stdin.take().unwrap();
            players.push(child);
            Some(Box::new(stdin))
        }
    };
    let mut sink: Box<dyn Write> = match &a.output {
        Some(path) => Box::new(File::create(path)?),
        None => {
            // ffplay assumes 25 fps for raw streams; claim 240 so frames are shown on arrival.
            let mut child = Command::new(&a.ffplay)
                .args(["-hide_banner", "-loglevel", "error", "-fflags", "nobuffer", "-flags", "low_delay"])
                .args(["-probesize", "32", "-analyzeduration", "0", "-framerate", "240"])
                .args(["-window_title", "lowcast", "-f", start.codec.as_str(), "-i", "-"])
                .stdin(Stdio::piped())
                .spawn()
                .with_context(|| format!("cannot start '{}' (install FFmpeg, or use --output file.h264)", a.ffplay))?;
            let stdin = child.stdin.take().unwrap();
            players.push(child);
            Box::new(stdin)
        }
    };

    let mut buf = Vec::new();
    let (mut frames, mut bytes, mut abytes, mut lat_sum, mut lat_n) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut tick = Instant::now();
    let result = loop {
        let (flags, ts) = match read_frame(&mut r, &mut buf) {
            Ok(v) => v,
            Err(e) => break Err(e.into()),
        };
        if flags & FLAG_AUDIO != 0 {
            abytes += buf.len() as u64;
            if let Some(s) = audio_sink.as_mut() {
                if s.write_all(&buf).and_then(|_| s.flush()).is_err() {
                    audio_sink = None; // player closed; keep the video going
                }
            }
            continue;
        }
        if let Err(e) = sink.write_all(&buf).and_then(|_| sink.flush()) {
            break Err(e.into());
        }
        if flags & FLAG_CONFIG == 0 {
            frames += 1;
            // Only meaningful when both ends share a clock (same PC, or NTP-synced).
            let lat = now_us().saturating_sub(ts);
            if lat < 5_000_000 {
                lat_sum += lat;
                lat_n += 1;
            }
        }
        bytes += buf.len() as u64;
        let dt = tick.elapsed().as_secs_f64();
        if dt >= 1.0 {
            let lat = if lat_n > 0 { format!("{:.1} ms", lat_sum as f64 / lat_n as f64 / 1000.0) } else { "-".into() };
            print!(
                "\r{:5.1} fps  {:6.2} Mbps video  {:4.2} Mbps audio  encoder->receiver {lat}     ",
                lat_n as f64 / dt,
                bytes as f64 * 8.0 / dt / 1e6,
                abytes as f64 * 8.0 / dt / 1e6
            );
            let _ = std::io::stdout().flush();
            (bytes, abytes, lat_sum, lat_n, tick) = (0, 0, 0, 0, Instant::now());
        }
        if a.max_frames.is_some_and(|m| frames >= m) {
            break Ok(frames);
        }
    };
    drop(sink);
    drop(audio_sink);
    for mut p in players {
        let _ = p.kill();
        let _ = p.wait();
    }
    result
}
