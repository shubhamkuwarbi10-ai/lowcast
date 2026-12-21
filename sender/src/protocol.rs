//! Wire protocol shared by the PC sender and every receiver.
//!
//! One TCP connection per cast session:
//!   1. receiver -> sender : `Hello` as one JSON line (display size + decodable modes)
//!   2. sender   -> receiver: `Start` as one JSON line (codec + encoded size)
//!   3. sender   -> receiver: frames until either side closes.
//!
//! Frame = 13-byte header + payload
//!   u32 BE  payload length
//!   u8      flags (FLAG_CONFIG | FLAG_KEY)
//!   u64 BE  sender wall clock in microseconds when the frame left the encoder
//!   [...]   video: Annex-B H.264/HEVC access unit (start-code delimited NAL units)
//!           audio (FLAG_AUDIO): interleaved signed 16-bit little-endian PCM
//!
//! Audio is negotiated, so older peers keep working: the receiver sets `audio: true` in
//! Hello if it can play it, and the sender describes the PCM format in Start.
//!
//! Link check (UDP, same port number as the TCP port). It never touches the TCP session,
//! so it is safe while casting (a receiver drops its current stream on a new TCP connection):
//!   sender   -> receiver: "LCP?" + u64 BE nonce
//!   receiver -> sender  : "LCP!" + the same nonce + `ReceiverStatus` as JSON
//! Round-trip time and lost replies measure the network path; the JSON carries the
//! receiver's own view of its network (Wi-Fi signal or Ethernet).

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, BufRead, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

pub const PROTO_VERSION: u32 = 1;
pub const SERVICE_TYPE: &str = "_lowcast._tcp.local.";
pub const DEFAULT_PORT: u16 = 47800;

pub const FLAG_CONFIG: u8 = 1;
pub const FLAG_KEY: u8 = 2;
pub const FLAG_AUDIO: u8 = 4;
pub const HEADER_LEN: usize = 13;
/// Upper bound for one access unit; protects receivers from garbage lengths.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
        }
    }
}

/// A size/rate the receiver's hardware decoder says it can handle.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Mode {
    pub codec: Codec,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DisplayInfo {
    pub w: u32,
    pub h: u32,
    pub fps: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Hello {
    pub proto: u32,
    pub name: String,
    pub display: DisplayInfo,
    #[serde(default)]
    pub modes: Vec<Mode>,
    /// Receiver can play PCM audio packets.
    #[serde(default)]
    pub audio: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Start {
    pub proto: u32,
    pub codec: Codec,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub sender: String,
    pub encoder: String,
    /// Present when audio packets will follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioInfo>,
}

/// Uncompressed PCM: no encoder or decoder delay, ~1.5 Mbit/s for 48 kHz stereo.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AudioInfo {
    pub rate: u32,
    pub channels: u16,
    /// Always "s16le" for now.
    pub format: String,
}

pub const PING: &[u8; 4] = b"LCP?";
pub const PONG: &[u8; 4] = b"LCP!";

/// How a device is connected to the local network.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum NetKind {
    Wifi,
    Ethernet,
    #[default]
    #[serde(other)]
    Unknown,
}

/// Wi-Fi link as the device itself sees it. Every field is optional: each OS exposes a
/// different subset (Windows: signal bars + link rate; Android: RSSI + link rate).
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct WifiInfo {
    /// 0-100. From RSSI as 2 x (dBm + 100), clamped, or from the OS's signal bars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rssi_dbm: Option<i32>,
    /// Negotiated radio rate; real throughput is usually half of it or less.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_mbps: Option<u32>,
}

impl WifiInfo {
    pub fn pct_from_rssi(dbm: i32) -> u8 {
        (2 * (dbm + 100)).clamp(0, 100) as u8
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct ReceiverStatus {
    /// A PC is casting to it right now.
    #[serde(default)]
    pub busy: bool,
    #[serde(default)]
    pub net: NetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi: Option<WifiInfo>,
}

pub fn write_json_line<W: Write, T: Serialize>(w: &mut W, v: &T) -> io::Result<()> {
    let mut buf = serde_json::to_vec(v)?;
    buf.push(b'\n');
    w.write_all(&buf)?;
    w.flush()
}

pub fn read_json_line<R: BufRead, T: DeserializeOwned>(r: &mut R) -> io::Result<T> {
    let mut line = Vec::new();
    let n = r.by_ref().take(64 * 1024).read_until(b'\n', &mut line)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed before handshake"));
    }
    serde_json::from_slice(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0)
}

/// Header and payload go out in one write so TCP_NODELAY sends one segment train, not two.
pub fn write_frame<W: Write>(w: &mut W, flags: u8, ts_us: u64, payload: &[u8], scratch: &mut Vec<u8>) -> io::Result<()> {
    scratch.clear();
    scratch.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    scratch.push(flags);
    scratch.extend_from_slice(&ts_us.to_be_bytes());
    scratch.extend_from_slice(payload);
    w.write_all(scratch)
}

/// Returns (flags, ts_us); payload is written into `buf`.
pub fn read_frame<R: Read>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<(u8, u64)> {
    let mut hdr = [0u8; HEADER_LEN];
    r.read_exact(&mut hdr)?;
    let len = u32::from_be_bytes(hdr[0..4].try_into().unwrap()) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("frame too large: {len}")));
    }
    let flags = hdr[4];
    let ts = u64::from_be_bytes(hdr[5..13].try_into().unwrap());
    buf.resize(len, 0);
    r.read_exact(buf)?;
    Ok((flags, ts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let mut wire = Vec::new();
        let mut scratch = Vec::new();
        write_frame(&mut wire, FLAG_KEY, 42, &[0, 0, 0, 1, 0x65], &mut scratch).unwrap();
        let mut buf = Vec::new();
        let (flags, ts) = read_frame(&mut wire.as_slice(), &mut buf).unwrap();
        assert_eq!((flags, ts, buf.as_slice()), (FLAG_KEY, 42, &[0u8, 0, 0, 1, 0x65][..]));
    }

    #[test]
    fn status_tolerates_unknown_values() {
        let st: ReceiverStatus = serde_json::from_str(r#"{"busy":true,"net":"satellite","wifi":{"rssi_dbm":-60}}"#).unwrap();
        assert_eq!(st.net, NetKind::Unknown);
        assert_eq!(st.wifi.unwrap().rssi_dbm, Some(-60));
        assert_eq!(WifiInfo::pct_from_rssi(-60), 80);
        assert_eq!(WifiInfo::pct_from_rssi(-30), 100);
    }

    #[test]
    fn hello_parses_without_modes() {
        let h: Hello = serde_json::from_str(r#"{"proto":1,"name":"tv","display":{"w":1920,"h":1080,"fps":60}}"#).unwrap();
        assert!(h.modes.is_empty());
    }
}
