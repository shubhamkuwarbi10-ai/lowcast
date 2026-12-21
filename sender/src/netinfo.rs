//! This computer's own network connection: Wi-Fi or Ethernet, and Wi-Fi signal.
//!
//! Windows: the WinRT connection profile (the same source as the taskbar's Wi-Fi icon).
//! `netsh wlan` is not used: Windows 11 refuses it unless Location is turned on.
//! Linux: /proc/net/wireless and /sys/class/net. macOS: not implemented (Unknown).
//!
//! Limitation: this describes the connection Windows uses for the internet. On a PC with
//! both Ethernet and Wi-Fi, the LAN path to a receiver could use the other one.

use crate::protocol::{NetKind, WifiInfo};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalNet {
    pub kind: NetKind,
    /// Network (profile) name, shown only in this computer's own window.
    pub name: Option<String>,
    pub wifi: Option<WifiInfo>,
    /// Ethernet link rate.
    pub link_mbps: Option<u32>,
    pub online: bool,
}

#[cfg(windows)]
pub fn local() -> LocalNet {
    use windows::Networking::Connectivity::NetworkInformation;
    let Ok(p) = NetworkInformation::GetInternetConnectionProfile() else {
        return LocalNet::default(); // no connection
    };
    let adapter = p.NetworkAdapter().ok();
    // IANA ifType: 71 = IEEE 802.11 (Wi-Fi), 6 = Ethernet.
    let iftype = adapter.as_ref().and_then(|a| a.IanaInterfaceType().ok());
    let rate = adapter.as_ref().and_then(|a| a.InboundMaxBitsPerSecond().ok()).map(|b| (b / 1_000_000) as u32);
    let wlan = p.IsWlanConnectionProfile().unwrap_or(false) || iftype == Some(71);
    let name = p.ProfileName().ok().map(|s| s.to_string()).filter(|s| !s.is_empty());
    if wlan {
        // 0..=5 bars, available without the Location permission.
        let bars = p.GetSignalBars().ok().and_then(|r| r.Value().ok());
        LocalNet {
            kind: NetKind::Wifi,
            name,
            wifi: Some(WifiInfo { signal_pct: bars.map(|b| (b.min(5) * 20) as u8), rssi_dbm: None, link_mbps: rate }),
            link_mbps: None,
            online: true,
        }
    } else {
        let kind = if iftype == Some(6) { NetKind::Ethernet } else { NetKind::Unknown };
        LocalNet { kind, name, wifi: None, link_mbps: rate, online: true }
    }
}

#[cfg(target_os = "linux")]
pub fn local() -> LocalNet {
    use std::fs;
    // /proc/net/wireless: "wlan0: 0000   54.  -56.  -256 ..." (link quality, level in dBm)
    if let Ok(t) = fs::read_to_string("/proc/net/wireless") {
        for line in t.lines().skip(2) {
            let Some((ifname, rest)) = line.split_once(':') else { continue };
            let cols: Vec<&str> = rest.split_whitespace().collect();
            let dbm = cols.get(2).and_then(|v| v.trim_end_matches('.').parse::<f64>().ok()).map(|v| v as i32);
            if let Some(dbm) = dbm.filter(|d| *d < 0) {
                let _ = ifname;
                return LocalNet {
                    kind: NetKind::Wifi,
                    name: None,
                    wifi: Some(WifiInfo { signal_pct: Some(WifiInfo::pct_from_rssi(dbm)), rssi_dbm: Some(dbm), link_mbps: None }),
                    link_mbps: None,
                    online: true,
                };
            }
        }
    }
    // A wired interface with carrier.
    if let Ok(dir) = fs::read_dir("/sys/class/net") {
        for e in dir.flatten() {
            let p = e.path();
            let n = e.file_name().to_string_lossy().into_owned();
            if n == "lo" || p.join("wireless").exists() || !p.join("device").exists() {
                continue;
            }
            if fs::read_to_string(p.join("carrier")).map(|c| c.trim() == "1").unwrap_or(false) {
                let speed = fs::read_to_string(p.join("speed")).ok().and_then(|s| s.trim().parse::<i64>().ok()).filter(|s| *s > 0);
                return LocalNet { kind: NetKind::Ethernet, name: None, wifi: None, link_mbps: speed.map(|s| s as u32), online: true };
            }
        }
    }
    LocalNet { online: true, ..Default::default() }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn local() -> LocalNet {
    LocalNet { online: true, ..Default::default() }
}

/// 0-4 bars for a Wi-Fi signal percentage.
pub fn bars_from_pct(pct: u8) -> u8 {
    match pct {
        80.. => 4,
        60..=79 => 3,
        40..=59 => 2,
        1..=39 => 1,
        0 => 0,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn local_does_not_panic() {
        let n = super::local();
        println!("{n:?}");
    }
}
