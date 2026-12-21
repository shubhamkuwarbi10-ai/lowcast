//! lowcast-bench: automated hard checks and load measurement for casting to several
//! receivers at once.
//!
//!   run      N fake receivers on 127.0.0.1 + one real `lowcast cast` per receiver;
//!            checks every stream and measures fps, Mbit/s, latency, CPU and GPU load.
//!   scale    `run` with 1..=N receivers: what each extra stream costs.
//!   selftest proves the measuring code against a synthetic sender with known output.
//!
//! Exit code: 0 = every hard check passed, 1 = a check failed, 2 = could not run.

#[path = "bench/fake.rs"]
mod fake;
#[path = "bench/nal.rs"]
mod nal;
#[path = "bench/sink.rs"]
mod sink;
#[path = "bench/stats.rs"]
mod stats;
#[path = "bench/sysmon.rs"]
mod sysmon;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use lowcast::protocol::{now_us, Codec};
use serde::Serialize;
use sink::{CheckOpts, SinkCfg, SinkResult};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use sysmon::{Monitor, Totals};

#[derive(Parser)]
#[command(name = "lowcast-bench", version, about = "Hard checks and load measurement for LowCast multi-receiver casting")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Cast to N fake receivers at once and check + measure every stream
    Run(RunArgs),
    /// Run with 1, 2, ... max-sinks receivers and report the cost of each extra stream
    Scale {
        #[arg(long, default_value_t = 3)]
        max_sinks: usize,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Check the measuring code itself against a synthetic sender (no FFmpeg needed)
    Selftest,
}

#[derive(Args, Clone, Debug)]
struct RunArgs {
    /// Number of fake receivers (ignored by `scale`)
    #[arg(long, default_value_t = 1)]
    sinks: usize,
    /// Display size each receiver advertises
    #[arg(long, default_value = "1920x1080", value_parser = parse_size)]
    size: (u32, u32),
    /// Refresh rate each receiver advertises
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Measurement window per stream, from its first video frame
    #[arg(long, default_value_t = 8.0)]
    seconds: f64,
    /// Force a codec (passed to lowcast as --codec and checked)
    #[arg(long, value_parser = parse_codec)]
    codec: Option<Codec>,
    /// Monitor index per receiver, comma separated; receiver k uses entry k mod len
    #[arg(long, value_delimiter = ',', default_value = "0")]
    monitor: Vec<u32>,
    /// lowcast executable (default: lowcast next to this program)
    #[arg(long)]
    lowcast: Option<PathBuf>,
    /// Extra argument for every `lowcast cast` (repeat for several)
    #[arg(long = "cast-arg", allow_hyphen_values = true)]
    cast_arg: Vec<String>,
    /// With --expect-motion: each stream needs at least this fraction of --fps
    #[arg(long, default_value_t = 0.9)]
    min_fps_ratio: f64,
    /// The screen is changing during the test, so the frame rate is a hard check
    #[arg(long)]
    expect_motion: bool,
    /// One `lowcast cast` for all sinks (repeated --to), so they can share one capture and
    /// encoder; without it every sink gets its own sender process
    #[arg(long)]
    shared: bool,
    /// Longest allowed gap between two frames
    #[arg(long, default_value_t = 1000.0)]
    max_gap_ms: f64,
    /// Write the full report (all samples) as JSON
    #[arg(long)]
    json: Option<PathBuf>,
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

fn main() {
    let cli = Cli::parse();
    let res = match cli.cmd {
        Cmd::Run(a) => run_cmd(&a),
        Cmd::Scale { max_sinks, run } => scale_cmd(&run, max_sinks),
        Cmd::Selftest => selftest(),
    };
    match res {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("lowcast-bench: could not run: {e:#}");
            std::process::exit(2);
        }
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const START_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const SAMPLE_EVERY: Duration = Duration::from_millis(500);

#[derive(Serialize)]
struct SenderExit {
    index: usize,
    pid: u32,
    /// Seconds after the receiver closed until the sender process ended (None: killed).
    exited_after_s: Option<f64>,
    exit_code: Option<i32>,
    /// Child processes (FFmpeg) still running when the sender was given up on.
    leftover_children: Vec<u32>,
}

#[derive(Serialize)]
struct RunReport {
    sinks: usize,
    shared: bool,
    size: (u32, u32),
    fps: u32,
    seconds: f64,
    codec: Option<&'static str>,
    cast_args: Vec<String>,
    lowcast: String,
    log_dir: String,
    results: Vec<SinkResult>,
    senders: Vec<SenderExit>,
    /// Load averaged over the window in which every stream was running.
    load: Option<Totals>,
    load_window_s: (f64, f64),
    ncpu: usize,
    gpu_status: String,
    processes: BTreeMap<String, usize>,
    failures: Vec<String>,
    passed: bool,
    samples: Vec<sysmon::Sample>,
}

fn default_lowcast() -> PathBuf {
    let name = if cfg!(windows) { "lowcast.exe" } else { "lowcast" };
    std::env::current_exe().map(|p| p.with_file_name(name)).unwrap_or_else(|_| PathBuf::from(name))
}

fn log_tail(path: &Path, lines: usize) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let all: Vec<&str> = text.lines().map(|l| l.rsplit('\r').next().unwrap_or(l).trim_end()).filter(|l| !l.is_empty()).collect();
    all[all.len().saturating_sub(lines)..].join(" | ")
}

fn run_once(a: &RunArgs, n: usize) -> Result<RunReport> {
    if n == 0 {
        bail!("--sinks must be at least 1");
    }
    if a.monitor.is_empty() {
        bail!("--monitor needs at least one index");
    }
    let exe = a.lowcast.clone().unwrap_or_else(default_lowcast);
    if !exe.is_file() {
        bail!("lowcast executable not found at {} (build it with `cargo build --bins`, or pass --lowcast)", exe.display());
    }
    let dir = std::env::temp_dir().join(format!("lowcast-bench-{}-{}", std::process::id(), now_us() / 1000));
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;

    let monitor = Monitor::start(SAMPLE_EVERY);
    let mut sinks = Vec::new();
    for i in 0..n {
        let cfg = SinkCfg {
            index: i,
            w: a.size.0,
            h: a.size.1,
            fps: a.fps,
            measure: Duration::from_secs_f64(a.seconds),
            connect_timeout: CONNECT_TIMEOUT,
            start_timeout: START_TIMEOUT,
            first_frame_timeout: FIRST_FRAME_TIMEOUT,
        };
        let (port, live, h) = sink::spawn(cfg.clone()).context("cannot open a local port for a fake receiver")?;
        sinks.push((cfg, port, live, h));
    }

    let mut children: Vec<(Child, u32, PathBuf)> = Vec::new();
    let groups: Vec<Vec<u16>> = if a.shared { vec![sinks.iter().map(|s| s.1).collect()] } else { sinks.iter().map(|s| vec![s.1]).collect() };
    for (i, ports) in groups.iter().enumerate() {
        let mon = a.monitor[i % a.monitor.len()];
        let log_path = dir.join(format!("sender{i}.log"));
        let log = File::create(&log_path)?;
        let mut cmd = lowcast::command(&exe);
        cmd.arg("cast");
        for port in ports {
            cmd.args(["--to", &format!("127.0.0.1:{port}")]);
        }
        cmd.args(["--once", "--no-audio", "--monitor", &mon.to_string()]);
        if let Some(c) = a.codec {
            cmd.args(["--codec", c.as_str()]);
        }
        cmd.args(&a.cast_arg).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
        match cmd.spawn() {
            Ok(child) => {
                monitor.add_root(child.id());
                children.push((child, mon, log_path));
            }
            Err(e) => {
                for (c, _, _) in children.iter_mut() {
                    let _ = c.kill();
                }
                bail!("cannot start {}: {e}", exe.display());
            }
        }
    }

    // Load is measured only while every stream runs: from the moment all have their first
    // frame until the first one completes its window.
    let t = Instant::now();
    let limit = CONNECT_TIMEOUT + START_TIMEOUT + FIRST_FRAME_TIMEOUT + Duration::from_secs(1);
    while t.elapsed() < limit && !sinks.iter().all(|s| s.2.streaming.load(Ordering::Relaxed) || s.2.done.load(Ordering::Relaxed)) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let ws = monitor.now();
    let t = Instant::now();
    let limit = Duration::from_secs_f64(a.seconds) + Duration::from_secs(10);
    while t.elapsed() < limit
        && !sinks.iter().any(|s| s.2.streaming.load(Ordering::Relaxed) && s.2.done.load(Ordering::Relaxed))
        && !sinks.iter().all(|s| s.2.done.load(Ordering::Relaxed))
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let we = monitor.now();
    let any_streamed = sinks.iter().any(|s| s.2.streaming.load(Ordering::Relaxed));
    let pids: Vec<u32> = children.iter().map(|c| c.0.id()).collect();
    let desc: Vec<Vec<u32>> = pids.iter().map(|p| sysmon::descendants(&[*p])).collect();

    let raws: Vec<(SinkCfg, sink::Raw)> = sinks.into_iter().map(|(cfg, _, _, h)| (cfg, h.join().unwrap_or_default())).collect();
    let closed = Instant::now();

    // Every receiver has closed its connection; a `--once` sender must now exit by itself
    // and take its FFmpeg children with it.
    let mut senders = Vec::new();
    let deadline = closed + Duration::from_secs(5);
    let mut exited: Vec<Option<(f64, Option<i32>)>> = vec![None; children.len()];
    while Instant::now() < deadline && exited.iter().any(|e| e.is_none()) {
        for (k, (c, _, _)) in children.iter_mut().enumerate() {
            if exited[k].is_none() {
                if let Ok(Some(st)) = c.try_wait() {
                    exited[k] = Some((closed.elapsed().as_secs_f64(), st.code()));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Give children a moment to follow their parent out.
    if exited.iter().all(|e| e.is_some()) {
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until && desc.iter().flatten().any(|p| sysmon::is_alive(*p)) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    for (k, (c, _, _)) in children.iter_mut().enumerate() {
        let leftover: Vec<u32> = desc[k].iter().copied().filter(|p| sysmon::is_alive(*p)).collect();
        if exited[k].is_none() {
            let _ = c.kill();
            let _ = c.wait();
        }
        for p in &leftover {
            sysmon::terminate(*p);
        }
        senders.push(SenderExit { index: k, pid: c.id(), exited_after_s: exited[k].map(|e| e.0), exit_code: exited[k].and_then(|e| e.1), leftover_children: leftover });
    }
    let md = monitor.finish();
    let load = if any_streamed { sysmon::totals(&md.samples, ws, we, md.ncpu) } else { None };

    let opts = CheckOpts { codec: a.codec, expect_motion: a.expect_motion, min_fps_ratio: a.min_fps_ratio, max_gap_ms: a.max_gap_ms };
    let mut results = Vec::new();
    let mut failures = Vec::new();
    for (k, (cfg, raw)) in raws.iter().enumerate() {
        let mut r = sink::analyze(raw, cfg, &opts);
        let c = k.min(children.len() - 1); // the sender serving this sink
        r.monitor = Some(children[c].1);
        let s = &senders[c];
        let ok = s.exited_after_s.is_some() && s.leftover_children.is_empty();
        r.checks.push(sink::Check {
            name: "sender_exits_on_close",
            pass: ok,
            detail: match (s.exited_after_s, s.leftover_children.is_empty()) {
                (Some(t), true) => format!("lowcast exited {:.2} s after the receiver closed (code {:?})", t, s.exit_code),
                (Some(_), false) => format!("lowcast exited but left child processes {:?} running (killed)", s.leftover_children),
                (None, _) => "lowcast still running 5 s after the receiver closed (killed)".into(),
            },
        });
        r.passed = r.checks.iter().all(|c| c.pass);
        for c in r.checks.iter().filter(|c| !c.pass) {
            failures.push(format!("sink {k}: {}: {}", c.name, c.detail));
        }
        if !r.passed {
            failures.push(format!("sink {k}: sender log ({}): {}", children[c].2.display(), log_tail(&children[c].2, 6)));
        }
        results.push(r);
    }
    Ok(RunReport {
        sinks: n,
        shared: a.shared,
        size: a.size,
        fps: a.fps,
        seconds: a.seconds,
        codec: a.codec.map(|c| c.as_str()),
        cast_args: a.cast_arg.clone(),
        lowcast: exe.display().to_string(),
        log_dir: dir.display().to_string(),
        passed: failures.is_empty(),
        results,
        senders,
        load,
        load_window_s: (ws, we),
        ncpu: md.ncpu,
        gpu_status: md.gpu_status,
        processes: md.processes,
        failures,
        samples: md.samples,
    })
}

fn fmt_map(m: &BTreeMap<String, f64>, min: f64) -> String {
    let mut v: Vec<(&String, &f64)> = m.iter().filter(|(_, v)| **v >= min).collect();
    v.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap());
    if v.is_empty() {
        return "-".into();
    }
    v.iter().map(|(k, x)| format!("{k} {x:.1}%")).collect::<Vec<_>>().join(", ")
}

fn print_run(r: &RunReport) {
    println!(
        "\n{} sink(s), {}x{} @ {} Hz advertised, {:.1} s window{}, cast args: {:?}",
        r.sinks,
        r.size.0,
        r.size.1,
        r.fps,
        r.seconds,
        r.codec.map(|c| format!(", codec {c}")).unwrap_or_default(),
        r.cast_args
    );
    println!("logs: {}", r.log_dir);
    println!(
        "{:>4} {:>3} {:>5} {:>10} {:>18} {:>6} {:>6} {:>7} {:>4} {:>6} {:>17} {:>7} {:>7}  checks",
        "sink", "mon", "codec", "size", "encoder", "frames", "fps", "Mbit/s", "keys", "gap ms", "lat p50/p95/p99", "avg KB", "key KB"
    );
    for s in &r.results {
        let size = s.size.map(|(w, h)| format!("{w}x{h}")).unwrap_or("-".into());
        let lat = s.latency_ms.as_ref().map(|l| format!("{:.2}/{:.2}/{:.2}", l.p50, l.p95, l.p99)).unwrap_or("-".into());
        let mut enc = s.encoder.clone().unwrap_or("-".into());
        enc.truncate(18);
        println!(
            "{:>4} {:>3} {:>5} {:>10} {:>18} {:>6} {:>6.1} {:>7.2} {:>4} {:>6.0} {:>17} {:>7.1} {:>7}  {}",
            s.index,
            s.monitor.map(|m| m.to_string()).unwrap_or_default(),
            s.codec.unwrap_or("-"),
            size,
            enc,
            s.frames,
            s.fps,
            s.mbps,
            s.keyframes,
            s.max_gap_ms,
            lat,
            s.frame_kb.as_ref().map_or(0.0, |f| f.mean),
            s.key_kb_mean.map(|k| format!("{k:.0}")).unwrap_or("-".into()),
            if s.passed { "PASS".to_string() } else { format!("FAIL ({})", s.checks.iter().filter(|c| !c.pass).map(|c| c.name).collect::<Vec<_>>().join(",")) }
        );
    }
    match &r.load {
        Some(l) => {
            println!("load over {:.1} s ({} samples, {} logical CPUs), processes {:?}:", l.seconds, l.samples, l.ncpu, r.processes);
            println!(
                "  CPU  whole machine {:.1} %; lowcast + children {:.2} % of machine = {:.1} % of one core (peak {:.1} %)",
                l.sys_cpu_pct, l.ours_machine_pct, l.ours_core_pct, l.ours_core_pct_peak
            );
            println!("       by process (% of one core): {}", fmt_map(&l.by_exe_core_pct, 0.0));
            println!("  GPU  ours: {}", fmt_map(&l.gpu.ours, 0.1));
            println!("       ours per adapter (LUID): {}", fmt_map(&l.gpu.ours_by_adapter, 0.1));
            println!("       whole GPU: {}", fmt_map(&l.gpu.sys, 0.5));
        }
        None => println!("load: not measured ({})", r.gpu_status),
    }
    if !r.failures.is_empty() {
        println!("FAILED:");
        for f in &r.failures {
            println!("  {f}");
        }
    } else {
        println!("all hard checks passed");
    }
}

fn write_json<T: Serialize>(path: &Option<PathBuf>, v: &T) -> Result<()> {
    if let Some(p) = path {
        serde_json::to_writer_pretty(File::create(p).with_context(|| format!("cannot write {}", p.display()))?, v)?;
        println!("report: {}", p.display());
    }
    Ok(())
}

fn run_cmd(a: &RunArgs) -> Result<i32> {
    let r = run_once(a, a.sinks)?;
    print_run(&r);
    write_json(&a.json, &r)?;
    Ok(if r.passed { 0 } else { 1 })
}

#[derive(Serialize)]
struct ScaleRow {
    sinks: usize,
    passed: bool,
    fps_min: f64,
    fps_mean: f64,
    mbps_total: f64,
    lat_p95_max_ms: f64,
    cpu_ours_core_pct: f64,
    cpu_ours_machine_pct: f64,
    cpu_sys_pct: f64,
    gpu_ours: BTreeMap<String, f64>,
    gpu_sys: BTreeMap<String, f64>,
}

#[derive(Serialize)]
struct ScaleReport {
    rows: Vec<ScaleRow>,
    scaling: BTreeMap<String, stats::Scaling>,
    runs: Vec<RunReport>,
}

fn scale_cmd(a: &RunArgs, max: usize) -> Result<i32> {
    if max == 0 {
        bail!("--max-sinks must be at least 1");
    }
    let mut runs = Vec::new();
    for n in 1..=max {
        if n > 1 {
            std::thread::sleep(Duration::from_secs(2)); // let the previous FFmpeg processes go
        }
        println!("\n=== {n} of {max} ===");
        let r = run_once(a, n)?;
        print_run(&r);
        runs.push(r);
    }
    let rows: Vec<ScaleRow> = runs
        .iter()
        .map(|r| {
            let fps: Vec<f64> = r.results.iter().map(|s| s.fps).collect();
            let l = r.load.clone().unwrap_or_default();
            ScaleRow {
                sinks: r.sinks,
                passed: r.passed,
                fps_min: fps.iter().copied().fold(f64::INFINITY, f64::min),
                fps_mean: fps.iter().sum::<f64>() / fps.len().max(1) as f64,
                mbps_total: r.results.iter().map(|s| s.mbps).sum(),
                lat_p95_max_ms: r.results.iter().filter_map(|s| s.latency_ms.as_ref().map(|l| l.p95)).fold(0.0, f64::max),
                cpu_ours_core_pct: l.ours_core_pct,
                cpu_ours_machine_pct: l.ours_machine_pct,
                cpu_sys_pct: l.sys_cpu_pct,
                gpu_ours: l.gpu.ours,
                gpu_sys: l.gpu.sys,
            }
        })
        .collect();
    let gpu = |row: &ScaleRow, k: &str| row.gpu_ours.get(k).copied().unwrap_or(0.0);
    let mut metrics: Vec<(String, Vec<f64>)> = vec![
        ("cpu_ours_core_pct".into(), rows.iter().map(|r| r.cpu_ours_core_pct).collect()),
        ("cpu_sys_pct".into(), rows.iter().map(|r| r.cpu_sys_pct).collect()),
        ("mbps_total".into(), rows.iter().map(|r| r.mbps_total).collect()),
    ];
    let mut engines: Vec<String> = rows.iter().flat_map(|r| r.gpu_ours.keys().cloned()).collect();
    engines.sort();
    engines.dedup();
    // Only engine types our processes actually used (always keep VideoEncode for reference).
    engines.retain(|e| e == "VideoEncode" || rows.iter().any(|r| gpu(r, e) >= 0.1));
    for e in &engines {
        metrics.push((format!("gpu_ours_{e}_pct"), rows.iter().map(|r| gpu(r, e)).collect()));
    }

    println!("\n=== scaling, {}x{} @ {} Hz, {:.0} s per run ===", a.size.0, a.size.1, a.fps, a.seconds);
    print!("{:>5} {:>6} {:>8} {:>8} {:>8} {:>11} {:>8}", "sinks", "pass", "fps min", "fps avg", "Mbit/s", "CPU %core", "CPU sys");
    for e in &engines {
        print!(" {:>12}", format!("GPU {}", &e[..e.len().min(8)]));
    }
    println!();
    for r in &rows {
        print!(
            "{:>5} {:>6} {:>8.1} {:>8.1} {:>8.2} {:>11.1} {:>7.1}%",
            r.sinks,
            if r.passed { "yes" } else { "NO" },
            r.fps_min,
            r.fps_mean,
            r.mbps_total,
            r.cpu_ours_core_pct,
            r.cpu_sys_pct
        );
        for e in &engines {
            print!(" {:>11.1}%", gpu(r, e));
        }
        println!();
    }
    let mut scaling = BTreeMap::new();
    if rows.len() >= 2 {
        println!("cost per extra stream (average of each stream after the first; ratio = total / (n x one stream), 1.0 = no sharing):");
        for (name, v) in &metrics {
            let s = stats::scaling(v);
            println!(
                "  {:<28} 1 stream {:>8.2}   +{:>7.2} per extra   marginal {:?}   ratio {}",
                name,
                v[0],
                s.per_extra_stream.unwrap_or(0.0),
                s.marginal.iter().map(|m| (m * 100.0).round() / 100.0).collect::<Vec<_>>(),
                s.vs_independent.map(|x| format!("{x:.2}")).unwrap_or("-".into())
            );
            scaling.insert(name.clone(), s);
        }
    }
    let passed = rows.iter().all(|r| r.passed);
    write_json(&a.json, &ScaleReport { rows, scaling, runs })?;
    Ok(if passed { 0 } else { 1 })
}

fn selftest() -> Result<i32> {
    let mut fails: Vec<String> = Vec::new();
    let mut check = |name: &str, ok: bool, detail: String| {
        println!("[{}] {name}: {detail}", if ok { "PASS" } else { "FAIL" });
        if !ok {
            fails.push(name.to_string());
        }
    };
    let cfg = |index, seconds: f64, connect: u64| SinkCfg {
        index,
        w: 1920,
        h: 1080,
        fps: 60,
        measure: Duration::from_secs_f64(seconds),
        connect_timeout: Duration::from_secs(connect),
        start_timeout: Duration::from_secs(5),
        first_frame_timeout: Duration::from_secs(5),
    };
    let strict = CheckOpts { codec: Some(Codec::H264), expect_motion: true, min_fps_ratio: 0.95, max_gap_ms: 100.0 };

    // 1. A correct 60 fps stream for 2 s, while one thread keeps one core busy: the
    //    measurements must match what the fake sender is known to send.
    let mon = Monitor::start(Duration::from_millis(250));
    mon.add_root(std::process::id());
    let c1 = cfg(0, 2.0, 5);
    let (port, live, h) = sink::spawn(c1.clone())?;
    let sender = std::thread::spawn(move || fake::send(port, 60, Duration::from_secs(6), fake::Fake::Good));
    let t = Instant::now();
    while !live.streaming.load(Ordering::Relaxed) && !live.done.load(Ordering::Relaxed) && t.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let ws = mon.now();
    let spin = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s2 = spin.clone();
    let spinner = std::thread::spawn(move || {
        let mut x = 0u64;
        while !s2.load(Ordering::Relaxed) {
            x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
        }
    });
    while !live.done.load(Ordering::Relaxed) && t.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let we = mon.now();
    spin.store(true, Ordering::Relaxed);
    let _ = spinner.join();
    let raw = h.join().unwrap_or_default();
    let sent = sender.join().ok().and_then(|r| r.ok()).unwrap_or(0);
    let md = mon.finish();
    let r = sink::analyze(&raw, &c1, &strict);
    let failed: Vec<String> = r.checks.iter().filter(|c| !c.pass).map(|c| format!("{}: {}", c.name, c.detail)).collect();
    check("good stream passes every hard check", failed.is_empty(), if failed.is_empty() { format!("{} checks", r.checks.len()) } else { failed.join("; ") });
    check("frame count 120 +-5 %", (114..=126).contains(&r.frames), format!("{} frames in the window ({sent} sent in total)", r.frames));
    check("fps 60 +-5 %", (r.fps - 60.0).abs() <= 3.0, format!("{:.2} fps", r.fps));
    let want_mbps = (fake::au_len(true) + 59 * fake::au_len(false)) as f64 * 8.0 / 1e6;
    check("bit rate matches bytes sent +-5 %", (r.mbps / want_mbps - 1.0).abs() <= 0.05, format!("{:.3} Mbit/s, expected {want_mbps:.3}", r.mbps));
    check(
        "keyframes detected (flag and IDR NAL agree)",
        r.keyframes >= 2 && r.irap_frames == r.keyframes && r.key_flag_mismatch == 0,
        format!("{} flagged, {} IDR, {} mismatches", r.keyframes, r.irap_frames, r.key_flag_mismatch),
    );
    check("SPS size parsed", r.sps_size == Some((1920, 1080)), format!("{:?}", r.sps_size));
    let lat = r.latency_ms.clone();
    check(
        "latency sane on loopback (0 <= p50, p99 < 20 ms)",
        lat.as_ref().is_some_and(|l| l.min >= -1.0 && l.p50 >= 0.0 && l.p99 < 20.0),
        lat.map(|l| format!("p50 {:.3} / p95 {:.3} / p99 {:.3} / max {:.3} ms", l.p50, l.p95, l.p99, l.max)).unwrap_or("none".into()),
    );
    check("max gap ~1 frame (< 50 ms)", r.max_gap_ms < 50.0, format!("{:.1} ms", r.max_gap_ms));
    if cfg!(windows) {
        match sysmon::totals(&md.samples, ws, we, md.ncpu) {
            Some(l) => {
                check(
                    "CPU of a process with one spinning thread is ~one core (70..=200 %)",
                    (70.0..=200.0).contains(&l.ours_core_pct),
                    format!("{:.1} % of one core over {} samples ({:.2} % of {} CPUs)", l.ours_core_pct, l.samples, l.ours_machine_pct, l.ncpu),
                );
                check(
                    "whole-machine CPU includes ours",
                    l.sys_cpu_pct <= 100.0 && l.sys_cpu_pct + 1.0 >= l.ours_machine_pct * 0.8,
                    format!("machine {:.1} %, ours {:.2} %", l.sys_cpu_pct, l.ours_machine_pct),
                );
            }
            None => check("CPU sampled during the window", false, format!("{} samples total", md.samples.len())),
        }
        // Informational: some systems (old drivers, VMs) have no GPU engine counters.
        println!("[INFO] GPU counters: {} ({})", if md.gpu_ok { "available" } else { "unavailable" }, md.gpu_status);
    }

    // 2. A malformed stream: the format checks must catch it.
    let c2 = cfg(1, 1.0, 5);
    let (port, _, h) = sink::spawn(c2.clone())?;
    let snd = std::thread::spawn(move || fake::send(port, 60, Duration::from_secs(4), fake::Fake::Broken));
    let raw = h.join().unwrap_or_default();
    let _ = snd.join();
    let r = sink::analyze(&raw, &c2, &strict);
    let failed: Vec<&str> = r.checks.iter().filter(|c| !c.pass).map(|c| c.name).collect();
    let want = ["first_packet_config", "annexb_start_codes", "keyframe"];
    check(
        "malformed stream is caught",
        want.iter().all(|w| failed.contains(w)) && !failed.contains(&"connected") && !failed.contains(&"start_within_10s"),
        format!("failed checks: {failed:?}"),
    );

    // 3. A 1.5 s pause inside the window: the stall check must fire.
    let c3 = cfg(2, 3.0, 5);
    let (port, _, h) = sink::spawn(c3.clone())?;
    let snd = std::thread::spawn(move || fake::send(port, 60, Duration::from_secs(8), fake::Fake::Stall { after: 30, pause: Duration::from_millis(1500) }));
    let raw = h.join().unwrap_or_default();
    let _ = snd.join();
    let r = sink::analyze(&raw, &c3, &CheckOpts { max_gap_ms: 1000.0, ..strict.clone() });
    let failed: Vec<&str> = r.checks.iter().filter(|c| !c.pass).map(|c| c.name).collect();
    check("stall is caught", failed.contains(&"no_stall") && (1400.0..2000.0).contains(&r.max_gap_ms), format!("max gap {:.0} ms, failed {failed:?}", r.max_gap_ms));

    // 4. Nobody connects: reported as a failed check, not a hang.
    let c4 = cfg(3, 1.0, 1);
    let (_, _, h) = sink::spawn(c4.clone())?;
    let raw = h.join().unwrap_or_default();
    let r = sink::analyze(&raw, &c4, &strict);
    check("missing sender is caught", !r.passed && r.checks.iter().any(|c| c.name == "connected" && !c.pass), raw.end.clone());

    println!("\nselftest: {}", if fails.is_empty() { "all passed".to_string() } else { format!("FAILED {fails:?}") });
    Ok(if fails.is_empty() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses() {
        let c = Cli::try_parse_from([
            "lowcast-bench", "run", "--sinks", "3", "--size", "1280x720", "--fps", "30", "--monitor", "0,1", "--cast-arg", "--encoder", "--cast-arg",
            "nvenc", "--codec", "hevc",
        ])
        .unwrap();
        let Cmd::Run(a) = c.cmd else { panic!() };
        assert_eq!((a.sinks, a.size, a.fps, a.monitor.clone()), (3, (1280, 720), 30, vec![0, 1]));
        assert_eq!(a.cast_arg, vec!["--encoder", "nvenc"]);
        assert_eq!(a.codec, Some(Codec::Hevc));
        assert!(Cli::try_parse_from(["lowcast-bench", "scale", "--max-sinks", "2"]).is_ok());
    }

    /// End to end through real sockets: synthetic sender -> sink -> analysis.
    #[test]
    fn sink_measures_synthetic_stream() {
        let c = SinkCfg {
            index: 0,
            w: 1280,
            h: 720,
            fps: 50,
            measure: Duration::from_millis(600),
            connect_timeout: Duration::from_secs(5),
            start_timeout: Duration::from_secs(5),
            first_frame_timeout: Duration::from_secs(5),
        };
        let (port, _, h) = sink::spawn(c.clone()).unwrap();
        let snd = std::thread::spawn(move || fake::send(port, 50, Duration::from_secs(3), fake::Fake::Good));
        let raw = h.join().unwrap();
        snd.join().unwrap().unwrap();
        let r = sink::analyze(&raw, &c, &CheckOpts { codec: Some(Codec::H264), expect_motion: true, min_fps_ratio: 0.8, max_gap_ms: 200.0 });
        assert!(r.passed, "{:?}", r.checks);
        assert_eq!(r.sps_size, Some((1280, 720)));
        assert!((27..=33).contains(&r.frames), "{} frames", r.frames);
        assert_eq!(r.keyframes, 1);
    }
}
