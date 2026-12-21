//! Captures what the PC is playing ("what you hear") as 16-bit PCM chunks.
//!
//! * Windows: WASAPI loopback through `cpal` (FFmpeg has no loopback input on Windows).
//! * Linux:   the PulseAudio/PipeWire monitor of the default output, through FFmpeg.
//! * macOS:   has no built-in loopback device; needs a virtual one such as BlackHole.
//!
//! Audio is sent uncompressed: an Opus/AAC encoder and decoder would add 5–25 ms for a
//! bandwidth saving (~1.5 Mbit/s) that does not matter on a LAN next to the video stream.

use crate::protocol::{now_us, AudioInfo};
use anyhow::Result;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};

pub struct Chunk {
    /// Sender wall clock when the chunk was captured (used for A/V sync on the receiver).
    pub ts_us: u64,
    pub pcm: Vec<u8>,
}

pub struct AudioCapture {
    pub info: AudioInfo,
    pub source: String,
    pub rx: Receiver<Chunk>,
    /// Dropping this stops the capture (cpal stream or FFmpeg process).
    pub keep_alive: Box<dyn std::any::Any>,
}

/// ~100 ms of 10 ms chunks. If the network stalls longer than that, new audio is dropped
/// instead of piling up, so audio can never drift seconds behind.
const QUEUE: usize = 10;

fn send(tx: &SyncSender<Chunk>, pcm: Vec<u8>) {
    if pcm.is_empty() {
        return;
    }
    match tx.try_send(Chunk { ts_us: now_us(), pcm }) {
        Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Interleaved samples (any channel count) -> interleaved s16le, mono or stereo.
/// Surround input keeps front left/right and folds the center channel in, so dialogue stays.
pub fn to_s16le<T: Copy>(data: &[T], in_ch: usize, to_f32: impl Fn(T) -> f32) -> Vec<u8> {
    let in_ch = in_ch.max(1);
    let out_ch = in_ch.min(2);
    let mut out = Vec::with_capacity(data.len() / in_ch * out_ch * 2);
    let mut put = |x: f32| out.extend_from_slice(&((x.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    for f in data.chunks_exact(in_ch) {
        match in_ch {
            1 => put(to_f32(f[0])),
            2 => {
                put(to_f32(f[0]));
                put(to_f32(f[1]));
            }
            _ => {
                let c = to_f32(f[2]) * 0.707;
                put(to_f32(f[0]) + c);
                put(to_f32(f[1]) + c);
            }
        }
    }
    out
}

/// Scale s16le samples in place. `pct` is the slider position: 100 leaves the sound
/// untouched, 0 is silence. Squared, so equal slider steps sound like equal steps.
pub fn apply_volume(pcm: &mut [u8], pct: u32) {
    if pct >= 100 {
        return;
    }
    let g = (pct as f32 / 100.0).powi(2);
    for s in pcm.chunks_exact_mut(2) {
        let v = i16::from_le_bytes([s[0], s[1]]) as f32 * g;
        s.copy_from_slice(&(v.round() as i16).to_le_bytes());
    }
}

#[cfg(windows)]
pub fn start(_ffmpeg: &str, device: Option<&str>) -> Result<AudioCapture> {
    use anyhow::{bail, Context};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let dev = match device {
        Some(want) => {
            let want = want.to_lowercase();
            host.output_devices()?
                .find(|d| d.name().map(|n| n.to_lowercase().contains(&want)).unwrap_or(false))
                .with_context(|| format!("no audio output device matches \"{want}\""))?
        }
        None => host.default_output_device().context("no audio output device")?,
    };
    // An input stream on an *output* device is WASAPI loopback: we get the mix that is
    // being played, in the device's own format (usually 48 kHz float stereo).
    let cfg = dev.default_output_config()?;
    let in_ch = cfg.channels() as usize;
    let rate = cfg.sample_rate().0;
    let stream_cfg: cpal::StreamConfig = cfg.clone().into();
    let (tx, rx) = sync_channel(QUEUE);
    let on_err = |e| eprintln!("\n[lowcast] audio capture error: {e}");
    let stream = match cfg.sample_format() {
        cpal::SampleFormat::F32 => dev.build_input_stream(&stream_cfg, move |d: &[f32], _: &_| send(&tx, to_s16le(d, in_ch, |s| s)), on_err, None)?,
        cpal::SampleFormat::I16 => dev.build_input_stream(&stream_cfg, move |d: &[i16], _: &_| send(&tx, to_s16le(d, in_ch, |s| s as f32 / 32768.0)), on_err, None)?,
        cpal::SampleFormat::I32 => dev.build_input_stream(&stream_cfg, move |d: &[i32], _: &_| send(&tx, to_s16le(d, in_ch, |s| s as f32 / 2_147_483_648.0)), on_err, None)?,
        f => bail!("unsupported audio sample format {f:?}"),
    };
    stream.play()?;
    Ok(AudioCapture {
        info: AudioInfo { rate, channels: in_ch.min(2) as u16, format: "s16le".into() },
        source: dev.name().unwrap_or_else(|_| "default output".into()),
        rx,
        keep_alive: Box::new(stream),
    })
}

#[cfg(not(windows))]
pub fn start(ffmpeg: &str, device: Option<&str>) -> Result<AudioCapture> {
    use anyhow::{bail, Context};
    use std::io::Read;
    use std::process::{Child, Stdio};

    struct Kill(Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let (rate, channels) = (48_000u32, 2u16);
    let input: Vec<String> = if cfg!(target_os = "macos") {
        let Some(d) = device else {
            bail!("macOS has no built-in way to capture system audio. Install BlackHole, make it (or a Multi-Output Device that includes it) the output, and pass --audio-device \"BlackHole 2ch\"");
        };
        vec!["-f".into(), "avfoundation".into(), "-i".into(), format!(":{d}")]
    } else {
        // 1920 bytes = 10 ms of 48 kHz stereo s16: keeps PulseAudio from batching 100+ ms.
        let src = device.unwrap_or("@DEFAULT_MONITOR@");
        vec!["-f".into(), "pulse".into(), "-fragment_size".into(), "1920".into(), "-i".into(), src.into()]
    };
    let mut child = crate::command(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-fflags", "nobuffer"])
        .args(&input)
        .args(["-ac", "2", "-ar", "48000", "-f", "s16le", "-flush_packets", "1", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("could not start FFmpeg for audio")?;
    let mut out = child.stdout.take().unwrap();
    let (tx, rx) = sync_channel(QUEUE);
    std::thread::spawn(move || {
        let mut buf = vec![0u8; (rate / 100) as usize * channels as usize * 2];
        while out.read_exact(&mut buf).is_ok() {
            send(&tx, buf.clone());
        }
    });
    Ok(AudioCapture {
        info: AudioInfo { rate, channels, format: "s16le".into() },
        source: device.unwrap_or("default output (monitor)").to_string(),
        rx,
        keep_alive: Box::new(Kill(child)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surround_folds_center_into_stereo() {
        // one 5.1 frame: FL=0.5 FR=-0.5 C=0.2 LFE SL SR
        let pcm = to_s16le(&[0.5f32, -0.5, 0.2, 0.9, 0.9, 0.9], 6, |s| s);
        let l = i16::from_le_bytes([pcm[0], pcm[1]]);
        let r = i16::from_le_bytes([pcm[2], pcm[3]]);
        assert_eq!(pcm.len(), 4);
        assert!((l - (0.6414 * 32767.0) as i16).abs() <= 1 && (r - (-0.3586 * 32767.0) as i16).abs() <= 1);
    }

    #[test]
    fn volume_scales_samples() {
        let orig: Vec<u8> = [1000i16, -1000, 32767, -32768].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut full = orig.clone();
        apply_volume(&mut full, 100);
        assert_eq!(full, orig);
        let mut half = orig.clone();
        apply_volume(&mut half, 50); // squared: a quarter of the amplitude
        assert_eq!(&half[..4], &[250i16.to_le_bytes(), (-250i16).to_le_bytes()].concat()[..]);
        let mut mute = orig.clone();
        apply_volume(&mut mute, 0);
        assert!(mute.iter().all(|b| *b == 0));
    }

    #[test]
    fn clamps_instead_of_wrapping() {
        let pcm = to_s16le(&[2.0f32, -2.0], 2, |s| s);
        assert_eq!(pcm, [0xff, 0x7f, 0x01, 0x80]); // 32767, -32767
    }
}
