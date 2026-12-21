//! Link quality to each receiver: small UDP pings (see protocol.rs), twice a second.
//!
//! What this measures: round-trip time and the share of lost replies over the last
//! 10 seconds, plus whatever the receiver reports about its own Wi-Fi. What it does not
//! measure: spare bandwidth. While casting, the engine reports that separately as the
//! share of time it had to wait for the network ("network wait").

use crate::protocol::{ReceiverStatus, PING, PONG};
use anyhow::Result;
use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_millis(500);
const TIMEOUT: Duration = Duration::from_millis(1000);
const WINDOW: usize = 20; // 10 s of pings

#[derive(Clone, Debug, Default)]
pub struct LinkStats {
    /// Smoothed round-trip time.
    pub rtt_ms: Option<f64>,
    /// Lost replies in the last 10 s, 0-100.
    pub loss_pct: f64,
    /// Pings answered or timed out so far (in the window).
    pub samples: usize,
    /// The receiver has answered at least once (older receivers never do).
    pub answers: bool,
    pub remote: Option<ReceiverStatus>,
}

impl LinkStats {
    /// 0-4 bars from latency and loss: what matters for smooth, low-latency video.
    pub fn bars(&self) -> Option<u8> {
        let rtt = self.rtt_ms?;
        let by_rtt = match rtt {
            r if r < 6.0 => 4,
            r if r < 15.0 => 3,
            r if r < 40.0 => 2,
            _ => 1,
        };
        let by_loss = match self.loss_pct {
            l if l < 1.0 => 4,
            l if l < 5.0 => 3,
            l if l < 15.0 => 2,
            _ => 1,
        };
        Some(by_rtt.min(by_loss))
    }
}

#[derive(Default)]
struct Track {
    results: VecDeque<Option<f64>>,
    pending: HashMap<u64, Instant>,
    rtt: Option<f64>,
    remote: Option<ReceiverStatus>,
    answers: bool,
}

impl Track {
    fn push(&mut self, r: Option<f64>) {
        if self.results.len() >= WINDOW {
            self.results.pop_front();
        }
        self.results.push_back(r);
        if let Some(ms) = r {
            // EWMA so one slow reply does not make the number jump around.
            self.rtt = Some(self.rtt.map_or(ms, |old| old * 0.7 + ms * 0.3));
        }
    }
    fn stats(&self) -> LinkStats {
        let lost = self.results.iter().filter(|r| r.is_none()).count();
        LinkStats {
            rtt_ms: self.rtt,
            loss_pct: if self.results.is_empty() { 0.0 } else { lost as f64 * 100.0 / self.results.len() as f64 },
            samples: self.results.len(),
            answers: self.answers,
            remote: self.remote.clone(),
        }
    }
}

#[derive(Default)]
struct State {
    targets: Vec<SocketAddr>,
    tracks: HashMap<SocketAddr, Track>,
}

/// Pings a changing set of receivers in the background.
#[derive(Clone)]
pub struct Prober {
    state: Arc<Mutex<State>>,
}

impl Prober {
    pub fn start() -> Result<Self> {
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        sock.set_read_timeout(Some(Duration::from_millis(50)))?;
        let state = Arc::new(Mutex::new(State::default()));
        let st = state.clone();
        thread::Builder::new().name("lowcast-ping".into()).spawn(move || run(sock, st))?;
        Ok(Prober { state })
    }

    /// Receivers to watch (IPv4 only). Others are forgotten.
    pub fn set_targets(&self, targets: Vec<SocketAddr>) {
        let mut s = self.state.lock().unwrap();
        s.tracks.retain(|a, _| targets.contains(a));
        s.targets = targets.into_iter().filter(|a| a.is_ipv4()).collect();
    }

    pub fn stats(&self, a: &SocketAddr) -> Option<LinkStats> {
        self.state.lock().unwrap().tracks.get(a).map(|t| t.stats())
    }
}

fn run(sock: UdpSocket, state: Arc<Mutex<State>>) {
    let mut nonce: u64 = 0;
    let mut next = Instant::now();
    let mut buf = [0u8; 2048];
    loop {
        if Instant::now() >= next {
            next += INTERVAL;
            let mut s = state.lock().unwrap();
            let targets = s.targets.clone();
            for a in targets {
                let t = s.tracks.entry(a).or_default();
                let now = Instant::now();
                let expired: Vec<u64> = t.pending.iter().filter(|(_, at)| now - **at > TIMEOUT).map(|(n, _)| *n).collect();
                for n in expired {
                    t.pending.remove(&n);
                    t.push(None);
                }
                nonce += 1;
                let mut msg = PING.to_vec();
                msg.extend_from_slice(&nonce.to_be_bytes());
                if sock.send_to(&msg, a).is_ok() {
                    t.pending.insert(nonce, now);
                }
            }
        }
        if let Ok((n, from)) = sock.recv_from(&mut buf) {
            let at = Instant::now();
            if n < 12 || &buf[..4] != PONG {
                continue;
            }
            let id = u64::from_be_bytes(buf[4..12].try_into().unwrap());
            let mut s = state.lock().unwrap();
            if let Some(t) = s.tracks.get_mut(&from) {
                if let Some(sent) = t.pending.remove(&id) {
                    t.push(Some((at - sent).as_secs_f64() * 1000.0));
                    t.answers = true;
                    if let Ok(st) = serde_json::from_slice::<ReceiverStatus>(&buf[12..n]) {
                        t.remote = Some(st);
                    }
                }
            }
        }
    }
}

/// Receiver side: answer pings on UDP `port` until the process exits.
pub fn serve(port: u16, status: impl Fn() -> ReceiverStatus + Send + 'static) -> Result<()> {
    let sock = UdpSocket::bind(("0.0.0.0", port))?;
    thread::Builder::new().name("lowcast-pong".into()).spawn(move || {
        let mut buf = [0u8; 64];
        // Wi-Fi status is slow to read on some systems; refresh it at most every 2 s.
        let mut cached: Option<(Instant, Vec<u8>)> = None;
        while let Ok((n, from)) = sock.recv_from(&mut buf) {
            if n != 12 || &buf[..4] != PING {
                continue;
            }
            if cached.as_ref().is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(2)) {
                cached = Some((Instant::now(), serde_json::to_vec(&status()).unwrap_or_default()));
            }
            let mut reply = PONG.to_vec();
            reply.extend_from_slice(&buf[4..12]);
            reply.extend_from_slice(&cached.as_ref().unwrap().1);
            let _ = sock.send_to(&reply, from);
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{NetKind, WifiInfo};

    #[test]
    fn ping_roundtrip_on_loopback() {
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe); // reuse a free port number for the responder
        serve(port, || ReceiverStatus { busy: true, net: NetKind::Wifi, wifi: Some(WifiInfo { signal_pct: Some(80), ..Default::default() }) }).unwrap();
        let p = Prober::start().unwrap();
        let a: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        p.set_targets(vec![a]);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(s) = p.stats(&a).filter(|s| s.answers) {
                assert!(s.rtt_ms.unwrap() < 50.0);
                let r = s.remote.as_ref().unwrap();
                assert!(r.busy && r.net == NetKind::Wifi);
                assert_eq!(s.bars(), Some(4));
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("no pong");
    }

    #[test]
    fn bars_take_the_worse_of_latency_and_loss() {
        let s = LinkStats { rtt_ms: Some(3.0), loss_pct: 10.0, ..Default::default() };
        assert_eq!(s.bars(), Some(2));
        let s = LinkStats { rtt_ms: Some(50.0), loss_pct: 0.0, ..Default::default() };
        assert_eq!(s.bars(), Some(1));
        assert_eq!(LinkStats::default().bars(), None);
    }
}
