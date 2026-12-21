//! Zero-configuration discovery over mDNS / DNS-SD (the same mechanism as AirPlay and
//! Chromecast). Receivers advertise `_lowcast._tcp`; the sender browses for it.

use crate::protocol::SERVICE_TYPE;
use anyhow::Result;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Found {
    pub name: String,
    /// Every address the receiver announced, IPv4 first. Some networks resolve only an
    /// IPv6 address at first, and a receiver may listen on IPv4 only, so try them all.
    pub addrs: Vec<SocketAddr>,
    pub summary: String,
    /// "tv", "phone", "tablet" or "pc" (from the receiver's announcement).
    pub kind: String,
    /// Panel width, height and refresh rate, when announced.
    pub display: Option<(u32, u32, u32)>,
}

fn instance_name(fullname: &str) -> String {
    fullname.strip_suffix(&format!(".{SERVICE_TYPE}")).unwrap_or(fullname).to_string()
}

/// Add one resolution event to the list. Returns the receiver's name once it has an address.
fn merge(found: &mut HashMap<String, Found>, info: &ServiceInfo) -> Option<String> {
    let name = instance_name(info.get_fullname());
    let prop = |k: &str| info.get_property_val_str(k).unwrap_or("?").to_string();
    let f = found.entry(name.clone()).or_insert_with(|| Found {
        name: name.clone(),
        addrs: Vec::new(),
        summary: String::new(),
        kind: String::new(),
        display: None,
    });
    let num = |k: &str| info.get_property_val_str(k).and_then(|v| v.parse::<u32>().ok());
    f.display = match (num("w"), num("h"), num("fps")) {
        (Some(w), Some(h), fps) => Some((w, h, fps.unwrap_or(60))),
        _ => None,
    };
    // A receiver re-announces when its display changes; keep the newest details.
    f.summary = format!("{}x{} @ {} Hz", prop("w"), prop("h"), prop("fps"));
    f.kind = prop("kind");
    // Resolutions can arrive in several events; merge their addresses.
    for ip in info.get_addresses().iter().copied() {
        let a = SocketAddr::new(ip, info.get_port());
        if !f.addrs.contains(&a) {
            f.addrs.push(a);
        }
    }
    f.addrs.sort_by_key(|a: &SocketAddr| {
        let ip: IpAddr = a.ip();
        (!ip.is_ipv4(), ip.is_loopback())
    });
    (!f.addrs.is_empty()).then_some(name)
}

/// Keeps browsing in the background (for the window app): receivers appear as they
/// announce themselves and disappear when they say goodbye or stop answering.
pub struct Watcher {
    pub devices: Devices,
    _mdns: ServiceDaemon,
}

/// The live list, shareable with other threads (the cast thread looks a receiver up again
/// by name when reconnecting, in case its address changed).
#[derive(Clone, Default)]
pub struct Devices(Arc<Mutex<HashMap<String, Found>>>);

impl Devices {
    /// Receivers with at least one address, sorted by name.
    pub fn list(&self) -> Vec<Found> {
        let mut v: Vec<Found> = self.0.lock().unwrap().values().filter(|f| !f.addrs.is_empty()).cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }
}

impl Watcher {
    pub fn start(on_change: impl Fn() + Send + 'static) -> Result<Self> {
        let mdns = ServiceDaemon::new()?;
        let rx = mdns.browse(SERVICE_TYPE)?;
        let devices = Devices::default();
        let f2 = devices.0.clone();
        std::thread::Builder::new().name("lowcast-mdns".into()).spawn(move || {
            while let Ok(ev) = rx.recv() {
                let mut m = f2.lock().unwrap();
                match ev {
                    ServiceEvent::ServiceResolved(info) => {
                        merge(&mut m, &info);
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        m.remove(&instance_name(&fullname));
                    }
                    _ => continue,
                }
                drop(m);
                on_change();
            }
        })?;
        Ok(Watcher { devices, _mdns: mdns })
    }
}

/// Browse for receivers. Stops at `timeout`, or earlier once `done` returns true.
pub fn browse(timeout: Duration, done: impl Fn(&[Found]) -> bool) -> Result<Vec<Found>> {
    let mdns = ServiceDaemon::new()?;
    let rx = mdns.browse(SERVICE_TYPE)?;
    let deadline = Instant::now() + timeout;
    let mut found: HashMap<String, Found> = HashMap::new();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Ok(ev) = rx.recv_timeout(left) else { break };
        if let ServiceEvent::ServiceResolved(info) = ev {
            if merge(&mut found, &info).is_none() {
                continue;
            }
            let list: Vec<Found> = found.values().filter(|f| !f.addrs.is_empty()).cloned().collect();
            if done(&list) {
                break;
            }
        }
    }
    let _ = mdns.stop_browse(SERVICE_TYPE);
    let _ = mdns.shutdown();
    let mut v: Vec<Found> = found.into_values().filter(|f| !f.addrs.is_empty()).collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(v)
}

/// Advertise a receiver (used by the desktop test receiver). Keep the daemon alive.
pub fn advertise(name: &str, port: u16, props: &[(&str, String)]) -> Result<ServiceDaemon> {
    let mdns = ServiceDaemon::new()?;
    let host = format!("{}.local.", gethostname::gethostname().to_string_lossy().replace(' ', "-"));
    let props: HashMap<String, String> = props.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    let info = ServiceInfo::new(SERVICE_TYPE, name, &host, "", port, props)?.enable_addr_auto();
    mdns.register(info)?;
    Ok(mdns)
}
