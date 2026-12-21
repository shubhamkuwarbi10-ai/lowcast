use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use lowcast::engine::{self, Event, Settings};
use lowcast::protocol::*;
use lowcast::{capture, discovery, hostname, receiver};
use std::io::{BufRead, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

#[derive(Parser)]
#[command(name = "lowcast", version, about = "Low-latency screen casting to Android phones and TVs on your network.\nRun with no arguments to find a receiver and start casting.")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Cast this screen (the default command)
    Cast(CastArgs),
    /// List receivers on the network
    List {
        #[arg(long, default_value_t = 3)]
        seconds: u64,
    },
    /// Run a desktop receiver (testing, or PC-to-PC casting); plays with ffplay
    Receive {
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Advertised display size
        #[arg(long, default_value = "1920x1080", value_parser = parse_size)]
        size: (u32, u32),
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Save the stream to this file instead of playing it
        #[arg(long)]
        output: Option<String>,
        /// Save received audio (raw s16le PCM) to this file
        #[arg(long)]
        audio_output: Option<String>,
        /// Do not ask the sender for audio
        #[arg(long)]
        no_audio: bool,
        /// ffplay executable (default: found automatically)
        #[arg(long)]
        ffplay: Option<String>,
        /// Exit after this many frames (for automated tests)
        #[arg(long, hide = true)]
        max_frames: Option<u64>,
    },
}

#[derive(Args, Clone, Default)]
struct CastArgs {
    /// Receiver name (or part of it), or an address like 192.168.1.20[:port]
    #[arg(long)]
    to: Option<String>,
    /// Frame rate (default: the receiver's refresh rate)
    #[arg(long)]
    fps: Option<u32>,
    /// Bitrate in Mbit/s (default: chosen from resolution and frame rate)
    #[arg(long)]
    bitrate: Option<f64>,
    /// Force a codec: h264 or hevc (default: best one the receiver can decode)
    #[arg(long, value_parser = parse_codec)]
    codec: Option<Codec>,
    /// Cap the streamed resolution, e.g. 1920x1080
    #[arg(long, value_parser = parse_size)]
    max_size: Option<(u32, u32)>,
    /// Scale a smaller screen up to the receiver's resolution (default: send the PC's
    /// size and let the receiver scale, which needs less bandwidth)
    #[arg(long)]
    upscale: bool,
    /// Monitor index (Windows: output index, macOS: screen index)
    #[arg(long, default_value_t = 0)]
    monitor: u32,
    /// Only use encoders whose name contains this (nvenc, amf, qsv, vaapi, videotoolbox, x264)
    #[arg(long)]
    encoder: Option<String>,
    /// FFmpeg executable (default: found automatically)
    #[arg(long, env = "LOWCAST_FFMPEG")]
    ffmpeg: Option<String>,
    /// Do not send audio
    #[arg(long)]
    no_audio: bool,
    /// Audio output to capture (part of its name). Default: the current default output.
    /// macOS needs a loopback device, e.g. "BlackHole 2ch"; Linux takes a PulseAudio source.
    #[arg(long)]
    audio_device: Option<String>,
    /// Largest burst per frame, in frames' worth of bitrate (default 8). Lower = slightly
    /// lower worst-case latency but blurrier text in motion; higher = sharper.
    #[arg(long)]
    burst_frames: Option<u32>,
    /// Do not reconnect when the connection drops
    #[arg(long)]
    once: bool,
    /// Print FFmpeg commands and output
    #[arg(short, long)]
    verbose: bool,
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s.split_once(['x', 'X']).ok_or("expected WIDTHxHEIGHT")?;
    Ok((w.trim().parse().map_err(|_| "bad width")?, h.trim().parse().map_err(|_| "bad height")?))
}

fn parse_codec(s: &str) -> Result<Codec, String> {
    match s.to_ascii_lowercase().as_str() {
        "h264" | "avc" => Ok(Codec::H264),
        "hevc" | "h265" => Ok(Codec::Hevc),
        _ => Err("expected h264 or hevc".into()),
    }
}

fn tool(given: Option<String>, name: &str) -> String {
    given.unwrap_or_else(|| lowcast::find_tool(name).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| name.to_string()))
}

fn main() {
    let cli = Cli::parse();
    let res = match cli.cmd.unwrap_or(Cmd::Cast(CastArgs { ffmpeg: std::env::var("LOWCAST_FFMPEG").ok(), ..Default::default() })) {
        Cmd::Cast(a) => cast(a),
        Cmd::List { seconds } => list(seconds),
        Cmd::Receive { name, port, size, fps, output, audio_output, no_audio, ffplay, max_frames } => receiver::run(receiver::RecvArgs {
            name: name.unwrap_or_else(|| format!("{} (desktop)", hostname())),
            port,
            size,
            fps,
            output,
            audio_output,
            audio: !no_audio,
            ffplay: tool(ffplay, "ffplay"),
            max_frames,
        }),
    };
    if let Err(e) = res {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn list(seconds: u64) -> Result<()> {
    println!("Searching for receivers for {seconds} s...");
    let found = discovery::browse(Duration::from_secs(seconds), |_| false)?;
    if found.is_empty() {
        println!("None found. Is the LowCast app open on the TV/phone, on the same Wi-Fi?");
    }
    for f in found {
        println!("  {:<7} {:<30} {:<20} {}", kind_label(&f.kind), f.name, f.summary, f.addrs[0].ip());
    }
    Ok(())
}

enum Target {
    Addr(SocketAddr),
    Named(String),
    /// Chosen in the picker: reconnect by name, falling back to the last known addresses.
    Picked(String, Vec<SocketAddr>),
    /// Show the picker.
    Any,
}

fn parse_target(to: &Option<String>) -> Target {
    let Some(t) = to else { return Target::Any };
    if let Ok(a) = t.parse::<SocketAddr>() {
        return Target::Addr(a);
    }
    if let Ok(ip) = t.parse::<std::net::IpAddr>() {
        return Target::Addr(SocketAddr::new(ip, DEFAULT_PORT));
    }
    if t.contains(':') {
        if let Some(a) = t.to_socket_addrs().ok().and_then(|mut i| i.next()) {
            return Target::Addr(a);
        }
    }
    Target::Named(t.clone())
}

fn kind_label(kind: &str) -> &'static str {
    match kind {
        "tv" => "[TV]",
        "phone" => "[Phone]",
        "tablet" => "[Tablet]",
        "pc" => "[PC]",
        _ => "[Device]",
    }
}

/// Lines typed in the terminal, read on one thread so the picker and the running
/// session can both listen (Enter while casting = pick another receiver).
fn stdin_lines() -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(l) = line else { break };
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    rx
}

/// Interactive list of receivers. Returns None when the user quits.
fn pick(input: &Receiver<String>) -> Result<Option<(String, Vec<SocketAddr>)>> {
    loop {
        println!("\nSearching for receivers...");
        let found = discovery::browse(Duration::from_secs(2), |_| false)?;
        if found.is_empty() {
            println!("  None found yet. Open the LowCast app on your TV or phone (same network).");
        } else {
            println!("Receivers on your network:");
            for (i, f) in found.iter().enumerate() {
                println!("  {}. {:<8} {:<30} {:<20} {}", i + 1, kind_label(&f.kind), f.name, f.summary, f.addrs[0].ip());
            }
        }
        if found.is_empty() {
            print!("\nEnter = search again, or type an IP address, q = quit: ");
        } else {
            print!("\nCast to which one? Number [1], r = refresh, an IP address, q = quit: ");
        }
        std::io::stdout().flush()?;
        let line = match input.recv() {
            Ok(l) => l,
            // No terminal (stdin closed): take the first receiver, or keep searching.
            Err(_) if found.is_empty() => {
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
            Err(_) => "1".into(),
        };
        let t = line.trim();
        if t.eq_ignore_ascii_case("q") {
            return Ok(None);
        }
        if t.eq_ignore_ascii_case("r") || (t.is_empty() && found.is_empty()) {
            continue;
        }
        let number = if t.is_empty() { Some(1) } else { t.parse::<usize>().ok() };
        if let Some(i) = number {
            match found.into_iter().nth(i.wrapping_sub(1)) {
                Some(f) => return Ok(Some((f.name, f.addrs))),
                None => println!("There is no receiver {i}."),
            }
            continue;
        }
        match parse_target(&Some(t.to_string())) {
            Target::Addr(a) => return Ok(Some((a.to_string(), vec![a]))),
            _ => println!("\"{t}\" is not a number from the list or an address."),
        }
    }
}

/// Find the receiver to connect to: (display name, addresses to try in order).
/// None = the user quit in the picker.
fn resolve(target: &Target, input: &Receiver<String>) -> Result<Option<(String, Vec<SocketAddr>)>> {
    let matches = |f: &discovery::Found, want: &str| f.name.to_lowercase().contains(want);
    match target {
        Target::Any => pick(input),
        Target::Addr(a) => Ok(Some((a.to_string(), vec![*a]))),
        Target::Picked(name, last) => {
            // Its address may have changed (DHCP); look it up again, else reuse the old one.
            let want = name.to_lowercase();
            let f = discovery::browse(Duration::from_secs(2), |l| l.iter().any(|f| matches(f, &want) && f.addrs.iter().any(|a| a.is_ipv4())))?;
            Ok(Some(match f.into_iter().find(|f| matches(f, &want)) {
                Some(f) => (f.name, f.addrs),
                None => (name.clone(), last.clone()),
            }))
        }
        Target::Named(n) => {
            let want = n.to_lowercase();
            println!("Looking for \"{n}\"...");
            loop {
                // Wait for an IPv4 address too: the first answer is sometimes IPv6-only.
                let f = discovery::browse(Duration::from_secs(3), |l| l.iter().any(|f| matches(f, &want) && f.addrs.iter().any(|a| a.is_ipv4())))?;
                if let Some(f) = f.into_iter().find(|f| matches(f, &want)) {
                    return Ok(Some((f.name, f.addrs)));
                }
            }
        }
    }
}

enum End {
    /// The user pressed Enter: go back to the receiver list.
    Switch,
    Quit,
}

fn cast(a: CastArgs) -> Result<()> {
    let settings = Settings {
        ffmpeg: tool(a.ffmpeg.clone(), "ffmpeg"),
        monitor: a.monitor,
        fps: a.fps,
        kbps: a.bitrate.map(|m| (m * 1000.0) as u32),
        codec: a.codec,
        max_size: a.max_size,
        upscale: a.upscale,
        encoder: a.encoder.clone(),
        audio: !a.no_audio,
        audio_device: a.audio_device.clone(),
        burst_frames: a.burst_frames.unwrap_or(8),
        verbose: a.verbose,
    };
    print!("Detecting screen... ");
    std::io::stdout().flush()?;
    let src = capture::probe_source_size(&settings.capture_opts())?;
    println!("{}x{}", src.0, src.1);

    let input = stdin_lines();
    let mut target = parse_target(&a.to);
    let mut preferred: Option<String> = None;
    let volume = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(100));
    loop {
        let Some((name, addrs)) = resolve(&target, &input)? else { return Ok(()) };
        if matches!(target, Target::Any) {
            target = Target::Picked(name.clone(), addrs.clone());
        }
        let mut end = None;
        let mut stop = || {
            match input.try_recv() {
                Ok(l) if l.trim().eq_ignore_ascii_case("q") => end = Some(End::Quit),
                Ok(_) => end = Some(End::Switch),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
            }
            end.is_some()
        };
        let res = engine::session(&settings, src, &addrs, &mut preferred, &volume, &mut stop, &mut |ev| print_event(&name, ev));
        match (res, end) {
            (Ok(()), Some(End::Switch)) => {
                println!("\nStopped casting to {name}.");
                target = Target::Any;
                continue;
            }
            (Ok(()), _) => return Ok(()),
            (Err(e), _) => println!("\nDisconnected from {name}: {e:#}"),
        }
        if a.once {
            return Ok(());
        }
        println!("Reconnecting in 1 s (Enter = pick another receiver, Ctrl+C = quit)...");
        std::thread::sleep(Duration::from_secs(1));
        if let Ok(l) = input.try_recv() {
            if l.trim().eq_ignore_ascii_case("q") {
                return Ok(());
            }
            target = Target::Any;
        }
    }
}

fn print_event(name: &str, ev: Event) {
    match ev {
        Event::Connected { addr, display: d } => println!("Connected to {name} ({addr}): display {}x{} @ {} Hz", d.w, d.h, d.fps),
        Event::Casting { src, plan: p, encoder } => {
            println!("Casting {}x{} -> {}x{} @ {} fps, {} via {encoder}, {:.1} Mbit/s", src.0, src.1, p.w, p.h, p.fps, p.codec.as_str(), p.kbps as f64 / 1000.0);
            println!("Press Enter to cast to another receiver, or q + Enter to stop.");
        }
        Event::Audio(Ok(a)) => println!("Audio: {a}"),
        Event::Audio(Err(e)) => println!("Audio off: {e}"),
        Event::Stats(s) => {
            print!("\r  {:5.1} fps  {:6.2} Mbit/s  network wait {:3.0}%   ", s.fps, s.video_mbps + s.audio_mbps, s.net_wait_pct);
            let _ = std::io::stdout().flush();
        }
    }
}
