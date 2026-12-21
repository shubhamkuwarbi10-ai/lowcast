//! Live checks of receivers as extra screens. They add and remove virtual monitors on this
//! PC, so they are ignored by default and skip themselves when the Virtual Display Driver
//! is not installed. Run with
//! `cargo test --test extend_live -- --ignored --test-threads=1 --nocapture`.
//! The "only this device" test also switches the PC's own screen off for a moment: it
//! runs only with LOWCAST_TEST_PANEL_OFF=1.

#![cfg(windows)]

use lowcast::capture::{self, CaptureOpts};
use lowcast::displays::{self, Display, Side};
use lowcast::extend::{Extend, Want};
use lowcast::vdd::{self, VirtualMode};
use std::time::{Duration, Instant};

fn installed() -> bool {
    match vdd::status() {
        vdd::Status::Installed { .. } => true,
        s => {
            eprintln!("skipped: Virtual Display Driver not ready ({s:?})");
            false
        }
    }
}

fn physical() -> Vec<Display> {
    displays::list().unwrap().into_iter().filter(|d| !d.is_virtual).collect()
}

fn want(key: &str, w: u32, h: u32, side: Side, only: bool) -> Want {
    Want { key: key.into(), mode: VirtualMode { w, h, hz: 60 }, side, only }
}

/// Wait until every key has an answer; fail on errors.
fn wait_assigned(e: &Extend, keys: &[&str]) -> Vec<lowcast::extend::Assigned> {
    let t = Instant::now();
    loop {
        let got: Vec<_> = keys.iter().map(|k| e.assigned(k)).collect();
        if got.iter().all(|g| g.is_some()) {
            return got.into_iter().map(|g| g.unwrap().unwrap_or_else(|err| panic!("screen failed: {err}"))).collect();
        }
        assert!(t.elapsed() < Duration::from_secs(60), "virtual screens not ready after 60 s");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn wait_idle(e: &Extend) {
    let t = Instant::now();
    while e.busy() {
        assert!(t.elapsed() < Duration::from_secs(60), "screen manager still busy after 60 s");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// FFmpeg captures this display at the expected size (a real frame from Desktop Duplication).
fn capture_size(target: displays::CaptureTarget) -> (u32, u32) {
    let ffmpeg = lowcast::find_tool("ffmpeg").map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "ffmpeg".into());
    capture::probe_source_size(&CaptureOpts { ffmpeg, monitor: 0, verbose: false, burst_frames: 8, target: Some(target), skip_static: false }).unwrap()
}

#[test]
#[ignore]
fn two_receivers_become_two_screens_in_a_row_and_go_away_after() {
    if !installed() {
        return;
    }
    let before = physical();
    let main = before.iter().find(|d| d.primary).expect("a main physical display").clone();
    let e = Extend::start();
    e.set(vec![want("a", 1280, 720, Side::Right, false), want("b", 1920, 1080, Side::Right, false)]);
    let got = wait_assigned(&e, &["a", "b"]);
    let list = displays::list().unwrap();
    let find = |id: &str| list.iter().find(|d| d.id.eq_ignore_ascii_case(id)).unwrap_or_else(|| panic!("{id} not on the desktop")).clone();
    let (a, b) = (find(&got[0].id), find(&got[1].id));
    println!("a: {}x{} at ({},{}) {:?}\nb: {}x{} at ({},{}) {:?}", a.w, a.h, a.x, a.y, got[0].target, b.w, b.h, b.x, b.y, got[1].target);
    assert!(a.is_virtual && b.is_virtual);
    assert_ne!(a.id, b.id);
    assert_eq!((a.w, a.h), (1280, 720));
    assert_eq!((b.w, b.h), (1920, 1080));
    // In a row to the right of the main screen, tops aligned.
    assert_eq!((a.x, a.y), (main.x + main.w as i32, main.y));
    assert_eq!((b.x, b.y), (a.x + 1280, main.y));
    // The main screen did not move or change.
    let now_main = physical().into_iter().find(|d| d.primary).unwrap();
    assert_eq!((now_main.id, now_main.x, now_main.y, now_main.w, now_main.h), (main.id.clone(), main.x, main.y, main.w, main.h));
    // Each can be captured, at its own size.
    assert_eq!(capture_size(got[0].target), (1280, 720));
    assert_eq!(capture_size(got[1].target), (1920, 1080));

    // Resizing one restarts only that one.
    let (ga, gb) = (e.generation("a"), e.generation("b"));
    e.set(vec![want("a", 1920, 1080, Side::Right, false), want("b", 1920, 1080, Side::Right, false)]);
    let got2 = wait_assigned(&e, &["a", "b"]);
    assert_eq!(find(&got2[0].id).id, a.id);
    let a2 = displays::list().unwrap().into_iter().find(|d| d.id == got2[0].id).unwrap();
    assert_eq!((a2.w, a2.h), (1920, 1080));
    println!("generations a {ga}->{} b {gb}->{}", e.generation("a"), e.generation("b"));
    assert!(e.generation("a") > ga, "resized screen must restart its capture");
    assert_eq!(e.generation("b"), gb, "the other screen must not restart");
    assert_eq!(capture_size(got2[0].target), (1920, 1080));

    // Nothing wanted: the extra screens leave the desktop, the PC's screens are as before.
    e.set(vec![]);
    wait_idle(&e);
    let after = displays::list().unwrap();
    assert!(after.iter().all(|d| !d.is_virtual), "virtual screens still on the desktop: {after:?}");
    assert_eq!(physical(), before);
    e.shutdown();
}

#[test]
#[ignore]
fn only_this_device_switches_the_pc_screen_off_and_reverts_unless_kept() {
    if !installed() {
        return;
    }
    if std::env::var("LOWCAST_TEST_PANEL_OFF").ok().as_deref() != Some("1") {
        eprintln!("skipped: set LOWCAST_TEST_PANEL_OFF=1 (switches this PC's screen off for ~20 s)");
        return;
    }
    let before = physical();
    let e = Extend::start();
    e.set(vec![want("tv", 1920, 1080, Side::Right, true)]);
    let got = wait_assigned(&e, &["tv"]);
    let list = displays::list().unwrap();
    assert_eq!(list.len(), 1, "only the virtual screen should be on: {list:?}");
    assert!(list[0].is_virtual && list[0].primary && list[0].id == got[0].id);
    assert_eq!(capture_size(got[0].target), (1920, 1080));
    assert!(e.only_countdown().is_some());

    // Nobody presses Keep: the PC's screen comes back by itself.
    let t = Instant::now();
    while e.take_reverted().is_empty() {
        assert!(t.elapsed() < lowcast::extend::KEEP_WITHIN + Duration::from_secs(10), "did not revert");
        // The caller keeps asking for "only"; the manager must still refuse it.
        e.set(vec![want("tv", 1920, 1080, Side::Right, true)]);
        std::thread::sleep(Duration::from_millis(200));
    }
    e.set(vec![want("tv", 1920, 1080, Side::Right, true)]);
    wait_idle(&e);
    let back = physical();
    assert_eq!(back.iter().map(|d| &d.id).collect::<Vec<_>>(), before.iter().map(|d| &d.id).collect::<Vec<_>>(), "PC screens not back");
    assert!(back.iter().any(|d| d.primary));

    e.set(vec![]);
    wait_idle(&e);
    assert_eq!(physical(), before);
    e.shutdown();
}

// ----- a cast to a freshly made extra screen ---------------------------------------------

use lowcast::engine::{self, Settings};
use lowcast::protocol::*;
use std::io::BufReader;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

/// Fake receiver for one connection: returns video frames received until `stop`.
fn sink(stop: Arc<AtomicBool>) -> (std::net::SocketAddr, std::thread::JoinHandle<u64>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let h = std::thread::spawn(move || {
        let Ok((mut s, _)) = l.accept() else { return 0 };
        let hello = Hello {
            proto: PROTO_VERSION,
            name: "test sink".into(),
            display: DisplayInfo { w: 2560, h: 1440, fps: 60 },
            modes: vec![Mode { codec: Codec::H264, w: 2560, h: 1440, fps: 60 }],
            audio: false,
        };
        write_json_line(&mut s, &hello).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut r = BufReader::new(s);
        let t0 = Instant::now();
        loop {
            match read_json_line::<_, Start>(&mut r) {
                Ok(_) => break,
                Err(_) if t0.elapsed() < Duration::from_secs(20) && !stop.load(Ordering::Relaxed) => continue,
                Err(_) => return 0,
            }
        }
        let (mut frames, mut buf) = (0, Vec::new());
        while !stop.load(Ordering::Relaxed) {
            match read_frame(&mut r, &mut buf) {
                Ok((flags, _)) if flags & (FLAG_AUDIO | FLAG_CONFIG) == 0 => frames += 1,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => break,
            }
        }
        frames
    });
    (addr, h)
}

/// What the app does when a device is cast as an extra screen: wait for the screen, then
/// cast it at once. The first attempt must work (no "Connection lost, retrying").
#[test]
#[ignore]
fn casting_a_new_extra_screen_works_on_the_first_attempt() {
    if !installed() {
        return;
    }
    let before = physical();
    let ffmpeg = lowcast::find_tool("ffmpeg").expect("FFmpeg").to_string_lossy().into_owned();
    let e = Extend::start();
    for round in 0..3 {
        // Start from no extra screen on the desktop, like a fresh app start.
        e.set(vec![]);
        wait_idle(&e);
        let t = Instant::now();
        e.set(vec![want("tv", 2560, 1440, Side::Right, false)]);
        let a = wait_assigned(&e, &["tv"]).remove(0);
        let ready = t.elapsed();
        let s = Settings {
            ffmpeg: ffmpeg.clone(),
            monitor: 0,
            fps: Some(30),
            kbps: None,
            codec: Some(Codec::H264),
            max_size: None,
            upscale: false,
            encoder: None,
            audio: false,
            audio_device: None,
            burst_frames: 8,
            verbose: false,
            target: Some(a.target),
            skip_static: false,
        };
        let src = capture::probe_source_size(&s.capture_opts());
        let stop = Arc::new(AtomicBool::new(false));
        let (addr, h) = sink(stop.clone());
        let t = Instant::now();
        let mut preferred = None;
        let vol = Arc::new(AtomicU32::new(100));
        let res = src.as_ref().map_err(|e| anyhow::anyhow!("{e:#}")).and_then(|src| {
            engine::session(&s, *src, &[addr], &mut preferred, &vol, &mut || t.elapsed() > Duration::from_secs(6), &mut |_| {})
        });
        stop.store(true, Ordering::Relaxed);
        let frames = h.join().unwrap();
        println!("round {round}: screen ready after {ready:?}, target {:?}, probe {src:?}, session {res:?}, {frames} frames", a.target);
        assert!(src.is_ok() && res.is_ok() && frames > 30, "round {round}: first attempt failed: probe {src:?}, session {res:?}, frames {frames}");
    }
    e.set(vec![]);
    wait_idle(&e);
    assert_eq!(physical(), before);
    e.shutdown();
}

/// A screen being added or removed (by LowCast or anyone) must not end a cast of another
/// screen: Windows invalidates every Desktop Duplication session on a layout change.
#[test]
#[ignore]
fn a_layout_change_does_not_end_a_running_cast() {
    if !installed() {
        return;
    }
    let before = physical();
    let main = before.iter().find(|d| d.primary).unwrap().clone();
    let e = Extend::start();
    e.set(vec![]);
    wait_idle(&e);
    let s = Settings {
        ffmpeg: lowcast::find_tool("ffmpeg").expect("FFmpeg").to_string_lossy().into_owned(),
        monitor: 0,
        fps: Some(30),
        kbps: None,
        codec: Some(Codec::H264),
        max_size: Some((1920, 1080)),
        upscale: false,
        encoder: None,
        audio: false,
        audio_device: None,
        burst_frames: 8,
        verbose: false,
        target: main.capture,
        skip_static: false,
    };
    let src = capture::probe_source_size(&s.capture_opts()).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let (addr, h) = sink(stop.clone());
    let done = Arc::new(AtomicBool::new(false));
    let d2 = done.clone();
    let caster = std::thread::spawn(move || {
        let mut preferred = None;
        let vol = Arc::new(AtomicU32::new(100));
        engine::session(&s, src, &[addr], &mut preferred, &vol, &mut || d2.load(Ordering::Relaxed), &mut |_| {})
    });
    std::thread::sleep(Duration::from_secs(3));
    // Add a screen, then take it away again, while the main screen is being cast.
    e.set(vec![want("x", 1920, 1080, Side::Right, false)]);
    wait_assigned(&e, &["x"]);
    std::thread::sleep(Duration::from_secs(2));
    e.set(vec![]);
    wait_idle(&e);
    std::thread::sleep(Duration::from_secs(3));
    let alive = !caster.is_finished();
    done.store(true, Ordering::Relaxed);
    let res = caster.join().unwrap();
    stop.store(true, Ordering::Relaxed);
    let frames = h.join().unwrap();
    println!("cast still running after the changes: {alive}; session {res:?}; {frames} frames");
    assert_eq!(physical(), before);
    e.shutdown();
    assert!(alive && res.is_ok(), "the cast ended because of the layout change: {res:?}");
}
