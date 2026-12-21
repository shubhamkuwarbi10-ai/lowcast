//! Shared capture + encode ("hubs"). Every receiver that shows the same screen with a
//! stream it can decode joins the same hub, so N receivers cost one capture and one
//! encoder instead of N. Receivers that need something different (another screen, codec,
//! size or frame rate) get their own hub, so nobody is downgraded to share.
//!
//! * A receiver joining mid-stream needs parameter sets and a keyframe. The hub starts a
//!   fresh encoder for it while the old one keeps streaming, and everyone switches at the
//!   new stream's first keyframe, so existing receivers see no gap.
//! * Every receiver has its own short send queue (~0.3 s) and writer thread. When the only
//!   receiver, or every receiver, is behind, the hub stops reading from the encoder: the
//!   pipe fills and FFmpeg drops frames, so delay never builds up (as with one receiver
//!   before hubs existed). When one receiver is behind and others are not, it skips to a
//!   fresh keyframe instead of holding the others back; one that never catches up is
//!   disconnected and its cast loop reconnects.
//! * System audio is captured once per hub; each receiver's volume is applied on its own
//!   copy just before sending.

use crate::audio::{self, Chunk};
use crate::capture::{self, CaptureOpts, Candidate, Killer, Plan};
use crate::flv::Packet;
use crate::protocol::*;
use std::io::Write;
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Messages queued per receiver: about 0.3 s of 60 fps video plus 10 ms audio chunks.
const QUEUE: usize = 48;
/// Packets read from the encoder but not yet handed to receivers. Keeping this small is
/// what lets a full queue push back on FFmpeg.
const IN_FLIGHT: usize = 3;
/// A receiver that needs this many keyframe resyncs within RESYNC_WINDOW is dropped.
const MAX_RESYNCS: usize = 4;
const RESYNC_WINDOW: Duration = Duration::from_secs(10);

/// Everything besides the plan that makes two encodes identical.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SourceKey {
    pub capture: CaptureOpts,
    pub encoder: Option<String>,
    pub audio_device: Option<String>,
}

/// What a receiver needs to join.
pub struct JoinArgs {
    pub key: SourceKey,
    /// Screen size in pixels.
    pub src: (u32, u32),
    /// Streams this receiver can show, best first.
    pub plans: Vec<Plan>,
    /// Encoder label that worked last time (faster restarts).
    pub preferred: Option<String>,
    pub wants_audio: bool,
    pub volume: Arc<AtomicU32>,
}

#[derive(Clone, Debug)]
pub struct Started {
    pub plan: Plan,
    pub encoder: String,
    /// None: no audio wanted; Some(Err): wanted but could not be captured.
    pub audio: Option<Result<String, String>>,
}

/// One receiver's side of a hub: status and counters, read by its cast session.
pub struct Member {
    closed: AtomicBool,
    error: Mutex<Option<String>>,
    started: OnceLock<Started>,
    pub frames: AtomicU64,
    pub video_bytes: AtomicU64,
    pub audio_bytes: AtomicU64,
    /// Time spent blocked writing to the socket, in microseconds.
    pub wait_us: AtomicU64,
    /// Times this receiver fell behind the others and skipped to a fresh keyframe.
    pub resyncs: AtomicU64,
    /// Messages in its send queue.
    queued: std::sync::atomic::AtomicUsize,
    volume: Arc<AtomicU32>,
}

impl Member {
    fn new(volume: Arc<AtomicU32>) -> Self {
        Member {
            closed: AtomicBool::new(false),
            error: Mutex::new(None),
            started: OnceLock::new(),
            frames: AtomicU64::new(0),
            video_bytes: AtomicU64::new(0),
            audio_bytes: AtomicU64::new(0),
            wait_us: AtomicU64::new(0),
            resyncs: AtomicU64::new(0),
            queued: std::sync::atomic::AtomicUsize::new(0),
            volume,
        }
    }

    /// Leave the hub (the cast was stopped).
    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    fn fail(&self, why: impl Into<String>) {
        let mut e = self.error.lock().unwrap();
        if e.is_none() {
            *e = Some(why.into());
        }
        self.closed.store(true, Ordering::Relaxed);
    }

    /// Why the hub dropped this receiver, if it did.
    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn started(&self) -> Option<&Started> {
        self.started.get()
    }
}

// ---------- per-receiver writer ----------

enum Out {
    Start(Box<Start>),
    Video(Arc<Packet>),
    Audio(Arc<Chunk>),
}

fn writer(mut w: TcpStream, rx: Receiver<Out>, m: Arc<Member>) {
    let mut scratch = Vec::with_capacity(1 << 20);
    let mut pcm = Vec::new();
    for msg in rx {
        m.queued.fetch_sub(1, Ordering::Relaxed);
        if m.is_closed() {
            break;
        }
        let t0 = Instant::now();
        let r = match &msg {
            Out::Start(s) => write_json_line(&mut w, s.as_ref()),
            Out::Video(p) => {
                let flags = if p.config { FLAG_CONFIG } else { 0 } | if p.key { FLAG_KEY } else { 0 };
                let r = write_frame(&mut w, flags, now_us(), &p.data, &mut scratch);
                if r.is_ok() {
                    m.frames.fetch_add(!p.config as u64, Ordering::Relaxed);
                    m.video_bytes.fetch_add(p.data.len() as u64, Ordering::Relaxed);
                }
                r
            }
            Out::Audio(c) => {
                let vol = m.volume.load(Ordering::Relaxed);
                let data: &[u8] = if vol >= 100 {
                    &c.pcm
                } else {
                    pcm.clear();
                    pcm.extend_from_slice(&c.pcm);
                    audio::apply_volume(&mut pcm, vol);
                    &pcm
                };
                let r = write_frame(&mut w, FLAG_AUDIO, c.ts_us, data, &mut scratch);
                if r.is_ok() {
                    m.audio_bytes.fetch_add(c.pcm.len() as u64, Ordering::Relaxed);
                }
                r
            }
        };
        m.wait_us.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
        if let Err(e) = r.and_then(|_| w.flush()) {
            m.fail(format!("receiver closed the connection: {e}"));
            break;
        }
    }
    let _ = w.shutdown(Shutdown::Both);
}

// ---------- hub ----------

struct Sub {
    member: Arc<Member>,
    tx: SyncSender<Out>,
    plans: Vec<Plan>,
    wants_audio: bool,
    /// Its Start message announced audio, so audio packets may be sent.
    audio_on: bool,
    /// Behind the others: no video until the next keyframe stream starts.
    skipping: bool,
    resync_times: Vec<Instant>,
}

enum Sent {
    Ok,
    Full(Out),
    Gone,
}

impl Sub {
    fn try_send(&self, msg: Out) -> Sent {
        self.member.queued.fetch_add(1, Ordering::Relaxed);
        match self.tx.try_send(msg) {
            Ok(()) => Sent::Ok,
            Err(TrySendError::Full(m)) => {
                self.member.queued.fetch_sub(1, Ordering::Relaxed);
                Sent::Full(m)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.member.queued.fetch_sub(1, Ordering::Relaxed);
                Sent::Gone
            }
        }
    }

    /// Wait for room (back-pressure). Gives up if the receiver goes away.
    fn send_blocking(&self, mut msg: Out) -> bool {
        loop {
            match self.try_send(msg) {
                Sent::Ok => return true,
                Sent::Gone => return false,
                Sent::Full(m) => {
                    if self.member.is_closed() {
                        return false;
                    }
                    msg = m;
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    fn backlog(&self) -> usize {
        self.member.queued.load(Ordering::Relaxed)
    }
}

enum Ev {
    Join(Sub),
    Up { gen: u64, cand: Candidate, first: Vec<Packet>, killer: Killer },
    Pkt { gen: u64, pkt: Packet },
    Failed { gen: u64, err: String },
    Ended { gen: u64, err: String },
    Audio(Arc<Chunk>),
}

struct Entry {
    key: SourceKey,
    /// The plan being streamed (or about to be): decides who may join.
    plan: Mutex<Plan>,
    tx: Sender<Ev>,
}

fn registry() -> &'static Mutex<Vec<Arc<Entry>>> {
    static R: OnceLock<Mutex<Vec<Arc<Entry>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Vec::new()))
}

fn same_stream(a: &Plan, b: &Plan) -> bool {
    a.codec == b.codec && a.w == b.w && a.h == b.h && a.fps == b.fps
}

/// Number of running encoders (for tests and status).
pub fn hub_count() -> usize {
    registry().lock().unwrap().len()
}

/// Join a hub that already streams something this receiver can show, or start one.
/// The stream (after the receiver's Hello was read) is handed over to the hub.
pub fn join(a: JoinArgs, stream: TcpStream) -> Arc<Member> {
    let member = Arc::new(Member::new(a.volume.clone()));
    let (tx, rx) = mpsc::sync_channel(QUEUE);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    {
        let m = member.clone();
        thread::Builder::new().name("lowcast-send".into()).spawn(move || writer(stream, rx, m)).ok();
    }
    let sub = Sub { member: member.clone(), tx, plans: a.plans.clone(), wants_audio: a.wants_audio, audio_on: false, skipping: false, resync_times: Vec::new() };
    if a.plans.is_empty() {
        member.fail("the receiver reports no hardware decoder for the requested codec");
        return member;
    }

    let mut reg = registry().lock().unwrap();
    let found = reg.iter().find(|e| e.key == a.key && a.plans.iter().any(|p| same_stream(p, &e.plan.lock().unwrap()))).cloned();
    if let Some(e) = found {
        // A hub leaves the registry (under this lock) before it stops reading, and reads
        // its queue once more after taking the lock, so this join is always handled.
        if e.tx.send(Ev::Join(sub)).is_err() {
            member.fail("internal error: stream ended while joining");
        }
        return member;
    }

    let cands = capture::candidates(&a.key.capture, &a.plans, a.src, a.key.encoder.as_deref(), a.preferred.as_deref());
    if cands.is_empty() {
        member.fail(format!("no encoder matches \"{}\"", a.key.encoder.clone().unwrap_or_default()));
        return member;
    }
    let (htx, hrx) = mpsc::channel();
    let entry = Arc::new(Entry { key: a.key.clone(), plan: Mutex::new(cands[0].plan), tx: htx.clone() });
    reg.push(entry.clone());
    drop(reg);
    let _ = htx.send(Ev::Join(sub));
    thread::Builder::new().name("lowcast-hub".into()).spawn(move || Hub::new(entry, cands, htx).run(hrx)).ok();
    member
}

struct Hub {
    entry: Arc<Entry>,
    /// Encoder packets sent to the hub and not yet delivered (back-pressure gauge).
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    /// Cleared when the hub stops, so encoder readers waiting on back-pressure give up.
    running: Arc<AtomicBool>,
    last_restart: Instant,
    cands: Vec<Candidate>,
    tx: Sender<Ev>,
    active: Vec<Sub>,
    pending: Vec<Sub>,
    /// Generation of the encoder being streamed, and of the newest one asked for.
    live: Option<(u64, Killer, Plan, String)>,
    starting: Option<u64>,
    next_gen: u64,
    /// Restarted cold (old encoder stopped first) after a warm restart failed.
    tried_cold: bool,
    audio: Option<(AudioInfo, String, Box<dyn std::any::Any>)>,
    audio_error: Option<String>,
    /// The capture died under running receivers (e.g. Windows' display layout changed,
    /// which ends every Desktop Duplication session): the stream they were getting, while
    /// a new encoder starts for them.
    lost_plan: Option<Plan>,
    /// When the capture was restarted for that reason, to give up if it keeps dying.
    recoveries: Vec<Instant>,
}

/// Capture restarts allowed in [`RECOVERY_WINDOW`] before the receivers are told it failed.
const MAX_RECOVERIES: usize = 5;
const RECOVERY_WINDOW: Duration = Duration::from_secs(30);

impl Hub {
    fn new(entry: Arc<Entry>, cands: Vec<Candidate>, tx: Sender<Ev>) -> Self {
        Hub { entry, in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)), running: Arc::new(AtomicBool::new(true)), last_restart: Instant::now(), cands, tx, active: Vec::new(), pending: Vec::new(), live: None, starting: None, next_gen: 1, tried_cold: false, audio: None, audio_error: None, lost_plan: None, recoveries: Vec::new() }
    }

    fn start_encoder(&mut self) {
        self.start_encoder_in(Duration::ZERO);
    }

    /// Restart the capture for the receivers already here, unless it keeps failing.
    fn recover(&mut self) -> bool {
        self.recoveries.retain(|t| t.elapsed() < RECOVERY_WINDOW);
        if self.recoveries.len() >= MAX_RECOVERIES || (self.active.is_empty() && self.pending.is_empty()) {
            return false;
        }
        // Later tries wait a little: the display layout may still be changing.
        let delay = Duration::from_millis(250 * self.recoveries.len() as u64);
        self.recoveries.push(Instant::now());
        self.start_encoder_in(delay);
        true
    }

    fn start_encoder_in(&mut self, delay: Duration) {
        let gen = self.next_gen;
        self.next_gen += 1;
        self.starting = Some(gen);
        self.last_restart = Instant::now();
        let (opts, tx, in_flight, running) = (self.entry.key.capture.clone(), self.tx.clone(), self.in_flight.clone(), self.running.clone());
        // Retry the plan and encoder that already work first.
        let mut cands = self.cands.clone();
        if let Some((_, _, _, label)) = &self.live {
            cands.sort_by_key(|c| &c.label != label);
        }
        thread::Builder::new()
            .name("lowcast-encode".into())
            .spawn(move || match {
                thread::sleep(delay);
                capture::start_first_working(&opts, &cands)
            } {
                Ok((mut pipe, first)) => {
                    let ok = tx.send(Ev::Up { gen, cand: pipe.candidate.clone(), first, killer: pipe.killer() }).is_ok();
                    // Runs until this encoder is replaced (killed) or the hub is gone.
                    while ok {
                        match pipe.demux.next_packet() {
                            Ok(Some(pkt)) => {
                                // Back-pressure: while receivers are behind, stop reading so
                                // FFmpeg's output pipe fills and it drops frames.
                                while in_flight.load(Ordering::Relaxed) >= IN_FLIGHT && running.load(Ordering::Relaxed) {
                                    thread::sleep(Duration::from_micros(500));
                                }
                                in_flight.fetch_add(1, Ordering::Relaxed);
                                if tx.send(Ev::Pkt { gen, pkt }).is_err() {
                                    break;
                                }
                            }
                            Ok(None) | Err(_) => {
                                let _ = tx.send(Ev::Ended { gen, err: format!("encoder stopped: {}", pipe.last_errors()) });
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Ev::Failed { gen, err: format!("{e:#}") });
                }
            })
            .ok();
    }

    /// Hand a video packet to every receiver (see the module notes on back-pressure).
    fn deliver(&mut self, pkt: Arc<Packet>) {
        let n = self.active.iter().filter(|s| !s.skipping).count();
        // "Everyone is behind" = every receiver's queue is at least half full: the shared
        // network (or this PC) is the limit, so slow the encoder down instead of resyncing.
        let all_behind = self.active.iter().filter(|s| !s.skipping).all(|s| s.backlog() >= QUEUE / 2);
        let mut want_key = false;
        for s in self.active.iter_mut().filter(|s| !s.skipping) {
            match s.try_send(Out::Video(pkt.clone())) {
                Sent::Ok | Sent::Gone => {}
                Sent::Full(msg) => {
                    if n == 1 || all_behind {
                        s.send_blocking(msg);
                    } else {
                        let now = Instant::now();
                        s.resync_times.retain(|t| now.duration_since(*t) < RESYNC_WINDOW);
                        s.resync_times.push(now);
                        s.member.resyncs.fetch_add(1, Ordering::Relaxed);
                        if s.resync_times.len() > MAX_RESYNCS {
                            s.member.fail("this receiver keeps falling behind the others (network too slow), reconnecting");
                        } else {
                            s.skipping = true;
                            want_key = true;
                        }
                    }
                }
            }
        }
        // A fresh keyframe for receivers that skipped: start a new encoder (the others
        // switch to it seamlessly). At most one a second.
        if want_key && self.starting.is_none() && self.last_restart.elapsed() > Duration::from_secs(1) {
            self.start_encoder();
        }
    }

    fn ensure_audio(&mut self) {
        if self.audio.is_some() || self.audio_error.is_some() {
            return;
        }
        let k = &self.entry.key;
        match audio::start(&k.capture.ffmpeg, k.audio_device.as_deref()) {
            Ok(cap) => {
                let desc = format!("{} ({} Hz, {} ch, uncompressed)", cap.source, cap.info.rate, cap.info.channels);
                let tx = self.tx.clone();
                let rx = cap.rx;
                // Ends when the capture is dropped with the hub.
                thread::spawn(move || {
                    for c in rx {
                        if tx.send(Ev::Audio(Arc::new(c))).is_err() {
                            break;
                        }
                    }
                });
                self.audio = Some((cap.info, desc, cap.keep_alive));
            }
            Err(e) => self.audio_error = Some(format!("{e:#}")),
        }
    }

    fn prune(&mut self) {
        self.active.retain(|s| !s.member.is_closed());
        self.pending.retain(|s| !s.member.is_closed());
    }

    /// Leaves the registry when nobody is left; true = stop.
    fn finished(&mut self, rx: &Receiver<Ev>) -> bool {
        self.prune();
        if !self.active.is_empty() || !self.pending.is_empty() {
            return false;
        }
        let mut reg = registry().lock().unwrap();
        // A join may have been queued just before the lock was taken.
        while let Ok(ev) = rx.try_recv() {
            self.handle(ev);
        }
        self.prune();
        if !self.pending.is_empty() || !self.active.is_empty() {
            return false;
        }
        reg.retain(|e| !Arc::ptr_eq(e, &self.entry));
        true
    }

    fn run(mut self, rx: Receiver<Ev>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(ev) => self.handle(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            // Receivers waiting for a keyframe whose restart was rate-limited.
            if self.starting.is_none() && self.active.iter().any(|s| s.skipping) && self.last_restart.elapsed() > Duration::from_secs(1) {
                self.start_encoder();
            }
            if self.finished(&rx) {
                break;
            }
        }
        self.running.store(false, Ordering::Relaxed);
        if let Some((_, k, _, _)) = self.live.take() {
            k.kill();
        }
    }

    fn handle(&mut self, ev: Ev) {
            match ev {
                Ev::Join(sub) => {
                    if sub.wants_audio {
                        self.ensure_audio();
                    }
                    self.pending.push(sub);
                    if self.starting.is_none() {
                        self.start_encoder();
                    }
                }
                Ev::Up { gen, cand, first, killer } => {
                    if self.starting != Some(gen) {
                        killer.kill(); // a superseded start
                        return;
                    }
                    self.starting = None;
                    self.tried_cold = false;
                    let before = match self.live.take() {
                        Some((_, old, plan, _)) => {
                            old.kill();
                            Some(plan)
                        }
                        None => self.lost_plan.take(),
                    };
                    self.lost_plan = None;
                    if let Some(plan) = before {
                        if !same_stream(&plan, &cand.plan) {
                            // The fallback chose another stream: receivers set up for the
                            // old one must start over.
                            for s in self.active.drain(..) {
                                s.member.fail("stream settings changed, reconnecting");
                            }
                        }
                    }
                    *self.entry.plan.lock().unwrap() = cand.plan;
                    self.live = Some((gen, killer, cand.plan, cand.label.clone()));
                    let first: Vec<Arc<Packet>> = first.into_iter().map(Arc::new).collect();
                    for mut s in std::mem::take(&mut self.pending) {
                        if !s.plans.iter().any(|p| same_stream(p, &cand.plan)) {
                            s.member.fail("the stream this PC could produce does not suit this receiver");
                            continue;
                        }
                        // (stream announcement, what to tell the user)
                        let (info, said) = match (s.wants_audio, &self.audio, &self.audio_error) {
                            (false, _, _) => (None, None),
                            (true, Some((info, desc, _)), _) => (Some(info.clone()), Some(Ok(desc.clone()))),
                            (true, None, e) => (None, Some(Err(e.clone().unwrap_or_else(|| "audio capture did not start".into())))),
                        };
                        s.audio_on = info.is_some();
                        let p = cand.plan;
                        let start = Start {
                            proto: PROTO_VERSION,
                            codec: p.codec,
                            w: p.w,
                            h: p.h,
                            fps: p.fps,
                            sender: crate::hostname(),
                            encoder: cand.label.clone(),
                            audio: info,
                        };
                        let _ = s.member.started.set(Started { plan: p, encoder: cand.label.clone(), audio: said });
                        if s.send_blocking(Out::Start(Box::new(start))) {
                            self.active.push(s);
                        }
                    }
                    // Everyone (old and new) continues from the new stream's parameter sets
                    // and first keyframe; receivers that were skipping catch up here.
                    for s in &mut self.active {
                        s.skipping = false;
                        for p in &first {
                            s.send_blocking(Out::Video(p.clone()));
                        }
                    }
                }
                Ev::Pkt { gen, pkt } => {
                    if self.live.as_ref().is_some_and(|l| l.0 == gen) {
                        self.deliver(Arc::new(pkt));
                    }
                    self.in_flight.fetch_sub(1, Ordering::Relaxed);
                }
                Ev::Audio(c) => {
                    // Audio never waits: a full queue drops a 10 ms chunk for that receiver.
                    for s in self.active.iter().filter(|s| s.audio_on && !s.skipping) {
                        let _ = s.try_send(Out::Audio(c.clone()));
                    }
                }
                Ev::Failed { gen, err } => {
                    if self.starting != Some(gen) {
                        return;
                    }
                    self.starting = None;
                    if self.lost_plan.is_some() {
                        if self.recover() {
                            return;
                        }
                        self.lost_plan = None; // gave up: tell the receivers below
                    }
                    if self.live.is_some() && !self.tried_cold {
                        // Some capture APIs allow one duplication per screen: stop the
                        // running encoder and start again (a short pause for everyone).
                        if let Some((_, k, _, _)) = self.live.take() {
                            k.kill();
                        }
                        self.tried_cold = true;
                        self.start_encoder();
                        return;
                    }
                    for s in self.pending.drain(..).chain(self.active.drain(..)) {
                        s.member.fail(err.clone());
                    }
                }
                Ev::Ended { gen, err } => {
                    if let Some((_, _, plan, _)) = self.live.take_if(|l| l.0 == gen) {
                        // Keep the receivers connected and start capturing again; they
                        // continue at the new encoder's parameter sets and keyframe.
                        self.lost_plan = Some(plan);
                        if self.starting.is_some() || self.recover() {
                            return;
                        }
                        self.lost_plan = None;
                        for s in self.active.drain(..) {
                            s.member.fail(err.clone());
                        }
                    }
                }
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_match_on_codec_size_and_rate_not_bitrate() {
        let a = Plan { codec: Codec::H264, w: 1920, h: 1080, fps: 60, kbps: 20_000 };
        let b = Plan { kbps: 12_000, ..a };
        assert!(same_stream(&a, &b));
        assert!(!same_stream(&a, &Plan { fps: 30, ..a }));
        assert!(!same_stream(&a, &Plan { codec: Codec::Hevc, ..a }));
        assert!(!same_stream(&a, &Plan { w: 1280, h: 720, ..a }));
    }
}
