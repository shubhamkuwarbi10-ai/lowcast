//! LowCast window app: device list with link quality, cast settings, live status.
//! The casting itself is the same engine the command-line program uses.

// No console window behind the app on Windows (release builds; debug keeps it for logs).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app_theme;
use app_theme as theme;

use eframe::egui::{self, Color32, RichText};
use lowcast::capture::{self, Plan};
use lowcast::discovery::{Devices, Watcher};
use lowcast::engine::{self, Event, Settings, Stats};
use lowcast::extend::{Extend, Want};
use lowcast::link::{LinkStats, Prober};
use lowcast::netinfo::{self, LocalNet};
use lowcast::protocol::{Codec, DisplayInfo, NetKind, ReceiverStatus, DEFAULT_PORT};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

fn main() -> eframe::Result {
    // Used by the installer to give shortcuts the app's icon.
    let args: Vec<String> = std::env::args().collect();
    if let [_, flag, path] = args.as_slice() {
        if flag == "--write-icon" {
            if let Err(e) = std::fs::write(path, theme::ico_file()) {
                eprintln!("cannot write {path}: {e}");
                std::process::exit(1);
            }
            return Ok(());
        }
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LowCast")
            .with_icon(theme::icon())
            .with_inner_size([980.0, 660.0])
            .with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native("LowCast", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

// ---------- remembered choices ----------

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
enum Resolution {
    /// Scale up or down to fill the receiver's screen.
    MatchReceiver,
    /// Never scale up (scale down only if the receiver is smaller).
    NoUpscale,
    Max1080,
    Max720,
}

impl Resolution {
    fn label(self) -> &'static str {
        match self {
            Resolution::MatchReceiver => "Match the receiver (scale up or down)",
            Resolution::NoUpscale => "This PC's resolution (never scale up)",
            Resolution::Max1080 => "At most 1080p",
            Resolution::Max720 => "At most 720p (weak Wi-Fi)",
        }
    }
}

/// How a device shows this PC.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
enum Show {
    /// The same picture as one of this PC's screens.
    #[default]
    Mirror,
    /// Its own extra screen (a virtual monitor): drag windows onto it.
    Extend,
    /// The PC's own screens turn off while casting; the device is the only screen.
    Only,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
enum Place {
    Left,
    Right,
    Above,
    Below,
}

impl Place {
    fn label(self) -> &'static str {
        match self {
            Place::Left => "Left of the main screen",
            Place::Right => "Right of the main screen",
            Place::Above => "Above the main screen",
            Place::Below => "Below the main screen",
        }
    }
    fn side(self) -> lowcast::displays::Side {
        match self {
            Place::Left => lowcast::displays::Side::Left,
            Place::Right => lowcast::displays::Side::Right,
            Place::Above => lowcast::displays::Side::Above,
            Place::Below => lowcast::displays::Side::Below,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, Debug)]
#[serde(default)]
struct DeviceDisplay {
    show: Show,
    place: Place,
    /// Size of its virtual screen; None = the device's own resolution.
    size: Option<(u32, u32)>,
}

impl Default for DeviceDisplay {
    fn default() -> Self {
        DeviceDisplay { show: Show::Mirror, place: Place::Right, size: None }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Prefs {
    monitor: u32,
    resolution: Resolution,
    /// 0 = the receiver's refresh rate.
    fps: u32,
    auto_bitrate: bool,
    mbps: f32,
    /// "", "h264" or "hevc".
    codec: String,
    /// "" = automatic, else part of an encoder name (nvenc, qsv, amf, x264...).
    encoder: String,
    audio: bool,
    burst_frames: u32,
    ffmpeg: String,
    /// Receivers added by address (not found automatically).
    manual: Vec<String>,
    last_device: Option<String>,
    /// Show technical details (codec, encoder, link numbers, live charts).
    advanced: bool,
    /// Sound level per device (0-100), by device key. Missing = 100.
    volumes: HashMap<String, u32>,
    /// Devices whose sound is muted (the level is kept for unmuting).
    muted: Vec<String>,
    /// How each device shows this PC, by device key. Missing = mirror.
    displays: HashMap<String, DeviceDisplay>,
}

impl Prefs {
    fn volume(&self, key: &str) -> u32 {
        self.volumes.get(key).copied().unwrap_or(100)
    }
    /// What is actually sent: 0 when muted.
    fn effective_volume(&self, key: &str) -> u32 {
        if self.muted.iter().any(|m| m == key) {
            0
        } else {
            self.volume(key)
        }
    }
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            monitor: 0,
            resolution: Resolution::MatchReceiver,
            fps: 0,
            auto_bitrate: true,
            mbps: 20.0,
            codec: String::new(),
            encoder: String::new(),
            audio: true,
            burst_frames: 8,
            ffmpeg: String::new(),
            manual: Vec::new(),
            last_device: None,
            advanced: false,
            volumes: HashMap::new(),
            muted: Vec::new(),
            displays: HashMap::new(),
        }
    }
}

// ---------- devices ----------

#[derive(Clone, Debug, PartialEq)]
struct Device {
    /// Stable id: the receiver's name, or "ip:port" for one added by hand.
    key: String,
    name: String,
    kind: String,
    display: Option<(u32, u32, u32)>,
    addrs: Vec<SocketAddr>,
    manual: bool,
}

impl Device {
    /// Short type label, drawn as a badge (the bundled font has no device emoji).
    fn badge(&self) -> &'static str {
        match self.kind.as_str() {
            "tv" => "TV",
            "phone" => "PHONE",
            "tablet" => "TABLET",
            "pc" => "PC",
            _ => "DEVICE",
        }
    }
    fn ping_addr(&self) -> Option<SocketAddr> {
        self.addrs.iter().copied().find(|a| a.is_ipv4())
    }
}

fn parse_addr(t: &str) -> Option<SocketAddr> {
    let t = t.trim();
    t.parse::<SocketAddr>().ok().or_else(|| t.parse::<IpAddr>().ok().map(|ip| SocketAddr::new(ip, DEFAULT_PORT)))
}

// ---------- a running cast ----------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    Starting,
    Connecting,
    Casting,
    Retrying,
    Stopped,
}

#[derive(Clone)]
struct CastStatus {
    phase: Phase,
    display: Option<DisplayInfo>,
    sending: Option<((u32, u32), Plan, String)>,
    audio: Option<Result<String, String>>,
    stats: Option<Stats>,
    history: VecDeque<Stats>,
    error: Option<String>,
    attempts: u32,
    /// Restarting only because its extra screen changed (not a connection problem).
    screen_restart: bool,
    /// What the cast waits for, e.g. its extra screen being set up.
    note: Option<String>,
}

struct CastHandle {
    device: Device,
    settings: Settings,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<CastStatus>>,
    started: Instant,
    /// Sound level 0-100; read by the audio sender for every chunk, so changes are instant.
    volume: Arc<AtomicU32>,
    /// Shows its own extra screen (not a mirror of one of the PC's screens).
    virtual_screen: bool,
    thread: Option<JoinHandle<()>>,
}

impl CastHandle {
    fn start(device: Device, settings: Settings, volume: u32, devices: Devices, screen: Option<Arc<Extend>>, ctx: egui::Context) -> Self {
        let virtual_screen = screen.is_some();
        let stop = Arc::new(AtomicBool::new(false));
        let volume = Arc::new(AtomicU32::new(volume));
        let status = Arc::new(Mutex::new(CastStatus {
            phase: Phase::Starting,
            display: None,
            sending: None,
            audio: None,
            stats: None,
            history: VecDeque::new(),
            error: None,
            attempts: 0,
            screen_restart: false,
            note: None,
        }));
        let (st, s2, d2, set2, v2) = (stop.clone(), status.clone(), device.clone(), settings.clone(), volume.clone());
        let thread = std::thread::Builder::new()
            .name("lowcast-cast".into())
            .spawn(move || cast_loop(d2, set2, v2, devices, screen, st, s2, ctx))
            .ok();
        CastHandle { device, settings, stop, status, started: Instant::now(), volume, virtual_screen, thread }
    }

    fn status(&self) -> CastStatus {
        self.status.lock().unwrap().clone()
    }

}

impl Drop for CastHandle {
    fn drop(&mut self) {
        // The session checks the flag every frame and then stops FFmpeg. Wait for that off
        // the UI thread: connecting can take a few seconds to time out.
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            std::thread::spawn(move || t.join());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn cast_loop(device: Device, s: Settings, volume: Arc<AtomicU32>, devices: Devices, screen: Option<Arc<Extend>>, stop: Arc<AtomicBool>, status: Arc<Mutex<CastStatus>>, ctx: egui::Context) {
    let set = |f: &dyn Fn(&mut CastStatus)| {
        f(&mut status.lock().unwrap());
        ctx.request_repaint();
    };
    let mut preferred = None;
    let mut src = None;
    let mut target = None;
    let screen_gen = || screen.as_ref().map(|e| e.generation(&device.key)).unwrap_or(0);
    while !stop.load(Ordering::Relaxed) {
        set(&|c| {
            c.phase = Phase::Connecting;
            c.attempts += 1;
        });
        let mut gen = 0;
        let result = (|| -> anyhow::Result<()> {
            let mut s = s.clone();
            // An extra screen: wait until it exists, then capture it.
            if let Some(e) = &screen {
                set(&|c| c.note = Some("Setting up the extra screen…".into()));
                let a = loop {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    match e.assigned(&device.key) {
                        Some(r) => break r,
                        None => std::thread::sleep(Duration::from_millis(100)),
                    }
                };
                set(&|c| c.note = None);
                gen = screen_gen();
                let a = a.map_err(|e| anyhow::anyhow!("extra screen: {e}"))?;
                if target.as_ref() != Some(&a) {
                    src = None; // other display or size: measure it again
                }
                s.target = Some(a.target);
                target = Some(a);
            }
            let size = match src {
                Some(s) => s,
                None => *src.insert(capture::probe_source_size(&s.capture_opts())?),
            };
            // Look the receiver up again: its address may have changed since it was listed.
            let addrs = if device.manual {
                device.addrs.clone()
            } else {
                devices.list().into_iter().find(|f| f.name == device.name).map(|f| f.addrs).unwrap_or_else(|| device.addrs.clone())
            };
            engine::session(&s, size, &addrs, &mut preferred, &volume, &mut || stop.load(Ordering::Relaxed) || screen_gen() != gen, &mut |ev| {
                let mut c = status.lock().unwrap();
                match ev {
                    Event::Connected { display, .. } => c.display = Some(display),
                    Event::Casting { src, plan, encoder } => {
                        c.sending = Some((src, plan, encoder));
                        c.phase = Phase::Casting;
                        c.error = None;
                        c.screen_restart = false;
                    }
                    Event::Audio(a) => c.audio = Some(a),
                    Event::Stats(st) => {
                        c.stats = Some(st);
                        if c.history.len() >= 60 {
                            c.history.pop_front();
                        }
                        c.history.push_back(st);
                    }
                }
                drop(c);
                ctx.request_repaint();
            })
        })();
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if result.is_ok() && screen.is_some() && screen_gen() != gen {
            // Its screen was moved, resized or recreated: capture it again right away.
            set(&|c| c.screen_restart = true);
            continue;
        }
        let msg = match result {
            Ok(()) => "the session ended".to_string(),
            Err(e) => format!("{e:#}"),
        };
        set(&|c| {
            c.phase = Phase::Retrying;
            c.error = Some(msg.clone());
            c.stats = None;
            c.screen_restart = false;
            c.note = None;
        });
        // Screen size can change (display unplugged, resolution changed): probe again.
        src = None;
        for _ in 0..15 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    set(&|c| c.phase = Phase::Stopped);
}

// ---------- the app ----------

struct App {
    prefs: Prefs,
    ffmpeg: Option<String>,
    watcher: Result<Watcher, String>,
    prober: Option<Prober>,
    local_net: Arc<Mutex<Option<LocalNet>>>,
    /// Screen sizes by monitor index; None while detecting.
    screens: Arc<Mutex<Option<Vec<(u32, u32)>>>>,
    selected: Option<String>,
    add_text: String,
    add_error: Option<String>,
    /// One per device being cast to (several at once is fine: devices showing the same
    /// screen share one encoder).
    casts: Vec<CastHandle>,
    /// Settings changed while casting: restart once they stop changing.
    changed_at: Option<Instant>,
    /// Devices already drawn, so new ones fade in.
    seen: HashSet<String>,
    /// Virtual Display Driver state, checked in the background.
    vdd: Arc<Mutex<lowcast::vdd::Status>>,
    /// Receivers shown as extra screens.
    extend: Arc<Extend>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply(&cc.egui_ctx);
        let prefs: Prefs = cc.storage.and_then(|s| eframe::get_value(s, eframe::APP_KEY)).unwrap_or_default();
        let ctx = cc.egui_ctx.clone();
        let watcher = Watcher::start(move || ctx.request_repaint()).map_err(|e| format!("{e:#}"));

        let local_net = Arc::new(Mutex::new(None));
        let (ln, ctx) = (local_net.clone(), cc.egui_ctx.clone());
        std::thread::spawn(move || loop {
            let n = netinfo::local();
            *ln.lock().unwrap() = Some(n);
            ctx.request_repaint();
            std::thread::sleep(Duration::from_secs(3));
        });

        let mut app = App {
            selected: prefs.last_device.clone(),
            ffmpeg: None,
            prefs,
            watcher,
            prober: Prober::start().ok(),
            local_net,
            screens: Arc::new(Mutex::new(None)),
            add_text: String::new(),
            add_error: None,
            casts: Vec::new(),
            changed_at: None,
            seen: HashSet::new(),
            vdd: Arc::new(Mutex::new(lowcast::vdd::status())),
            extend: Extend::start(),
        };
        {
            let (v, ctx) = (app.vdd.clone(), cc.egui_ctx.clone());
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_secs(4));
                let s = lowcast::vdd::status();
                let mut cur = v.lock().unwrap();
                if *cur != s {
                    *cur = s;
                    ctx.request_repaint();
                }
            });
        }
        app.find_ffmpeg();
        app.detect_screens(&cc.egui_ctx);
        app
    }

    fn find_ffmpeg(&mut self) {
        let given = self.prefs.ffmpeg.trim();
        self.ffmpeg = if !given.is_empty() {
            std::path::Path::new(given).is_file().then(|| given.to_string())
        } else {
            lowcast::find_tool("ffmpeg").map(|p| p.to_string_lossy().into_owned())
        };
    }

    /// Ask FFmpeg for each monitor's size (about half a second each).
    fn detect_screens(&self, ctx: &egui::Context) {
        let Some(ff) = self.ffmpeg.clone() else { return };
        let (out, ctx) = (self.screens.clone(), ctx.clone());
        *out.lock().unwrap() = None;
        std::thread::spawn(move || {
            let mut sizes = Vec::new();
            // Windows/macOS number screens from 0; X11 captures the whole desktop as one.
            let max = if cfg!(target_os = "linux") { 1 } else { 6 };
            for i in 0..max {
                let o = capture::CaptureOpts { ffmpeg: ff.clone(), monitor: i, verbose: false, burst_frames: 8, target: None, skip_static: false };
                match capture::probe_source_size(&o) {
                    Ok(s) => sizes.push(s),
                    Err(_) => break,
                }
            }
            *out.lock().unwrap() = Some(sizes);
            ctx.request_repaint();
        });
    }

    fn devices(&self) -> Vec<Device> {
        let mut v: Vec<Device> = match &self.watcher {
            Ok(w) => w
                .devices
                .list()
                .into_iter()
                .map(|f| Device { key: f.name.clone(), name: f.name, kind: f.kind, display: f.display, addrs: f.addrs, manual: false })
                .collect(),
            Err(_) => Vec::new(),
        };
        for m in &self.prefs.manual {
            let Some(a) = parse_addr(m) else { continue };
            // Already found automatically under its name? Then skip the manual entry.
            if v.iter().any(|d| d.addrs.contains(&a)) {
                continue;
            }
            v.push(Device { key: a.to_string(), name: a.ip().to_string(), kind: String::new(), display: None, addrs: vec![a], manual: true });
        }
        v
    }

    fn settings(&self) -> Option<Settings> {
        let p = &self.prefs;
        Some(Settings {
            ffmpeg: self.ffmpeg.clone()?,
            monitor: p.monitor,
            fps: (p.fps > 0).then_some(p.fps),
            kbps: (!p.auto_bitrate).then_some((p.mbps * 1000.0) as u32),
            codec: match p.codec.as_str() {
                "h264" => Some(Codec::H264),
                "hevc" => Some(Codec::Hevc),
                _ => None,
            },
            max_size: match p.resolution {
                Resolution::Max1080 => Some((1920, 1080)),
                Resolution::Max720 => Some((1280, 720)),
                _ => None,
            },
            upscale: p.resolution == Resolution::MatchReceiver,
            encoder: (!p.encoder.is_empty()).then(|| p.encoder.clone()),
            audio: p.audio,
            audio_device: None,
            burst_frames: p.burst_frames,
            verbose: false,
            target: None,
            skip_static: false,
        })
    }

    fn start_cast(&mut self, d: Device, ctx: &egui::Context) {
        let Some(s) = self.settings() else { return };
        let devices = self.watcher.as_ref().map(|w| w.devices.clone()).unwrap_or_default();
        self.stop_cast(&d.key); // a running cast to this device stops first
        self.prefs.last_device = Some(d.key.clone());
        let vol = self.prefs.effective_volume(&d.key);
        let screen = (self.prefs.displays.get(&d.key).is_some_and(|dd| dd.show != Show::Mirror) && self.vdd_installed()).then(|| self.extend.clone());
        self.casts.push(CastHandle::start(d, s, vol, devices, screen, ctx.clone()));
        self.changed_at = None;
    }

    fn vdd_installed(&self) -> bool {
        matches!(*self.vdd.lock().unwrap(), lowcast::vdd::Status::Installed { .. })
    }

    /// Tell the screen manager which receivers are extra screens right now.
    fn update_screens(&mut self) {
        for k in self.extend.take_reverted() {
            if let Some(dd) = self.prefs.displays.get_mut(&k) {
                dd.show = Show::Extend;
            }
        }
        let want = self
            .casts
            .iter()
            .filter(|c| c.virtual_screen)
            .filter_map(|c| {
                let st = c.status();
                if st.phase == Phase::Stopped {
                    return None;
                }
                let dd = self.prefs.displays.get(&c.device.key).copied().unwrap_or_default();
                let (w, h, hz) = match (dd.size, c.device.display) {
                    (Some((w, h)), d) => (w, h, d.map(|d| d.2).unwrap_or(60)),
                    (None, Some((w, h, hz))) => (w.max(h), w.min(h), hz),
                    (None, None) => (1920, 1080, 60),
                };
                Some(Want {
                    key: c.device.key.clone(),
                    mode: lowcast::vdd::VirtualMode { w, h, hz: if (24..=240).contains(&hz) { hz } else { 60 } },
                    side: dd.place.side(),
                    // The PC's screens stay off only while the device is really showing the
                    // picture: a dropped connection gives them back.
                    only: dd.show == Show::Only && (st.phase == Phase::Casting || st.screen_restart),
                })
            })
            .collect();
        self.extend.set(want);
    }

    fn stop_cast(&mut self, key: &str) {
        self.casts.retain(|c| c.device.key != key);
    }

    /// The running cast to this device, if any.
    fn cast_to(&self, key: &str) -> Option<&CastHandle> {
        self.casts.iter().find(|c| c.device.key == key && c.status().phase != Phase::Stopped)
    }
}

// ---------- small widgets ----------

fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    let g = ui.painter().layout_no_wrap(text.to_string(), egui::FontId::proportional(11.0), Color32::WHITE);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(58.0, 22.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0.0, color);
    ui.painter().galley(rect.center() - g.size() / 2.0, g, Color32::WHITE);
}

/// Four signal bars; None = unknown (grey). Bars fill and empty smoothly; `id` keeps
/// each set's animation apart.
fn bars(ui: &mut egui::Ui, id: impl std::hash::Hash + std::fmt::Debug, n: Option<u8>) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(22.0, 14.0), egui::Sense::hover());
    let level = ui.ctx().animate_value_with_time(egui::Id::unique(("bars", id)), n.unwrap_or(0) as f32, 0.35);
    let color = match n {
        Some(4) => theme::GOOD,
        Some(3) => theme::OKAY,
        Some(2) => theme::WARN,
        Some(_) => theme::BAD,
        None => Color32::GRAY,
    };
    let off = ui.visuals().widgets.inactive.bg_fill;
    for i in 0..4u8 {
        let h = 4.0 + 3.3 * i as f32;
        let x = rect.left() + i as f32 * 5.5;
        let r = egui::Rect::from_min_max(egui::pos2(x, rect.bottom() - h), egui::pos2(x + 4.0, rect.bottom()));
        ui.painter().rect_filled(r, 0.0, theme::mix(off, color, level - i as f32));
    }
    resp
}

/// A dot that breathes while `live` (needs repaints, which the app asks for while casting).
fn pulse_dot(ui: &mut egui::Ui, color: Color32, live: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
    let c = rect.center();
    if live {
        let t = ui.input(|i| i.time) as f32;
        let phase = (t * std::f32::consts::TAU / 1.6).sin() * 0.5 + 0.5;
        ui.painter().circle_filled(c, 3.5 + 2.5 * phase, color.gamma_multiply(0.35 * (1.0 - phase)));
    }
    ui.painter().circle_filled(c, 3.5, color);
}

/// "4K screen", "1080p screen"...: what a non-technical user recognises.
fn simple_screen_name(display: Option<(u32, u32, u32)>) -> Option<String> {
    let (w, h, _) = display?;
    let short = w.min(h);
    Some(match short {
        2160.. => "4K screen".into(),
        1440..=2159 => "1440p screen".into(),
        1080..=1439 => "1080p screen".into(),
        720..=1079 => "720p screen".into(),
        _ => format!("{w}×{h} screen"),
    })
}

fn net_text(kind: NetKind, wifi: &Option<lowcast::protocol::WifiInfo>) -> String {
    match kind {
        NetKind::Ethernet => "Ethernet (wired)".into(),
        NetKind::Wifi => {
            let mut t = "Wi-Fi".to_string();
            if let Some(w) = wifi {
                if let Some(p) = w.signal_pct {
                    t += &format!(" {p}%");
                }
                if let Some(d) = w.rssi_dbm {
                    t += &format!(" ({d} dBm)");
                }
                if let Some(m) = w.link_mbps {
                    t += &format!(", {m} Mbit/s link");
                }
            }
            t
        }
        NetKind::Unknown => "network type unknown".into(),
    }
}

fn link_text(l: &Option<LinkStats>) -> String {
    match l {
        Some(l) if l.answers => format!("{:.0} ms · {:.0}% lost", l.rtt_ms.unwrap_or(0.0), l.loss_pct),
        Some(l) if l.samples >= 4 => "no reply".into(),
        _ => "checking…".into(),
    }
}

/// A small line chart of the last minute.
fn sparkline(ui: &mut egui::Ui, values: &[f64], max: f64, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width().min(260.0), 34.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0.0, ui.visuals().extreme_bg_color);
    if values.len() < 2 || max <= 0.0 {
        return;
    }
    let n = 60.0;
    let pts: Vec<egui::Pos2> = values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let x = rect.right() - (values.len() - 1 - i) as f32 * rect.width() / (n - 1.0);
            let y = rect.bottom() - 2.0 - (v / max).clamp(0.0, 1.0) as f32 * (rect.height() - 4.0);
            egui::pos2(x.max(rect.left()), y)
        })
        .collect();
    // Soft fill under the line, fading towards the bottom.
    let mut mesh = egui::Mesh::default();
    for p in &pts {
        mesh.colored_vertex(*p, color.gamma_multiply(0.28));
        mesh.colored_vertex(egui::pos2(p.x, rect.bottom()), color.gamma_multiply(0.02));
    }
    for i in 0..pts.len() as u32 - 1 {
        let k = i * 2;
        mesh.add_triangle(k, k + 1, k + 2);
        mesh.add_triangle(k + 1, k + 3, k + 2);
    }
    ui.painter().add(egui::Shape::mesh(mesh));
    ui.painter().add(egui::Shape::line(pts, egui::Stroke::new(1.5, color)));
}

/// What will be sent, for the settings preview (same rules as the engine's planner).
fn preview(src: (u32, u32), dev: &Device, p: &Prefs) -> Option<String> {
    let (w, h, hz) = dev.display?;
    let (mut bw, mut bh) = (w.max(h), w.min(h));
    match p.resolution {
        Resolution::Max1080 => (bw, bh) = (bw.min(1920), bh.min(1080)),
        Resolution::Max720 => (bw, bh) = (bw.min(1280), bh.min(720)),
        _ => {}
    }
    let (tw, th) = if p.resolution == Resolution::MatchReceiver { lowcast::plan::fill(src.0, src.1, bw, bh) } else { lowcast::plan::fit(src.0, src.1, bw, bh) };
    let fps = if p.fps == 0 { hz } else { p.fps };
    let how = if tw > src.0 {
        "scaled up"
    } else if tw < src.0 {
        "scaled down"
    } else {
        "no scaling"
    };
    Some(format!("Sends {tw}×{th} at {fps} fps (screen {}×{}, {how})", src.0, src.1))
}

// ---------- drawing ----------

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.prefs);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = &ui.ctx().clone();
        // Link stats and network status change without events: refresh twice a second.
        ctx.request_repaint_after(Duration::from_millis(500));
        // The "live" dots breathe: about 30 redraws a second, only while casting.
        if self.casts.iter().any(|c| c.status().phase == Phase::Casting) {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        let devices = self.devices();
        // A cast measures the screen each time it connects; keep the Screen list in step
        // (resolution changed or a display unplugged since the app started).
        for c in self.casts.iter().filter(|c| !c.virtual_screen) {
            if let Some((src, _, _)) = c.status().sending {
                if let Some(list) = self.screens.lock().unwrap().as_mut() {
                    if let Some(slot) = list.get_mut(c.settings.monitor as usize) {
                        *slot = src;
                    }
                }
            }
        }
        if let Some(p) = &self.prober {
            p.set_targets(devices.iter().filter_map(|d| d.ping_addr()).collect());
        }
        let prober = self.prober.clone();
        let link = move |d: &Device| -> Option<LinkStats> { prober.as_ref().zip(d.ping_addr()).and_then(|(p, a)| p.stats(&a)) };

        // Stopped casts (their device vanished and the user left it) are dropped.
        self.casts.retain(|c| c.status().phase != Phase::Stopped);
        self.update_screens();
        // Settings edited while casting: restart with them after a short pause.
        if let Some(s) = self.settings() {
            let stale: Vec<Device> = self.casts.iter().filter(|c| c.settings != s).map(|c| c.device.clone()).collect();
            if stale.is_empty() {
                self.changed_at = None;
            } else if self.changed_at.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(800) {
                for d in stale {
                    self.start_cast(d, ctx);
                }
            }
        }

        // "Only this device" switched the PC's screens off: keep it, or it reverts by itself.
        if let Some(left) = self.extend.only_countdown() {
            ctx.request_repaint_after(Duration::from_millis(250));
            egui::Panel::top("keep").show(ui, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Your PC's screens are off. Keep it this way? Going back in {} s.", left.as_secs() + 1)).color(theme::WARN).strong());
                    if ui.button("Keep").clicked() {
                        self.extend.keep();
                    }
                    if ui.button("Go back now").clicked() {
                        for dd in self.prefs.displays.values_mut().filter(|dd| dd.show == Show::Only) {
                            dd.show = Show::Extend;
                        }
                    }
                });
                ui.add_space(6.0);
            });
        }
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading(RichText::new("Low").strong());
                ui.add_space(-ui.spacing().item_spacing.x);
                ui.heading(RichText::new("Cast").strong().color(theme::ACCENT2));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.toggle_value(&mut self.prefs.advanced, "Advanced")
                        .on_hover_text("Show technical details: codec, encoder, bitrate, link numbers and live charts.");
                    ui.add_space(12.0);
                    let adv = self.prefs.advanced;
                    let n = self.local_net.lock().unwrap().clone();
                    match n {
                        None => {
                            ui.label("This PC: checking network…");
                        }
                        Some(n) if !adv => {
                            let pct = n.wifi.as_ref().and_then(|w| w.signal_pct);
                            let b = match n.kind {
                                NetKind::Ethernet => Some(4),
                                _ => pct.map(netinfo::bars_from_pct),
                            };
                            ui.label(match n.kind {
                                NetKind::Wifi => "Wi-Fi",
                                NetKind::Ethernet => "Wired",
                                NetKind::Unknown => "Network",
                            });
                            bars(ui, "pc", b);
                            ui.label(RichText::new("This PC:").weak());
                        }
                        Some(n) => {
                            let pct = n.wifi.as_ref().and_then(|w| w.signal_pct);
                            let txt = match n.kind {
                                NetKind::Wifi => format!("Wi-Fi{}{}", n.name.as_ref().map(|s| format!(" \"{s}\"")).unwrap_or_default(), pct.map(|p| format!(" · {p}%")).unwrap_or_default()),
                                NetKind::Ethernet => format!("Ethernet{}", n.link_mbps.map(|m| format!(" · {m} Mbit/s")).unwrap_or_default()),
                                NetKind::Unknown => "network type unknown".into(),
                            };
                            let link = n.wifi.as_ref().and_then(|w| w.link_mbps).map(|m| format!(" · {m} Mbit/s link")).unwrap_or_default();
                            ui.label(format!("{txt}{link}"));
                            let b = match n.kind {
                                NetKind::Ethernet => Some(4),
                                _ => pct.map(netinfo::bars_from_pct),
                            };
                            bars(ui, "pc", b).on_hover_text(
                                "This PC's own connection.\nWi-Fi: signal from Windows (the taskbar's bars). The radio link rate is the most it could \
                                 send; real throughput is usually half or less.",
                            );
                            ui.label(RichText::new("This PC:").weak());
                        }
                    }
                });
            });
            if self.ffmpeg.is_none() {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(theme::BAD, "FFmpeg was not found. Install it (Windows: winget install Gyan.FFmpeg) or paste the path to ffmpeg here:");
                    if ui.text_edit_singleline(&mut self.prefs.ffmpeg).lost_focus() {
                        self.find_ffmpeg();
                        self.detect_screens(ctx);
                    }
                    if ui.button("Look again").clicked() {
                        self.find_ffmpeg();
                        self.detect_screens(ctx);
                    }
                });
            }
            ui.add_space(4.0);
            let r = ui.max_rect();
            theme::gradient_strip(ui, egui::Rect::from_min_max(egui::pos2(r.left() - 8.0, r.bottom() + 1.0), egui::pos2(r.right() + 8.0, r.bottom() + 3.0)));
        });

        egui::Panel::left("devices").resizable(true).default_size(330.0).min_size(260.0).show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                theme::heading(ui, "Devices");
                if devices.is_empty() {
                    ui.spinner();
                }
            });
            if let Err(e) = &self.watcher {
                ui.colored_label(theme::BAD, format!("Automatic discovery is off: {e}"));
            }
            ui.add_space(4.0);
            let casting: Vec<String> = self.casts.iter().filter(|c| c.status().phase != Phase::Stopped).map(|c| c.device.key.clone()).collect();
            let mut toggle: Option<Device> = None;
            let mut remove = None;
            egui::ScrollArea::vertical().auto_shrink([false, true]).max_height(ui.available_height() - 90.0).show(ui, |ui| {
                if devices.is_empty() {
                    ui.label(RichText::new("Searching… Open the LowCast app on your TV or phone, on the same network.").weak());
                }
                for d in &devices {
                    let sel = self.selected.as_deref() == Some(d.key.as_str());
                    let l = link(d);
                    let id = egui::Id::unique(("card", &d.key));
                    // New devices fade and slide in: the first frame animates from 0.
                    let appear = ctx.animate_bool_with_time(id.with("in"), !self.seen.insert(d.key.clone()), 0.35);
                    let hovered = ctx.read_response(id).is_some_and(|r| r.hovered());
                    let hov = ctx.animate_bool_with_time(id.with("hover"), hovered, 0.12);
                    let pick = ctx.animate_bool_with_time(id.with("sel"), sel, 0.2);
                    let kind = theme::kind_color(&d.kind);
                    ui.add_space((1.0 - appear) * 10.0);
                    let bg = ui.painter().add(egui::Shape::Noop);
                    let resp = egui::Frame::new()
                        .inner_margin(egui::Margin { left: 10, right: 8, top: 7, bottom: 7 })
                        .show(ui, |ui| {
                            ui.multiply_opacity(appear);
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                badge(ui, d.badge(), kind);
                                ui.vertical(|ui| {
                                    ui.horizontal(|ui| {
                                        // A real widget (not just a click on the card) so screen readers and
                                        // UI automation can pick a device too.
                                        if ui.selectable_label(sel, RichText::new(&d.name).strong()).clicked() {
                                            self.selected = Some(d.key.clone());
                                        }
                                        if casting.contains(&d.key) {
                                            pulse_dot(ui, theme::GOOD, true);
                                            ui.label(RichText::new("CASTING").color(theme::GOOD).small().strong());
                                        } else if l.as_ref().and_then(|l| l.remote.as_ref()).is_some_and(|r| r.busy) {
                                            ui.label(RichText::new("in use").weak().small());
                                        }
                                    });
                                    if self.prefs.advanced {
                                        let disp = d.display.map(|(w, h, f)| format!("{w}×{h} · {f} Hz · ")).unwrap_or_default();
                                        let ip = d.ping_addr().or(d.addrs.first().copied()).map(|a| a.ip().to_string()).unwrap_or_default();
                                        ui.label(RichText::new(format!("{disp}{ip}")).weak().small());
                                        let remote: Option<ReceiverStatus> = l.as_ref().and_then(|l| l.remote.clone());
                                        let net = remote.map(|r| net_text(r.net, &r.wifi)).unwrap_or_else(|| "connection type not reported".into());
                                        ui.label(RichText::new(net).small());
                                    } else if let Some(t) = simple_screen_name(d.display) {
                                        ui.label(RichText::new(t).weak().small());
                                    }
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    // Each device casts on its own: several can run at once.
                                    let on = casting.contains(&d.key);
                                    let b = egui::Button::new(RichText::new(if on { "Stop" } else { "Cast" }).color(Color32::WHITE))
                                        .fill(if on { theme::BAD } else { theme::ACCENT })
                                        .min_size(egui::vec2(52.0, 24.0));
                                    if ui.add_enabled(self.ffmpeg.is_some(), b).clicked() {
                                        toggle = Some(d.clone());
                                    }
                                    if d.manual && ui.small_button("Remove").clicked() {
                                        remove = Some(d.key.clone());
                                    }
                                    ui.vertical(|ui| {
                                        bars(ui, &d.key, l.as_ref().and_then(|l| l.bars())).on_hover_text(
                                            "Link to this device, from UDP pings twice a second:\nround-trip time and lost replies over the last 10 s.\n\
                                             4 bars: under 6 ms and no loss. Does not measure spare bandwidth.",
                                        );
                                        if self.prefs.advanced {
                                            ui.label(RichText::new(link_text(&l)).small());
                                        }
                                    });
                                });
                            });
                        })
                        .response;
                    let resp = ui.interact(resp.rect, id, egui::Sense::click());
                    let v = ui.visuals();
                    let base = theme::mix(v.faint_bg_color, v.widgets.hovered.bg_fill, hov);
                    let fill = theme::mix(base, theme::mix(base, kind, 0.22), pick).gamma_multiply(appear);
                    let r = resp.rect;
                    ui.painter().set(bg, egui::Shape::rect_filled(r, 0.0, fill));
                    let edge = egui::Rect::from_min_max(r.left_top(), egui::pos2(r.left() + 3.0 * pick.max(hov * 0.5), r.bottom()));
                    ui.painter().rect_filled(edge, 0.0, kind.gamma_multiply(appear));
                    if resp.clicked() {
                        self.selected = Some(d.key.clone());
                    }
                    if resp.double_clicked() && self.ffmpeg.is_some() {
                        toggle = Some(d.clone());
                    }
                    ui.add_space(2.0);
                }
            });
            if let Some(d) = toggle {
                self.selected = Some(d.key.clone());
                if casting.contains(&d.key) {
                    self.stop_cast(&d.key);
                } else {
                    self.start_cast(d, ctx);
                }
            }
            if let Some(k) = remove {
                self.prefs.manual.retain(|m| parse_addr(m).map(|a| a.to_string()) != Some(k.clone()));
            }
            ui.separator();
            ui.label("Not listed? Add it by IP address:");
            ui.horizontal(|ui| {
                let r = ui.add(egui::TextEdit::singleline(&mut self.add_text).hint_text("192.168.1.20").desired_width(170.0));
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Add").clicked() || enter {
                    match parse_addr(&self.add_text) {
                        Some(a) => {
                            if !self.prefs.manual.iter().any(|m| parse_addr(m) == Some(a)) {
                                self.prefs.manual.push(a.to_string());
                            }
                            self.selected = Some(a.to_string());
                            self.add_text.clear();
                            self.add_error = None;
                        }
                        None => self.add_error = Some("That is not an IP address.".into()),
                    }
                }
            });
            if let Some(e) = &self.add_error {
                ui.colored_label(theme::BAD, e);
            }
        });

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let sel = devices.iter().find(|d| Some(&d.key) == self.selected.as_ref()).cloned();
                self.cast_controls(ui, ctx, sel.as_ref());
                ui.add_space(10.0);
                self.status_panel(ui, sel.as_ref(), &link);
                ui.add_space(10.0);
                self.settings_panel(ui, ctx, sel.as_ref());
            });
        });
    }
}

impl App {
    fn cast_controls(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, sel: Option<&Device>) {
        let n = self.casts.len();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            match sel {
                Some(s) => ui.heading(&s.name),
                None if n > 0 => ui.heading(format!("Casting to {n} device{}", if n == 1 { "" } else { "s" })),
                None => ui.heading("Pick a device on the left"),
            };
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let big = |t: &str, fill: Color32| egui::Button::new(RichText::new(t).size(17.0).color(Color32::WHITE)).fill(fill).min_size(egui::vec2(170.0, 36.0));
            let can = self.ffmpeg.is_some();
            if let Some(s) = sel {
                if self.cast_to(&s.key).is_some() {
                    if ui.add(big(&format!("Stop casting to {}", s.name), theme::BAD)).clicked() {
                        self.stop_cast(&s.key);
                    }
                } else if ui.add_enabled(can, big(&format!("Cast to {}", s.name), theme::ACCENT)).clicked() {
                    self.start_cast(s.clone(), ctx);
                }
            }
            if n > 1 && ui.add(big("Stop all", theme::BAD)).clicked() {
                self.casts.clear();
            }
        });
        if n > 0 {
            let names: Vec<String> = self.casts.iter().map(|c| c.device.name.clone()).collect();
            ui.label(RichText::new(format!("Casting to: {}", names.join(", "))).weak().small());
        }
        // Volume and how the picked device shows this PC; remembered per device.
        if let Some(d) = sel {
            ui.add_space(8.0);
            self.volume_row(ui, d);
            ui.add_space(8.0);
            self.display_row(ui, ctx, d);
        }
    }

    fn display_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, d: &Device) {
        use lowcast::vdd::Status;
        let before = self.prefs.displays.get(&d.key).copied().unwrap_or_default();
        let mut dd = before;
        let vdd = self.vdd.lock().unwrap().clone();
        let virtual_ok = matches!(vdd, Status::Installed { .. });
        ui.horizontal(|ui| {
            ui.label("Show on this device");
            ui.radio_value(&mut dd.show, Show::Mirror, format!("Same as Screen {}", self.prefs.monitor + 1))
                .on_hover_text("Mirror: the device shows the same picture as that screen.");
            ui.add_enabled_ui(virtual_ok, |ui| {
                ui.radio_value(&mut dd.show, Show::Extend, "An extra screen")
                    .on_hover_text("Extend: the device becomes another monitor. Drag windows onto it.");
                ui.radio_value(&mut dd.show, Show::Only, "Only this device")
                    .on_hover_text("This PC's own screens switch off while casting; they come back when you stop.");
            });
        });
        match vdd {
            Status::NotSupported => {
                ui.label(RichText::new("Extra screens work on Windows for now.").weak().small());
            }
            Status::NotInstalled => {
                ui.label(RichText::new("Extra screens need the free Virtual Display Driver (installed once, with administrator approval).").weak().small());
            }
            Status::Installed { .. } => {}
        }
        if dd.show != Show::Mirror {
            ui.horizontal(|ui| {
                ui.label("Screen size");
                let own = d.display.map(|(w, h, _)| (w.max(h), w.min(h)));
                let name = |sz: Option<(u32, u32)>| match (sz, own) {
                    (None, Some((w, h))) => format!("The device's own ({w}×{h})"),
                    (None, None) => "The device's own".to_string(),
                    (Some((w, h)), _) => format!("{w}×{h}"),
                };
                egui::ComboBox::from_id_salt(("vsize", &d.key)).selected_text(name(dd.size)).show_ui(ui, |ui| {
                    for sz in [None, Some((3840, 2160)), Some((2560, 1440)), Some((1920, 1080)), Some((1280, 720))] {
                        ui.selectable_value(&mut dd.size, sz, name(sz));
                    }
                });
                if dd.show == Show::Extend {
                    egui::ComboBox::from_id_salt(("vplace", &d.key)).selected_text(dd.place.label()).show_ui(ui, |ui| {
                        for p in [Place::Right, Place::Left, Place::Above, Place::Below] {
                            ui.selectable_value(&mut dd.place, p, p.label());
                        }
                    });
                    if ui.button("Arrange in Windows").on_hover_text("Open Windows display settings to drag the screens around").clicked() {
                        let _ = lowcast::command("cmd").args(["/C", "start", "ms-settings:display"]).spawn();
                    }
                }
            });
            if dd.show == Show::Only {
                ui.label(
                    RichText::new("Your PC's screen switches off while casting. It comes back when you stop, if the connection drops, or after 15 s unless you press Keep.")
                        .color(theme::WARN)
                        .small(),
                );
            }
        }
        if dd != before {
            self.prefs.displays.insert(d.key.clone(), dd);
            if self.cast_to(&d.key).is_some() {
                self.start_cast(d.clone(), ctx);
            }
        }
    }

    fn volume_row(&mut self, ui: &mut egui::Ui, d: &Device) {
        ui.horizontal(|ui| {
            if !self.prefs.audio {
                ui.label(RichText::new("Sound is off. Turn it on under Settings.").weak());
                return;
            }
            ui.label(format!("Volume on {}", d.name));
            let muted = self.prefs.muted.contains(&d.key);
            let mut v = self.prefs.volume(&d.key);
            if ui.add_enabled(!muted, egui::Slider::new(&mut v, 0..=100).suffix("%")).changed() {
                self.prefs.volumes.insert(d.key.clone(), v);
            }
            let mut m = muted;
            if ui.toggle_value(&mut m, "Mute").changed() {
                if m {
                    self.prefs.muted.push(d.key.clone());
                } else {
                    self.prefs.muted.retain(|k| k != &d.key);
                }
            }
        });
        if let Some(c) = self.casts.iter().find(|c| c.device.key == d.key) {
            c.volume.store(self.prefs.effective_volume(&d.key), Ordering::Relaxed);
        }
    }

    /// Live status of the picked device's cast (or the only cast).
    fn status_panel(&self, ui: &mut egui::Ui, sel: Option<&Device>, link: &dyn Fn(&Device) -> Option<LinkStats>) {
        let c = match sel {
            Some(d) => self.casts.iter().find(|c| c.device.key == d.key),
            None if self.casts.len() == 1 => self.casts.first(),
            None => None,
        };
        let Some(c) = c else { return };
        let st = c.status();
        if st.phase == Phase::Stopped {
            return;
        }
        // Fade and slide in for each new cast (the handle's start time keys the animation).
        let id = egui::Id::unique(("status-in", c.started));
        let first = ui.ctx().memory_mut(|m| {
            let first = m.data.get_temp::<bool>(id.with("seen")).is_none();
            m.data.insert_temp(id.with("seen"), true);
            first
        });
        let shown = ui.ctx().animate_bool_with_time(id, !first, 0.3);
        ui.add_space((1.0 - shown) * 14.0);
        let note = st.note.clone();
        let (txt, color) = match st.phase {
            Phase::Starting | Phase::Connecting if note.is_some() => (note.as_deref().unwrap_or_default(), theme::WARN),
            Phase::Starting | Phase::Connecting if st.attempts <= 1 || st.screen_restart => ("Connecting…", theme::WARN),
            Phase::Starting | Phase::Connecting => ("Reconnecting…", theme::WARN),
            Phase::Casting => ("Live", theme::GOOD),
            Phase::Retrying => ("Connection lost, retrying…", theme::BAD),
            Phase::Stopped => ("Stopped", Color32::GRAY),
        };
        let tint = ui.ctx().animate_value_with_time(egui::Id::unique("status-tint"), if st.phase == Phase::Casting { 1.0 } else { 0.0 }, 0.4);
        let edge_color = theme::mix(theme::WARN, theme::GOOD, tint);
        let bg = ui.painter().add(egui::Shape::Noop);
        let inner = egui::Frame::new().inner_margin(egui::Margin { left: 14, right: 10, top: 10, bottom: 10 }).show(ui, |ui| {
            ui.multiply_opacity(shown);
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                pulse_dot(ui, color, st.phase == Phase::Casting);
                ui.label(RichText::new(txt).color(color).strong().size(16.0));
            });
            if let Some(e) = &st.error {
                ui.label(RichText::new(e).small().color(theme::mix(theme::BAD, Color32::WHITE, 0.25)));
            }
            if !self.prefs.advanced {
                if let Some((_, p, _)) = &st.sending {
                    ui.label(format!("{}×{} at {} fps", p.w, p.h, p.fps));
                }
                if let Some(Err(e)) = &st.audio {
                    ui.label(RichText::new(format!("No sound: {e}")).weak());
                }
                return;
            }
            if let Some((src, p, enc)) = &st.sending {
                let size = if (p.w, p.h) == *src {
                    format!("{}×{} (no scaling)", p.w, p.h)
                } else {
                    let how = if p.w > src.0 { "scaled up" } else { "scaled down" };
                    format!("{}×{} ({how} from {}×{})", p.w, p.h, src.0, src.1)
                };
                ui.label(format!(
                    "Sending {size} at {} fps · {} · encoder: {} · target {:.1} Mbit/s",
                    p.fps,
                    if p.codec == Codec::H264 { "H.264" } else { "HEVC" },
                    enc,
                    p.kbps as f64 / 1000.0
                ));
            }
            if let Some(d) = &st.display {
                ui.label(RichText::new(format!("Receiver screen: {}×{} @ {} Hz", d.w, d.h, d.fps)).weak());
            }
            match &st.audio {
                Some(Ok(a)) => {
                    ui.label(RichText::new(format!("Sound: {a}")).weak());
                }
                Some(Err(e)) => {
                    ui.label(RichText::new(format!("Sound off: {e}")).weak());
                }
                None => {}
            }
            ui.add_space(6.0);
            let l = link(&c.device);
            let s = st.stats.unwrap_or_default();
            // Numbers glide to each new once-a-second reading instead of jumping.
            let glide = |name: &str, v: f64| ui.ctx().animate_value_with_time(egui::Id::unique(("glide", name)), v as f32, 0.6) as f64;
            let (g_fps, g_mb, g_wait) = (glide("fps", s.fps), glide("mb", s.video_mbps + s.audio_mbps), glide("wait", s.net_wait_pct));
            egui::Grid::new("live").num_columns(3).spacing([18.0, 6.0]).show(ui, |ui| {
                let fps: Vec<f64> = st.history.iter().map(|h| h.fps).collect();
                let target = st.sending.as_ref().map(|x| x.1.fps as f64).unwrap_or(60.0);
                ui.label("Frame rate");
                ui.label(RichText::new(format!("{g_fps:.0} fps")).strong());
                sparkline(ui, &fps, target * 1.1, theme::ACCENT2);
                ui.end_row();

                let mb: Vec<f64> = st.history.iter().map(|h| h.video_mbps + h.audio_mbps).collect();
                let peak = mb.iter().cloned().fold(1.0, f64::max);
                ui.label("Data rate");
                ui.label(RichText::new(format!("{g_mb:.1} Mbit/s")).strong());
                sparkline(ui, &mb, peak * 1.2, theme::VIOLET);
                ui.end_row();

                let wait: Vec<f64> = st.history.iter().map(|h| h.net_wait_pct).collect();
                ui.label("Network wait").on_hover_text(
                    "Share of time spent waiting for the network to accept data.\nNear 0% is healthy. Above ~20% the link is slower than \
                     the stream: lower the bitrate or resolution, or move closer to the router.",
                );
                let wc = if s.net_wait_pct < 10.0 { theme::GOOD } else if s.net_wait_pct < 30.0 { theme::WARN } else { theme::BAD };
                ui.label(RichText::new(format!("{g_wait:.0}%")).strong().color(wc));
                sparkline(ui, &wait, 100.0, wc);
                ui.end_row();

                ui.label("Round trip");
                ui.horizontal(|ui| {
                    bars(ui, ("status", &c.device.key), l.as_ref().and_then(|l| l.bars()));
                    ui.label(RichText::new(link_text(&l)).strong());
                });
                ui.label("");
                ui.end_row();

                if let Some(r) = l.as_ref().and_then(|l| l.remote.clone()) {
                    ui.label("Receiver network");
                    ui.label(net_text(r.net, &r.wifi));
                    ui.label("");
                    ui.end_row();
                }
            });
        });
        let r = inner.response.rect;
        let v = ui.visuals();
        ui.painter().set(bg, egui::Shape::rect_filled(r, 0.0, theme::mix(v.panel_fill, v.faint_bg_color, shown)));
        let edge = egui::Rect::from_min_max(r.left_top(), egui::pos2(r.left() + 4.0, r.top() + r.height() * shown));
        ui.painter().rect_filled(edge, 0.0, edge_color);
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, sel: Option<&Device>) {
        theme::heading(ui, "Settings");
        if !self.casts.is_empty() {
            ui.label(RichText::new("Changes apply to the running cast after a second (it restarts briefly).").weak().small());
        }
        ui.add_space(4.0);
        let screens = self.screens.lock().unwrap().clone();
        egui::Grid::new("settings").num_columns(2).spacing([16.0, 10.0]).striped(false).show(ui, |ui| {
            ui.label("Screen");
            ui.horizontal(|ui| {
                match &screens {
                    None if self.ffmpeg.is_some() => {
                        ui.spinner();
                        ui.label("Detecting screens…");
                    }
                    None => {
                        ui.label("needs FFmpeg");
                    }
                    Some(list) => {
                        let name = |i: u32| match list.get(i as usize) {
                            Some((w, h)) => format!("Screen {} — {w}×{h}", i + 1),
                            None => format!("Screen {}", i + 1),
                        };
                        egui::ComboBox::from_id_salt("screen").selected_text(name(self.prefs.monitor)).width(220.0).show_ui(ui, |ui| {
                            for i in 0..list.len().max(1) as u32 {
                                ui.selectable_value(&mut self.prefs.monitor, i, name(i));
                            }
                        });
                    }
                }
                if ui.small_button("Detect again").on_hover_text("Look for screens again (after plugging one in)").clicked() {
                    self.detect_screens(ctx);
                }
            });
            ui.end_row();

            ui.label("Resolution");
            ui.vertical(|ui| {
                egui::ComboBox::from_id_salt("res").selected_text(self.prefs.resolution.label()).width(300.0).show_ui(ui, |ui| {
                    for r in [Resolution::MatchReceiver, Resolution::NoUpscale, Resolution::Max1080, Resolution::Max720] {
                        ui.selectable_value(&mut self.prefs.resolution, r, r.label());
                    }
                });
                let src = screens.as_ref().and_then(|l| l.get(self.prefs.monitor as usize).copied());
                if !self.prefs.advanced {
                    return;
                }
                if let (Some(src), Some(d)) = (src, sel) {
                    if let Some(t) = preview(src, d, &self.prefs) {
                        ui.label(RichText::new(t).weak().small());
                    }
                }
                if self.prefs.resolution == Resolution::MatchReceiver {
                    ui.label(
                        RichText::new("Scaling up adds data but no detail; it helps when the TV's own scaler is soft. Limited to what the receiver can decode.")
                            .weak()
                            .small(),
                    );
                }
            });
            ui.end_row();

            ui.label("Frame rate");
            ui.vertical(|ui| {
                let hz = sel.and_then(|d| d.display).map(|d| d.2);
                let auto = match hz {
                    Some(h) => format!("Same as the receiver ({h} Hz)"),
                    None => "Same as the receiver".into(),
                };
                let text = |f: u32| if f == 0 { auto.clone() } else { format!("{f} fps") };
                egui::ComboBox::from_id_salt("fps").selected_text(text(self.prefs.fps)).width(220.0).show_ui(ui, |ui| {
                    for f in [0, 24, 30, 48, 60, 90, 120, 144] {
                        ui.selectable_value(&mut self.prefs.fps, f, text(f));
                    }
                });
                if !self.prefs.advanced {
                    return;
                }
                if let Some(h) = hz.filter(|h| self.prefs.fps > *h) {
                    ui.label(RichText::new(format!("Above the receiver's {h} Hz: the extra frames cannot be shown.")).weak().small());
                }
                if (1..=30).contains(&self.prefs.fps) {
                    ui.label(RichText::new("Lower rates save bandwidth but add up to one frame of delay (33 ms at 30 fps).").weak().small());
                }
            });
            ui.end_row();

            ui.label("Sound");
            ui.checkbox(&mut self.prefs.audio, "Send this PC's sound");
            ui.end_row();

            // The technical rows fade in and out with the Advanced switch.
            let adv = ui.ctx().animate_bool_with_time(egui::Id::unique("advanced-rows"), self.prefs.advanced, 0.25);
            if adv <= 0.0 {
                return;
            }
            ui.multiply_opacity(adv);

            ui.label("Bitrate");
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.prefs.auto_bitrate, "Automatic");
                ui.add_enabled(!self.prefs.auto_bitrate, egui::Slider::new(&mut self.prefs.mbps, 2.0..=80.0).suffix(" Mbit/s").step_by(1.0));
            });
            ui.end_row();

            ui.label("Codec");
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.prefs.codec, String::new(), "Automatic");
                ui.radio_value(&mut self.prefs.codec, "h264".into(), "H.264");
                ui.radio_value(&mut self.prefs.codec, "hevc".into(), "HEVC (less data)");
            });
            ui.end_row();

            ui.label("Encoder");
            let encs: &[(&str, &str)] = if cfg!(windows) {
                &[("", "Automatic (fastest that works)"), ("nvenc", "NVIDIA (NVENC)"), ("qsv", "Intel (Quick Sync)"), ("amf", "AMD (AMF)"), ("x264", "CPU (x264, slow)")]
            } else if cfg!(target_os = "macos") {
                &[("", "Automatic"), ("videotoolbox", "Apple (VideoToolbox)"), ("x264", "CPU (x264, slow)")]
            } else {
                &[("", "Automatic"), ("nvenc", "NVIDIA (NVENC)"), ("vaapi", "Intel/AMD (VA-API)"), ("qsv", "Intel (Quick Sync)"), ("x264", "CPU (x264, slow)")]
            };
            let cur = encs.iter().find(|e| e.0 == self.prefs.encoder).map(|e| e.1).unwrap_or("Automatic");
            egui::ComboBox::from_id_salt("enc").selected_text(cur).width(220.0).show_ui(ui, |ui| {
                for (k, v) in encs {
                    ui.selectable_value(&mut self.prefs.encoder, k.to_string(), *v);
                }
            });
            ui.end_row();

            ui.label("Motion sharpness");
            ui.vertical(|ui| {
                ui.add(egui::Slider::new(&mut self.prefs.burst_frames, 2..=16).text("frames of burst"));
                ui.label(
                    RichText::new("Higher keeps text sharp while scrolling; each step adds a few ms on the heaviest frames. 8 measured best overall.")
                        .weak()
                        .small(),
                );
            });
            ui.end_row();
        });
        if !self.prefs.advanced {
            ui.add_space(8.0);
            ui.label(RichText::new("Codec, encoder and bitrate are chosen automatically. Turn on Advanced to change them.").weak().small());
        } else if let Some(f) = &self.ffmpeg {
            ui.add_space(8.0);
            ui.label(RichText::new(format!("FFmpeg: {f}")).weak().small());
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // On exit, wait for the cast thread so FFmpeg is stopped before the process ends.
        for mut c in self.casts.drain(..) {
            c.stop.store(true, Ordering::Relaxed);
            if let Some(t) = c.thread.take() {
                let _ = t.join();
            }
        }
        // Then give the PC its screens back and take the extra ones away.
        self.extend.shutdown();
    }
}
