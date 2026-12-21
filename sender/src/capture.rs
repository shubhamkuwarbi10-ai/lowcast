//! Screen capture + hardware encoding, delegated to an FFmpeg child process.
//!
//! FFmpeg already wraps every OS capture API and every GPU encoder we care about
//! (NVENC, AMF, Quick Sync, VA-API, VideoToolbox). Driving it as a subprocess keeps this
//! program pure Rust (no C toolchain or FFmpeg dev headers needed to build it) at the cost
//! of requiring an `ffmpeg` binary at run time.
//!
//! We build an ordered list of candidate pipelines (fastest first) and use the first one
//! that actually produces a frame. A missing GPU, driver or encoder just makes FFmpeg exit,
//! and we fall through to the next candidate.

use crate::flv::{FlvDemuxer, Packet};
use crate::protocol::Codec;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdout, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CaptureOpts {
    pub ffmpeg: String,
    pub monitor: u32,
    pub verbose: bool,
    /// Largest burst the encoder may produce, in frames' worth of bitrate.
    pub burst_frames: u32,
    /// Windows: capture this display (any GPU) instead of `monitor` on the default GPU.
    pub target: Option<crate::displays::CaptureTarget>,
    /// Send nothing while the screen does not change (no duplicate frames). Saves encoder
    /// time and bandwidth on idle screens, e.g. an extended display nobody is using.
    pub skip_static: bool,
}

/// What we want the encoder to produce.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    pub codec: Codec,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub kbps: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hw {
    Nvenc,
    Amf,
    Qsv,
    Vaapi,
    VideoToolbox,
    X264,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub plan: Plan,
    pub encoder: String,
    pub label: String,
    pub args: Vec<String>,
}

fn s<I: IntoIterator<Item = T>, T: ToString>(v: I) -> Vec<String> {
    v.into_iter().map(|x| x.to_string()).collect()
}

fn wayland() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var("XDG_SESSION_TYPE").map(|v| v == "wayland").unwrap_or(false)
            || std::env::var_os("WAYLAND_DISPLAY").is_some())
}

/// Input arguments for the native capture API of this OS.
fn input_args(o: &CaptureOpts, fps: u32, mac_pix_fmt: &str) -> Vec<String> {
    let mut a = s(["-probesize", "32", "-analyzeduration", "0", "-fflags", "nobuffer"]);
    if cfg!(windows) {
        // Desktop Duplication API: frames stay on the GPU as D3D11 textures.
        a.extend(s(["-f", "lavfi", "-i"]));
        a.push(format!("ddagrab=output_idx={}:framerate={fps}:draw_mouse=1{}", o.monitor, if o.skip_static { ":dup_frames=0" } else { "" }));
    } else if cfg!(target_os = "macos") {
        a.extend(s(["-f", "avfoundation", "-capture_cursor", "1", "-framerate"]));
        a.push(fps.to_string());
        a.extend(s(["-pixel_format", mac_pix_fmt, "-i"]));
        a.push(format!("Capture screen {}:none", o.monitor));
    } else {
        let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
        a.extend(s(["-f", "x11grab", "-draw_mouse", "1", "-framerate"]));
        a.push(fps.to_string());
        a.extend(s(["-i", &display]));
    }
    a
}

fn encoder_name(hw: Hw, codec: Codec) -> &'static str {
    match (hw, codec) {
        (Hw::Nvenc, Codec::H264) => "h264_nvenc",
        (Hw::Nvenc, Codec::Hevc) => "hevc_nvenc",
        (Hw::Amf, Codec::H264) => "h264_amf",
        (Hw::Amf, Codec::Hevc) => "hevc_amf",
        (Hw::Qsv, Codec::H264) => "h264_qsv",
        (Hw::Qsv, Codec::Hevc) => "hevc_qsv",
        (Hw::Vaapi, Codec::H264) => "h264_vaapi",
        (Hw::Vaapi, Codec::Hevc) => "hevc_vaapi",
        (Hw::VideoToolbox, Codec::H264) => "h264_videotoolbox",
        (Hw::VideoToolbox, Codec::Hevc) => "hevc_videotoolbox",
        (Hw::X264, _) => "libx264",
    }
}

/// RGB -> YUV with BT.709 limited range (the HD standard every decoder expects),
/// optionally resizing. "area" averaging keeps text crisp when shrinking and was 3x
/// cheaper than lanczos on a live 4K -> 1080p capture (20 vs 65 CPU-seconds per 300
/// frames); lanczos could not keep up with 60 fps there.
/// When enlarging (upscale option), "area" degrades to plain bilinear; bicubic is sharper.
fn to_yuv(size: Option<(u32, u32)>, flags: &str, pix_fmt: &str) -> String {
    let resize = size.map(|(w, h)| format!("{w}:{h}:flags={flags}:")).unwrap_or_default();
    format!("scale={resize}out_color_matrix=bt709:out_range=tv,format={pix_fmt}")
}

/// Stream colour signalling matching `to_yuv`. Without it, decoders guess, and many
/// Android decoders guess differently from desktop players, which shifts colours.
fn bt709_tags() -> Vec<String> {
    s(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv"])
}

/// Low-latency settings per encoder. The common idea: no B-frames, no lookahead,
/// constant bitrate, the fastest preset. The VBV buffer (largest burst) is
/// `burst_frames` frames' worth of bits: 2 frames starved the encoders (QSV 31.9 dB vs
/// 40.8 dB luma PSNR at 8 frames, same bitrate), while a LAN link is so much faster than
/// the stream that a bigger burst only costs a few ms on the heaviest frames.
fn encoder_args(hw: Hw, p: &Plan, prio_speed: bool, burst_frames: u32) -> Vec<String> {
    let mut a = s(["-c:v", encoder_name(hw, p.codec)]);
    a.extend(match hw {
        Hw::Nvenc => {
            let mut v = s(["-preset", "p1", "-tune", "ull", "-zerolatency", "1", "-delay", "0", "-rc", "cbr", "-forced-idr", "1"]);
            v.extend(s(["-profile:v", if p.codec == Codec::H264 { "high" } else { "main" }]));
            v
        }
        Hw::Amf => s(["-usage", "ultralowlatency", "-quality", "speed", "-rc", "cbr"]),
        Hw::Qsv => s(["-preset", "veryfast", "-async_depth", "1"]),
        Hw::Vaapi => s(["-rc_mode", "CBR", "-async_depth", "1"]),
        Hw::VideoToolbox => {
            let mut v = s(["-realtime", "1"]);
            if prio_speed {
                v.extend(s(["-prio_speed", "1"]));
            }
            v
        }
        Hw::X264 => s(["-preset", "ultrafast", "-tune", "zerolatency", "-profile:v", "high"]),
    });
    let buf = (p.kbps * burst_frames.max(1) / p.fps.max(1)).max(100);
    a.extend(s([
        "-b:v".to_string(),
        format!("{}k", p.kbps),
        "-maxrate".into(),
        format!("{}k", p.kbps),
        "-bufsize".into(),
        format!("{buf}k"),
        // Long GOP: TCP never loses data, and periodic IDR frames cause bitrate spikes
        // that show up as latency spikes.
        "-g".into(),
        (p.fps * 30).to_string(),
        "-bf".into(),
        "0".into(),
        "-fps_mode".into(),
        "passthrough".into(),
        "-an".into(),
        "-flush_packets".into(),
        "1".into(),
        "-flvflags".into(),
        "no_duration_filesize".into(),
        "-f".into(),
        "flv".into(),
        "pipe:1".into(),
    ]));
    a
}

/// Ordered list of pipelines to try for one plan on this OS.
fn candidates_for(o: &CaptureOpts, p: Plan, src: (u32, u32)) -> Vec<Candidate> {
    let scale = (p.w, p.h) != src;
    let size = if scale { Some((p.w, p.h)) } else { None };
    let flags = if p.w > src.0 || p.h > src.1 { "bicubic" } else { "area" };
    let to_yuv = |size, pix: &str| to_yuv(size, flags, pix);
    // Resize only (for encoders that convert RGB themselves and label the result correctly).
    let sc = if scale { format!("scale={}:{}:flags={flags}", p.w, p.h) } else { String::new() };
    let mut out = Vec::new();
    // `tags`: add BT.709 signalling. Off for NVENC fed with RGB: NVENC converts with BT.601
    // itself and labels the stream so; overriding the label would make colours wrong.
    let mut push = |hw: Hw, label: &str, pre: Vec<String>, input: Vec<String>, vf: Vec<String>, prio_speed: bool, tags: bool| {
        if hw == Hw::X264 && p.codec != Codec::H264 {
            return; // software HEVC is too slow for real time
        }
        let mut args = s(["-hide_banner", "-loglevel", "error", "-nostdin"]);
        args.extend(pre);
        let vf: Vec<String> = vf.into_iter().filter(|f| !f.is_empty()).collect();
        match (cfg!(windows), o.target) {
            // A chosen display: capture through a filter graph on its own GPU, with the
            // other filters in the same graph (FFmpeg forbids -vf next to -filter_complex).
            (true, Some(t)) => args.extend(crate::displays::ffmpeg_capture_graph(t, p.fps, o.skip_static, &vf)),
            _ => {
                args.extend(input);
                if !vf.is_empty() {
                    args.push("-vf".into());
                    args.push(vf.join(","));
                }
            }
        }
        if tags {
            args.extend(bt709_tags());
        }
        args.extend(encoder_args(hw, &p, prio_speed, o.burst_frames));
        out.push(Candidate { plan: p, encoder: encoder_name(hw, p.codec).into(), label: label.into(), args });
    };

    if cfg!(windows) {
        let inp = input_args(o, p.fps, "");
        let dl = "hwdownload,format=bgra".to_string();
        if !scale {
            // Zero-copy: the captured D3D11 texture goes straight into the GPU encoder.
            push(Hw::Nvenc, "nvenc zero-copy", vec![], inp.clone(), vec![], false, false);
            push(Hw::Amf, "amf zero-copy", vec![], inp.clone(), vec![], false, false);
        }
        // Intel iGPU (also the usual case on hybrid laptops, where the screen is wired to
        // the iGPU and NVENC cannot open the captured texture): map and scale on the GPU.
        // Quick Sync converts to limited-range BT.709 but copies the "full range" label of
        // the RGB desktop, which washes colours out (measured 22.6 dB vs 31.6 dB PSNR);
        // setparams corrects the label.
        let qsv_scale = if scale { format!("scale_qsv=w={}:h={}", p.w, p.h) } else { String::new() };
        let fix = "setparams=range=tv:colorspace=bt709:color_primaries=bt709:color_trc=bt709".to_string();
        push(Hw::Qsv, "qsv zero-copy", vec![], inp.clone(), vec!["hwmap=derive_device=qsv".into(), "format=qsv".into(), qsv_scale, fix], false, true);
        push(Hw::Nvenc, "nvenc", vec![], inp.clone(), vec![dl.clone(), sc.clone()], false, false);
        push(Hw::Amf, "amf", vec![], inp.clone(), vec![dl.clone(), to_yuv(size, "nv12")], false, true);
        push(Hw::Qsv, "qsv", vec![], inp.clone(), vec![dl.clone(), to_yuv(size, "nv12")], false, true);
        push(Hw::X264, "x264 (CPU)", vec![], inp, vec![dl, to_yuv(size, "yuv420p")], false, true);
    } else if cfg!(target_os = "macos") {
        // avfoundation delivers YUV already; assumed BT.709 video range (not verified on a Mac).
        let nv12 = input_args(o, p.fps, "nv12");
        let bgr0 = input_args(o, p.fps, "bgr0");
        push(Hw::VideoToolbox, "videotoolbox", vec![], nv12.clone(), vec![sc.clone()], true, true);
        push(Hw::VideoToolbox, "videotoolbox (compat)", vec![], nv12.clone(), vec![sc.clone()], false, true);
        push(Hw::VideoToolbox, "videotoolbox (bgr0)", vec![], bgr0, vec![to_yuv(size, "nv12")], false, true);
        push(Hw::X264, "x264 (CPU)", vec![], nv12, vec![sc, "format=yuv420p".into()], false, true);
    } else {
        if wayland() {
            // x11grab cannot see native Wayland windows. kmsgrab can, but needs CAP_SYS_ADMIN:
            //   sudo setcap cap_sys_admin+ep $(which ffmpeg)
            let kms = s(["-device", "/dev/dri/card0", "-f", "kmsgrab", "-framerate", &p.fps.to_string(), "-i", "-"]);
            let vf = format!("hwmap=derive_device=vaapi,scale_vaapi=w={}:h={}:format=nv12:out_color_matrix=bt709:out_range=tv", p.w, p.h);
            push(Hw::Vaapi, "vaapi kmsgrab", vec![], kms, vec![vf], false, true);
        }
        let inp = input_args(o, p.fps, "");
        let va = s(["-vaapi_device", "/dev/dri/renderD128"]);
        push(Hw::Nvenc, "nvenc", vec![], inp.clone(), vec![sc.clone()], false, false);
        push(Hw::Vaapi, "vaapi", va, inp.clone(), vec![to_yuv(size, "nv12"), "hwupload".into()], false, true);
        push(Hw::Qsv, "qsv", vec![], inp.clone(), vec![to_yuv(size, "nv12")], false, true);
        push(Hw::X264, "x264 (CPU)", vec![], inp, vec![to_yuv(size, "yuv420p")], false, true);
    }
    out
}

pub fn candidates(o: &CaptureOpts, plans: &[Plan], src: (u32, u32), only_encoder: Option<&str>, preferred: Option<&str>) -> Vec<Candidate> {
    let mut v: Vec<Candidate> = plans.iter().flat_map(|p| candidates_for(o, *p, src)).collect();
    if let Some(e) = only_encoder {
        v.retain(|c| c.encoder.contains(e) || c.label.contains(e));
    }
    if let Some(pref) = preferred {
        // Remember what worked last time so reconnects start instantly.
        v.sort_by_key(|c| c.label != pref);
    }
    v
}

/// Size of the captured screen in physical pixels, read from FFmpeg's stream info.
pub fn probe_source_size(o: &CaptureOpts) -> Result<(u32, u32)> {
    let mut args = s(["-hide_banner", "-loglevel", "info", "-nostdin"]);
    match (cfg!(windows), o.target) {
        (true, Some(t)) => args.extend(crate::displays::ffmpeg_capture_input(t, 30, false)),
        _ => args.extend(input_args(o, 30, "nv12")),
    }
    args.extend(s(["-frames:v", "1", "-f", "null", "-"]));
    let out = crate::command(&o.ffmpeg)
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not run '{}'. Is FFmpeg installed and on PATH? (or pass --ffmpeg)", o.ffmpeg))?;
    let text = String::from_utf8_lossy(&out.stderr);
    for line in text.lines().filter(|l| l.contains("Video:")) {
        for tok in line.split(|c: char| c == ' ' || c == ',' || c == '[' || c == ']') {
            if let Some((a, b)) = tok.split_once('x') {
                if let (Ok(w), Ok(h)) = (a.parse::<u32>(), b.parse::<u32>()) {
                    if w >= 64 && h >= 64 {
                        return Ok((w, h));
                    }
                }
            }
        }
    }
    let tail: Vec<&str> = text.lines().rev().take(8).collect();
    bail!("could not read the screen size from FFmpeg. Last output:\n{}", tail.into_iter().rev().collect::<Vec<_>>().join("\n"))
}

/// Stops a pipeline's FFmpeg from another thread, e.g. while its reader is blocked
/// waiting for a frame that a static screen will not produce.
#[derive(Clone)]
pub struct Killer(Arc<Mutex<Child>>);

impl Killer {
    pub fn kill(&self) {
        let mut c = self.0.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// A running FFmpeg capture+encode process.
pub struct Pipeline {
    child: Arc<Mutex<Child>>,
    pub demux: FlvDemuxer<BufReader<ChildStdout>>,
    pub candidate: Candidate,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl Pipeline {
    pub fn last_errors(&self) -> String {
        self.stderr_tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n")
    }

    pub fn killer(&self) -> Killer {
        Killer(self.child.clone())
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        Killer(self.child.clone()).kill();
    }
}

fn spawn(o: &CaptureOpts, c: &Candidate) -> Result<Pipeline> {
    if o.verbose {
        eprintln!("[lowcast] {} {}", o.ffmpeg, c.args.join(" "));
    }
    let mut child = crate::command(&o.ffmpeg)
        .args(&c.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not run '{}'", o.ffmpeg))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let tail = Arc::new(Mutex::new(VecDeque::new()));
    let tail2 = tail.clone();
    let verbose = o.verbose;
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if verbose {
                eprintln!("[ffmpeg] {line}");
            }
            let mut t = tail2.lock().unwrap();
            if t.len() >= 6 {
                t.pop_front();
            }
            t.push_back(line);
        }
    });
    Ok(Pipeline {
        child: Arc::new(Mutex::new(child)),
        demux: FlvDemuxer::new(BufReader::with_capacity(1 << 20, stdout)),
        candidate: c.clone(),
        stderr_tail: tail,
    })
}

/// Try candidates in order until one produces a picture. Returns the running pipeline and
/// every packet read so far (parameter sets + the first frame), which must be sent first.
pub fn start_first_working(o: &CaptureOpts, cands: &[Candidate]) -> Result<(Pipeline, Vec<Packet>)> {
    let mut failures = Vec::new();
    for c in cands {
        let mut p = spawn(o, c)?;
        let mut first = Vec::new();
        let ok = loop {
            match p.demux.next_packet() {
                Ok(Some(pkt)) => {
                    let picture = !pkt.config;
                    first.push(pkt);
                    if picture {
                        break true;
                    }
                }
                Ok(None) | Err(_) => break false,
            }
        };
        if ok {
            return Ok((p, first));
        }
        // Give the stderr thread a moment to collect the reason.
        thread::sleep(std::time::Duration::from_millis(50));
        let why = p.last_errors();
        if o.verbose {
            eprintln!("[lowcast] {} failed: {}", c.label, why);
        }
        failures.push(format!("  {} ({}): {}", c.label, c.encoder, why.lines().last().unwrap_or("exited")));
    }
    Err(anyhow!("no capture/encoder pipeline worked:\n{}", failures.join("\n")))
}
