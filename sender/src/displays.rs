//! The PC's displays: list them, change their mode and arrangement, and temporarily show
//! only some of them. Windows uses the Connecting and Configuring Displays (CCD) API and
//! maps each display to the Desktop Duplication adapter/output that FFmpeg's ddagrab
//! captures. Other systems: listing returns nothing yet.
//!
//! Capture on a multi-GPU PC: ddagrab's `output_idx` counts the outputs of the adapter its
//! D3D11 device was created on. `-f lavfi -i ddagrab=...` always creates its own device on
//! the default adapter (FFmpeg ignores `-filter_hw_device` for lavfi inputs), so outputs of
//! any other adapter cannot be captured that way. [`ffmpeg_capture_input`] therefore creates
//! the device explicitly (`-init_hw_device d3d11va=..:A`) and runs ddagrab as a source in
//! `-filter_complex`, which does receive that device. Frames stay D3D11 textures on adapter A.

use anyhow::{bail, Result};
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Display {
    /// Stable id across runs and reboots (the monitor's device interface path).
    pub id: String,
    /// GDI name, e.g. `\\.\DISPLAY1`.
    pub gdi_name: String,
    /// Monitor name as Windows shows it (EDID name), e.g. "BenQ GW2480" or "VDD by MTT".
    pub name: String,
    /// Created by the Virtual Display Driver.
    pub is_virtual: bool,
    pub primary: bool,
    /// Desktop position and current mode.
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub hz: f64,
    /// Where Desktop Duplication (ddagrab) finds it; None if DXGI does not list it.
    pub capture: Option<CaptureTarget>,
}

/// DXGI adapter index (as `IDXGIFactory1::EnumAdapters1` orders them) and output index on
/// that adapter (`IDXGIAdapter::EnumOutputs`), which is what ddagrab's output_idx means
/// for a D3D11 device created on that adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct CaptureTarget {
    pub adapter: u32,
    pub output: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Side {
    Left,
    Right,
    Above,
    Below,
}

// ---------------------------------------------------------------------------------------
// FFmpeg capture arguments (pure; used on Windows only)
// ---------------------------------------------------------------------------------------

/// Name of the D3D11 device created for capture in the FFmpeg command line.
pub const FFMPEG_DEVICE: &str = "lcdda";
/// Label of the captured video in `-filter_complex` (mapped with `-map "[lcv]"`).
pub const FFMPEG_LABEL: &str = "lcv";

/// The ddagrab source filter. `skip_static` = `dup_frames=0`: no frame is produced while
/// nothing on the display changes (a pointer move counts as a change).
pub fn ddagrab_filter(t: CaptureTarget, fps: u32, skip_static: bool) -> String {
    let mut f = format!("ddagrab=output_idx={}:framerate={}:draw_mouse=1", t.output, fps.max(1));
    if skip_static {
        f.push_str(":dup_frames=0");
    }
    f
}

/// FFmpeg arguments that capture `t` and map it as the (only) video stream of the output:
/// `-init_hw_device d3d11va=lcdda:A -filter_hw_device lcdda -filter_complex
/// "ddagrab=output_idx=N:framerate=F:draw_mouse=1[:dup_frames=0][lcv]" -map "[lcv]"`.
/// Put them where the `-f lavfi -i ddagrab` input used to be; frames are D3D11 textures on
/// adapter A (zero-copy into QSV via hwmap on Intel, into NVENC on NVIDIA).
/// FFmpeg forbids `-vf` on a stream fed by `-filter_complex`: pass further video filters
/// through [`ffmpeg_capture_graph`] instead. Input-only options such as `-probesize` must
/// not precede these (there is no `-i`), and other inputs (audio) need their own `-map`.
pub fn ffmpeg_capture_input(t: CaptureTarget, fps: u32, skip_static: bool) -> Vec<String> {
    ffmpeg_capture_graph(t, fps, skip_static, &[])
}

/// [`ffmpeg_capture_input`] with `filters` (e.g. `hwmap=derive_device=qsv`, `format=qsv`)
/// appended to the ddagrab chain; empty strings are skipped.
pub fn ffmpeg_capture_graph(t: CaptureTarget, fps: u32, skip_static: bool, filters: &[String]) -> Vec<String> {
    let mut chain = vec![ddagrab_filter(t, fps, skip_static)];
    chain.extend(filters.iter().filter(|f| !f.is_empty()).cloned());
    vec![
        "-init_hw_device".into(),
        format!("d3d11va={FFMPEG_DEVICE}:{}", t.adapter),
        "-filter_hw_device".into(),
        FFMPEG_DEVICE.into(),
        "-filter_complex".into(),
        format!("{}[{FFMPEG_LABEL}]", chain.join(",")),
        "-map".into(),
        format!("[{FFMPEG_LABEL}]"),
    ]
}

// ---------------------------------------------------------------------------------------
// Layout math (pure, unit tested)
// ---------------------------------------------------------------------------------------

/// A display's rectangle on the desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn right(&self) -> i32 {
        self.x + self.w as i32
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h as i32
    }
    /// Interiors intersect (touching edges do not count).
    pub fn overlaps(&self, o: &Rect) -> bool {
        self.x < o.right() && o.x < self.right() && self.y < o.bottom() && o.y < self.bottom()
    }
}

/// Top-left of `moving` when it sits on `side` of `anchor`, edges touching, top/left aligned.
pub fn place_next_to(moving: Rect, anchor: Rect, side: Side) -> (i32, i32) {
    match side {
        Side::Left => (anchor.x - moving.w as i32, anchor.y),
        Side::Right => (anchor.right(), anchor.y),
        Side::Above => (anchor.x, anchor.y - moving.h as i32),
        Side::Below => (anchor.x, anchor.bottom()),
    }
}

/// Push displays apart until none overlap. Displays in `pinned` never move; of an
/// overlapping pair the unpinned one moves out along the axis of least penetration, away
/// from the other's centre.
pub fn resolve_overlaps(rects: &mut [Rect], pinned: &[usize]) -> Result<()> {
    let n = rects.len();
    for _ in 0..(n * n * 4 + 4) {
        let mut moved = false;
        for a in 0..n {
            for b in 0..n {
                if a == b || !rects[a].overlaps(&rects[b]) || pinned.contains(&b) {
                    continue;
                }
                // Move b away from a.
                let (ra, rb) = (rects[a], rects[b]);
                let push_right = ra.right() - rb.x;
                let push_left = rb.right() - ra.x;
                let push_down = ra.bottom() - rb.y;
                let push_up = rb.bottom() - ra.y;
                let (ca_x, cb_x) = (ra.x * 2 + ra.w as i32, rb.x * 2 + rb.w as i32);
                let (ca_y, cb_y) = (ra.y * 2 + ra.h as i32, rb.y * 2 + rb.h as i32);
                let dx = if cb_x >= ca_x { push_right } else { -push_left };
                let dy = if cb_y >= ca_y { push_down } else { -push_up };
                if dx.abs() <= dy.abs() {
                    rects[b].x += dx;
                } else {
                    rects[b].y += dy;
                }
                moved = true;
            }
        }
        if !moved {
            return Ok(());
        }
    }
    bail!("could not arrange the displays without overlap")
}

/// New positions after moving `rects[moving]` to `side` of `rects[anchor]`: other displays
/// that would overlap are pushed out of the way, then everything is shifted so the primary
/// display stays at (0,0) (if the primary itself moves, the others move around it).
pub fn arrange(rects: &[Rect], primary: usize, moving: usize, anchor: usize, side: Side) -> Result<Vec<Rect>> {
    if moving == anchor {
        bail!("a display cannot be placed next to itself");
    }
    if moving >= rects.len() || anchor >= rects.len() || primary >= rects.len() {
        bail!("display index out of range");
    }
    let mut r = rects.to_vec();
    let (x, y) = place_next_to(r[moving], r[anchor], side);
    r[moving].x = x;
    r[moving].y = y;
    resolve_overlaps(&mut r, &[moving, anchor])?;
    let (ox, oy) = (r[primary].x, r[primary].y);
    for q in r.iter_mut() {
        q.x -= ox;
        q.y -= oy;
    }
    Ok(r)
}

/// Are some displays showing the same picture (Win+P "Duplicate")? They then share one
/// desktop source, so one GDI name. Windows picks this by itself for some new sets of
/// monitors, e.g. right after a virtual monitor is added.
pub fn cloned(list: &[Display]) -> bool {
    list.iter().enumerate().any(|(i, a)| list[..i].iter().any(|b| b.gdi_name.eq_ignore_ascii_case(&a.gdi_name)))
}

/// Indices (into `path_ids`, one monitor id per active path) of the paths to keep for
/// `show_only(wanted)`, in the order of `wanted` (the first becomes primary).
pub fn select_paths(path_ids: &[String], wanted: &[&str]) -> Result<Vec<usize>> {
    if wanted.is_empty() {
        bail!("at least one display must stay on");
    }
    let mut out = Vec::new();
    for w in wanted {
        let Some(i) = path_ids.iter().position(|p| p.eq_ignore_ascii_case(w)) else {
            bail!("display {w} is not active");
        };
        if !out.contains(&i) {
            out.push(i);
        }
    }
    Ok(out)
}

/// Decode an EDID PNP manufacturer id ("MTT", "BOE", ...) as `DISPLAYCONFIG_TARGET_DEVICE_NAME`
/// reports it (the two EDID bytes read little-endian).
pub fn edid_manufacturer(id: u16) -> String {
    let v = id.swap_bytes();
    let c = |s: u16| (b'A' - 1 + ((v >> s) & 0x1f) as u8) as char;
    [c(10), c(5), c(0)].iter().collect()
}

/// The Virtual Display Driver's monitors: its EDID (Driver.cpp `hardcodedEdid`, and
/// `modifyEdid` forces the same id onto custom EDIDs unless PreventMonitorSpoof is set) has
/// manufacturer "MTT", product 0x1337 and the name "VDD by MTT", so Windows gives the
/// monitor a device path `\\?\DISPLAY#MTT1337#...`.
fn looks_like_vdd(path: &str, name: &str, edid: Option<(u16, u16)>) -> bool {
    crate::vdd::is_vdd_monitor(path, name)
        || matches!(edid, Some((m, 0x1337)) if edid_manufacturer(m) == "MTT")
}

// ---------------------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------------------

/// Active displays, primary first.
pub fn list() -> Result<Vec<Display>> {
    #[cfg(windows)]
    {
        imp::list()
    }
    #[cfg(not(windows))]
    {
        Ok(Vec::new())
    }
}

/// GPUs as DXGI lists them: (adapter index, description, LUID packed as high<<32 | low).
pub fn adapters() -> Vec<(u32, String, u64)> {
    #[cfg(windows)]
    {
        imp::adapters()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Modes the display supports: (width, height, Hz), largest first, no duplicates.
pub fn modes(id: &str) -> Result<Vec<(u32, u32, u32)>> {
    #[cfg(windows)]
    {
        imp::modes(&find(id)?.gdi_name)
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        bail!("display modes are only supported on Windows")
    }
}

/// Change a display's resolution and refresh rate (persisted like Display settings does).
pub fn set_mode(id: &str, w: u32, h: u32, hz: u32) -> Result<()> {
    #[cfg(windows)]
    {
        imp::set_mode(id, w, h, hz)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, w, h, hz);
        bail!("changing display modes is only supported on Windows")
    }
}

/// Move a display so it sits on `side` of `next_to`, edges touching, top/left aligned.
pub fn place(id: &str, next_to: &str, side: Side) -> Result<()> {
    #[cfg(windows)]
    {
        let ds = list()?;
        let idx = |want: &str| ds.iter().position(|d| d.id.eq_ignore_ascii_case(want));
        let (Some(m), Some(a)) = (idx(id), idx(next_to)) else {
            bail!("display not found (is it active?)");
        };
        let p = ds.iter().position(|d| d.primary).unwrap_or(0);
        let rects: Vec<Rect> = ds.iter().map(|d| Rect { x: d.x, y: d.y, w: d.w, h: d.h }).collect();
        let new = arrange(&rects, p, m, a, side)?;
        let pos: Vec<(String, i32, i32)> = ds.iter().zip(&new).map(|(d, r)| (d.id.clone(), r.x, r.y)).collect();
        imp::set_positions(&pos, true)
    }
    #[cfg(not(windows))]
    {
        let _ = (id, next_to, side);
        bail!("arranging displays is only supported on Windows")
    }
}

/// Make every connected display (including newly added virtual ones) active and extend
/// the desktop across them (Win+P "Extend"). Saved, like Display settings does.
pub fn set_extend_all() -> Result<()> {
    #[cfg(windows)]
    {
        imp::set_extend_all()
    }
    #[cfg(not(windows))]
    {
        bail!("extending the desktop is only supported on Windows")
    }
}

/// Take these displays off the desktop (they stay connected) and save that layout, the way
/// Display settings' "Disconnect this display" does. The main display moves to another
/// one if it is among them. Ids not on the desktop are ignored.
pub fn switch_off(ids: &[&str]) -> Result<()> {
    #[cfg(windows)]
    {
        imp::switch_off(ids)
    }
    #[cfg(not(windows))]
    {
        let _ = ids;
        bail!("changing the display layout is only supported on Windows")
    }
}

/// Put these connected displays on the desktop (each with its own part of it; Windows
/// places them) and save that, the opposite of [`switch_off`]. Other displays that are
/// off stay off. Ids already on the desktop are ignored.
pub fn switch_on(ids: &[&str]) -> Result<()> {
    #[cfg(windows)]
    {
        imp::switch_on(ids)
    }
    #[cfg(not(windows))]
    {
        let _ = ids;
        bail!("changing the display layout is only supported on Windows")
    }
}

/// End "Duplicate" between displays: each duplicated display gets its own part of the
/// desktop (Windows places it next to the others; use `place` after). Saved. Returns
/// whether anything changed. Unlike Win+P "Extend" this does not depend on what Windows
/// remembered for this set of monitors, which can itself be a duplicate.
pub fn unclone() -> Result<bool> {
    #[cfg(windows)]
    {
        imp::unclone()
    }
    #[cfg(not(windows))]
    {
        Ok(false)
    }
}

/// Connected displays that are not showing part of the desktop (monitor names).
pub fn inactive_connected() -> Result<Vec<String>> {
    #[cfg(windows)]
    {
        imp::inactive_connected()
    }
    #[cfg(not(windows))]
    {
        Ok(Vec::new())
    }
}

#[cfg(windows)]
fn find(id: &str) -> Result<Display> {
    list()?
        .into_iter()
        .find(|d| d.id.eq_ignore_ascii_case(id))
        .ok_or_else(|| anyhow::anyhow!("display {id} is not active"))
}

/// A temporary display layout. Dropping it (or `revert`) restores the layout that was
/// active before; it is never saved, so a crash or reboot also restores it.
pub struct TempLayout {
    #[cfg(windows)]
    saved: Option<imp::Saved>,
    #[cfg(not(windows))]
    _private: (),
}

impl TempLayout {
    pub fn revert(mut self) -> Result<()> {
        #[cfg(windows)]
        {
            match self.saved.take() {
                Some(s) => imp::restore(&s),
                None => Ok(()),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = &mut self;
            Ok(())
        }
    }
}

impl Drop for TempLayout {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(s) = self.saved.take() {
            let _ = imp::restore(&s);
        }
    }
}

/// Show the desktop only on these displays (e.g. "receiver only": the laptop panel off).
/// The first id becomes the primary display.
pub fn show_only(ids: &[&str]) -> Result<TempLayout> {
    #[cfg(windows)]
    {
        Ok(TempLayout { saved: Some(imp::show_only(ids)?) })
    }
    #[cfg(not(windows))]
    {
        let _ = ids;
        bail!("changing the display layout is only supported on Windows")
    }
}

// ---------------------------------------------------------------------------------------
// Windows implementation
// ---------------------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::{looks_like_vdd, select_paths, CaptureTarget, Display, Rect};
    use anyhow::{bail, Context, Result};
    use std::collections::HashMap;
    use windows::core::PCWSTR;
    use windows::Win32::Devices::Display::*;
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    use windows::Win32::Graphics::Gdi::*;

    pub type Paths = Vec<DISPLAYCONFIG_PATH_INFO>;
    pub type Modes = Vec<DISPLAYCONFIG_MODE_INFO>;

    /// (monitor id, x, y, w, h) of every active path, sorted: compares layouts.
    pub type Signature = Vec<(String, i32, i32, u32, u32)>;

    pub struct Saved {
        paths: Paths,
        modes: Modes,
        signature: Signature,
    }

    fn wstr(s: &[u16]) -> String {
        let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
        String::from_utf16_lossy(&s[..n])
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn luid_u64(l: LUID) -> u64 {
        ((l.HighPart as u32 as u64) << 32) | l.LowPart as u64
    }

    pub fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<(Paths, Modes)> {
        for _ in 0..8 {
            let (mut np, mut nm) = (0u32, 0u32);
            let e = unsafe { GetDisplayConfigBufferSizes(flags, &mut np, &mut nm) };
            if e != ERROR_SUCCESS {
                bail!("GetDisplayConfigBufferSizes failed: {e:?}");
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
            let e = unsafe { QueryDisplayConfig(flags, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None) };
            if e == ERROR_INSUFFICIENT_BUFFER {
                continue; // the configuration changed between the two calls
            }
            if e != ERROR_SUCCESS {
                bail!("QueryDisplayConfig failed: {e:?}");
            }
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            return Ok((paths, modes));
        }
        bail!("QueryDisplayConfig kept changing")
    }

    fn source_gdi_name(p: &DISPLAYCONFIG_PATH_INFO) -> String {
        let mut r = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        r.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        r.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        r.header.adapterId = p.sourceInfo.adapterId;
        r.header.id = p.sourceInfo.id;
        if unsafe { DisplayConfigGetDeviceInfo(&mut r.header) } != 0 {
            return String::new();
        }
        wstr(&r.viewGdiDeviceName)
    }

    pub struct TargetName {
        pub name: String,
        pub path: String,
        pub edid: Option<(u16, u16)>,
    }

    pub fn target_name(adapter: LUID, id: u32) -> TargetName {
        let mut r = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
        r.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
        r.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
        r.header.adapterId = adapter;
        r.header.id = id;
        if unsafe { DisplayConfigGetDeviceInfo(&mut r.header) } != 0 {
            return TargetName { name: String::new(), path: String::new(), edid: None };
        }
        // Bit 2 of the flags bitfield: edidIdsValid.
        let bits = unsafe { r.flags.Anonymous.Anonymous._bitfield };
        let edid = (bits & 4 != 0).then_some((r.edidManufactureId, r.edidProductCodeId));
        TargetName { name: wstr(&r.monitorFriendlyDeviceName), path: wstr(&r.monitorDevicePath), edid }
    }

    fn path_monitor_id(p: &DISPLAYCONFIG_PATH_INFO) -> String {
        let t = target_name(p.targetInfo.adapterId, p.targetInfo.id);
        if t.path.is_empty() {
            // Should not happen; keep ids unique anyway.
            format!("target:{:016x}:{}", luid_u64(p.targetInfo.adapterId), p.targetInfo.id)
        } else {
            t.path
        }
    }

    fn source_mode_idx(p: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> Option<usize> {
        let i = unsafe { p.sourceInfo.Anonymous.modeInfoIdx };
        (i != DISPLAYCONFIG_PATH_MODE_IDX_INVALID && (i as usize) < modes.len() && modes[i as usize].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            .then_some(i as usize)
    }

    fn target_mode_idx(p: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> Option<usize> {
        let i = unsafe { p.targetInfo.Anonymous.modeInfoIdx };
        (i != DISPLAYCONFIG_PATH_MODE_IDX_INVALID && (i as usize) < modes.len() && modes[i as usize].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
            .then_some(i as usize)
    }

    fn rect_of(p: &DISPLAYCONFIG_PATH_INFO, modes: &[DISPLAYCONFIG_MODE_INFO]) -> Option<Rect> {
        let m = unsafe { modes[source_mode_idx(p, modes)?].Anonymous.sourceMode };
        Some(Rect { x: m.position.x, y: m.position.y, w: m.width, h: m.height })
    }

    /// GDI device name (`\\.\DISPLAY1`) -> where DXGI lists it.
    fn dxgi_outputs() -> HashMap<String, CaptureTarget> {
        let mut out = HashMap::new();
        let Ok(f) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else { return out };
        let mut a = 0u32;
        while let Ok(ad) = unsafe { f.EnumAdapters1(a) } {
            let mut o = 0u32;
            while let Ok(op) = unsafe { ad.EnumOutputs(o) } {
                if let Ok(d) = unsafe { op.GetDesc() } {
                    out.entry(wstr(&d.DeviceName).to_ascii_uppercase()).or_insert(CaptureTarget { adapter: a, output: o });
                }
                o += 1;
            }
            a += 1;
        }
        out
    }

    pub fn adapters() -> Vec<(u32, String, u64)> {
        let mut v = Vec::new();
        let Ok(f) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else { return v };
        let mut a = 0u32;
        while let Ok(ad) = unsafe { f.EnumAdapters1(a) } {
            if let Ok(d) = unsafe { ad.GetDesc1() } {
                v.push((a, wstr(&d.Description), luid_u64(d.AdapterLuid)));
            }
            a += 1;
        }
        v
    }

    pub fn list() -> Result<Vec<Display>> {
        let (paths, modes) = query(QDC_ONLY_ACTIVE_PATHS)?;
        let dxgi = dxgi_outputs();
        let mut v = Vec::new();
        for p in &paths {
            if p.flags & DISPLAYCONFIG_PATH_ACTIVE == 0 {
                continue;
            }
            let Some(r) = rect_of(p, &modes) else { continue };
            let gdi = source_gdi_name(p);
            let t = target_name(p.targetInfo.adapterId, p.targetInfo.id);
            let rr = p.targetInfo.refreshRate;
            let mut hz = if rr.Denominator != 0 { rr.Numerator as f64 / rr.Denominator as f64 } else { 0.0 };
            if hz <= 0.0 {
                if let Some(ti) = target_mode_idx(p, &modes) {
                    let vs = unsafe { modes[ti].Anonymous.targetMode.targetVideoSignalInfo.vSyncFreq };
                    if vs.Denominator != 0 {
                        hz = vs.Numerator as f64 / vs.Denominator as f64;
                    }
                }
            }
            let id = if t.path.is_empty() { path_monitor_id(p) } else { t.path.clone() };
            // Built-in panels usually have no EDID name.
            let name = if !t.name.is_empty() {
                t.name.clone()
            } else if p.targetInfo.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL {
                "Built-in display".to_string()
            } else {
                gdi.trim_start_matches("\\\\.\\").to_string()
            };
            v.push(Display {
                is_virtual: looks_like_vdd(&t.path, &t.name, t.edid),
                id,
                capture: dxgi.get(&gdi.to_ascii_uppercase()).copied(),
                gdi_name: gdi,
                name,
                primary: r.x == 0 && r.y == 0,
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
                hz: (hz * 1000.0).round() / 1000.0,
            });
        }
        v.sort_by_key(|d| (!d.primary, d.x, d.y));
        Ok(v)
    }

    pub fn modes(gdi: &str) -> Result<Vec<(u32, u32, u32)>> {
        let name = wide(gdi);
        let mut out = Vec::new();
        let mut i = 0u32;
        loop {
            let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
            if !unsafe { EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm) }.as_bool() {
                break;
            }
            out.push((dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency));
            i += 1;
        }
        if out.is_empty() {
            bail!("Windows lists no modes for {gdi}");
        }
        out.sort_by(|a, b| b.cmp(a));
        out.dedup();
        Ok(out)
    }

    /// ChangeDisplaySettingsExW rather than CCD: it takes exactly the modes that
    /// EnumDisplaySettingsW lists (what `modes()` offers), selects the refresh rate directly,
    /// and CDS_UPDATEREGISTRY persists it like Display settings. With CCD the refresh rate
    /// lives in the target mode (pixel clock, sync timings), which cannot be built by hand;
    /// invalidating it and letting SDC_ALLOW_CHANGES choose gives no refresh guarantee.
    pub fn set_mode(id: &str, w: u32, h: u32, hz: u32) -> Result<()> {
        let d = super::find(id)?;
        let avail = modes(&d.gdi_name)?;
        if !avail.contains(&(w, h, hz)) {
            bail!("{} does not support {w}x{h} @ {hz} Hz", d.name);
        }
        let name = wide(&d.gdi_name);
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        if !unsafe { EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool() {
            bail!("could not read the current mode of {}", d.name);
        }
        dm.dmPelsWidth = w;
        dm.dmPelsHeight = h;
        dm.dmDisplayFrequency = hz;
        dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
        for flags in [CDS_TEST, CDS_UPDATEREGISTRY] {
            let r = unsafe { ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(&dm), None, flags, None) };
            if r != DISP_CHANGE_SUCCESSFUL {
                bail!("Windows refused {w}x{h} @ {hz} Hz on {} (code {})", d.name, r.0);
            }
        }
        // A bigger mode can overlap a neighbour; push neighbours out (the changed display stays).
        let ds = list()?;
        let mut rects: Vec<Rect> = ds.iter().map(|d| Rect { x: d.x, y: d.y, w: d.w, h: d.h }).collect();
        let me = ds.iter().position(|x| x.id.eq_ignore_ascii_case(id));
        let before = rects.clone();
        let pinned: Vec<usize> = me.into_iter().chain(ds.iter().position(|d| d.primary)).collect();
        super::resolve_overlaps(&mut rects, &pinned)?;
        if rects != before {
            let pos: Vec<(String, i32, i32)> = ds.iter().zip(&rects).map(|(d, r)| (d.id.clone(), r.x, r.y)).collect();
            set_positions(&pos, true)?;
        }
        Ok(())
    }

    fn apply(paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO], flags: SET_DISPLAY_CONFIG_FLAGS) -> Result<()> {
        let r = unsafe { SetDisplayConfig(Some(paths), Some(modes), flags) };
        if r != 0 {
            bail!("SetDisplayConfig failed (error {r})");
        }
        Ok(())
    }

    /// Move displays (by id) to new desktop positions in one atomic change.
    pub fn set_positions(pos: &[(String, i32, i32)], save: bool) -> Result<()> {
        let (paths, mut modes) = query(QDC_ONLY_ACTIVE_PATHS)?;
        for p in &paths {
            let id = path_monitor_id(p);
            if let (Some((_, x, y)), Some(mi)) = (pos.iter().find(|(i, _, _)| i.eq_ignore_ascii_case(&id)), source_mode_idx(p, &modes)) {
                modes[mi].Anonymous.sourceMode.position.x = *x;
                modes[mi].Anonymous.sourceMode.position.y = *y;
            }
        }
        let mut flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
        if save {
            flags = flags | SDC_SAVE_TO_DATABASE;
        }
        apply(&paths, &modes, flags)
    }

    pub fn signature() -> Result<Signature> {
        let (paths, modes) = query(QDC_ONLY_ACTIVE_PATHS)?;
        Ok(signature_of(&paths, &modes))
    }

    fn signature_of(paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO]) -> Signature {
        let mut s: Signature = paths
            .iter()
            .filter(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0)
            .filter_map(|p| rect_of(p, modes).map(|r| (path_monitor_id(p).to_ascii_uppercase(), r.x, r.y, r.w, r.h)))
            .collect();
        s.sort();
        s
    }

    /// The paths at `keep` (first = new primary at 0,0) with a compacted mode array.
    pub fn subset_config(paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO], keep: &[usize]) -> Result<(Paths, Modes)> {
        let mut new_paths = Vec::new();
        let mut new_modes: Modes = Vec::new();
        let mut remap: HashMap<u32, u32> = HashMap::new();
        let mut map = |idx: u32, new_modes: &mut Modes| -> u32 {
            if idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID || idx as usize >= modes.len() {
                return DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            }
            *remap.entry(idx).or_insert_with(|| {
                new_modes.push(modes[idx as usize]);
                (new_modes.len() - 1) as u32
            })
        };
        for &k in keep {
            let mut p = *paths.get(k).context("path index out of range")?;
            unsafe {
                p.sourceInfo.Anonymous.modeInfoIdx = map(p.sourceInfo.Anonymous.modeInfoIdx, &mut new_modes);
                p.targetInfo.Anonymous.modeInfoIdx = map(p.targetInfo.Anonymous.modeInfoIdx, &mut new_modes);
            }
            new_paths.push(p);
        }
        let first = new_paths.first().context("no display selected")?;
        let origin = source_mode_idx(first, &new_modes).map(|i| unsafe { new_modes[i].Anonymous.sourceMode.position });
        if let Some(o) = origin {
            for m in new_modes.iter_mut().filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE) {
                unsafe {
                    m.Anonymous.sourceMode.position.x -= o.x;
                    m.Anonymous.sourceMode.position.y -= o.y;
                }
            }
        }
        Ok((new_paths, new_modes))
    }

    pub fn show_only(ids: &[&str]) -> Result<Saved> {
        let (paths, modes) = query(QDC_ONLY_ACTIVE_PATHS)?;
        let path_ids: Vec<String> = paths.iter().map(path_monitor_id).collect();
        let keep = select_paths(&path_ids, ids)?;
        let saved = Saved { signature: signature_of(&paths, &modes), paths: paths.clone(), modes: modes.clone() };
        let (np, nm) = subset_config(&paths, &modes, &keep)?;
        // Not SDC_SAVE_TO_DATABASE: the saved layout stays the one Windows returns to.
        apply(&np, &nm, SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES)?;
        Ok(saved)
    }

    pub fn switch_off(ids: &[&str]) -> Result<()> {
        let (paths, modes) = query(QDC_ONLY_ACTIVE_PATHS)?;
        let off = |i: usize| ids.iter().any(|w| w.eq_ignore_ascii_case(&path_monitor_id(&paths[i])));
        let mut keep: Vec<usize> = (0..paths.len()).filter(|&i| !off(i)).collect();
        if keep.len() == paths.len() {
            return Ok(());
        }
        if keep.is_empty() {
            bail!("that would switch off every display");
        }
        // The main display (at 0,0) first, so it stays the main one.
        keep.sort_by_key(|&i| rect_of(&paths[i], &modes).map(|r| (r.x, r.y) != (0, 0)).unwrap_or(true));
        let (np, nm) = subset_config(&paths, &modes, &keep)?;
        apply(&np, &nm, SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE)
    }

    pub fn restore(s: &Saved) -> Result<()> {
        let db = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_USE_DATABASE_CURRENT) };
        if db == 0 && signature().map(|g| g == s.signature).unwrap_or(false) {
            return Ok(());
        }
        // The database layout differs from what was active (it was unsaved, or a monitor
        // came or went): put back exactly what was there.
        match apply(&s.paths, &s.modes, SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES) {
            Ok(()) => Ok(()),
            Err(e) if db == 0 => {
                // The database layout is applied; good enough when the old one is impossible.
                let _ = e;
                Ok(())
            }
            Err(e) => Err(e.context(format!("restoring the display layout failed (database restore error {db})"))),
        }
    }

    pub fn inactive_connected() -> Result<Vec<String>> {
        let (all, _) = query(QDC_ALL_PATHS)?;
        let (active, _) = query(QDC_ONLY_ACTIVE_PATHS)?;
        let key = |p: &DISPLAYCONFIG_PATH_INFO| (luid_u64(p.targetInfo.adapterId), p.targetInfo.id);
        let on: Vec<(u64, u32)> = active.iter().map(key).collect();
        let mut out: Vec<(u64, u32)> = Vec::new();
        for p in &all {
            if p.targetInfo.targetAvailable.as_bool() && !on.contains(&key(p)) && !out.contains(&key(p)) {
                out.push(key(p));
            }
        }
        Ok(out
            .into_iter()
            .map(|(a, id)| {
                let l = LUID { LowPart: a as u32, HighPart: (a >> 32) as i32 };
                let t = target_name(l, id);
                if t.name.is_empty() { t.path } else { t.name }
            })
            .collect())
    }

    pub fn switch_on(ids: &[&str]) -> Result<()> {
        let (all, modes) = query(QDC_ALL_PATHS)?;
        let target = |p: &DISPLAYCONFIG_PATH_INFO| (luid_u64(p.targetInfo.adapterId), p.targetInfo.id);
        let source = |p: &DISPLAYCONFIG_PATH_INFO| (luid_u64(p.sourceInfo.adapterId), p.sourceInfo.id);
        let mut keep: Paths = all.iter().filter(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0).copied().collect();
        let n = keep.len();
        for p in &all {
            let wanted = || ids.iter().any(|w| w.eq_ignore_ascii_case(&path_monitor_id(p)));
            // One path per display, each on a desktop source nobody else shows (no duplicate).
            if !p.targetInfo.targetAvailable.as_bool() || keep.iter().any(|k| target(k) == target(p) || source(k) == source(p)) || !wanted() {
                continue;
            }
            let mut q = *p;
            q.flags |= DISPLAYCONFIG_PATH_ACTIVE;
            q.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            q.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            keep.push(q);
        }
        if keep.len() == n {
            return Ok(());
        }
        apply(&keep, &modes, SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE)
    }

    pub fn unclone() -> Result<bool> {
        let (active, modes) = query(QDC_ONLY_ACTIVE_PATHS)?;
        let (all, _) = query(QDC_ALL_PATHS)?;
        let src = |p: &DISPLAYCONFIG_PATH_INFO| (luid_u64(p.sourceInfo.adapterId), p.sourceInfo.id);
        let tgt = |p: &DISPLAYCONFIG_PATH_INFO| (luid_u64(p.targetInfo.adapterId), p.targetInfo.id);
        let mut used: Vec<(u64, u32)> = Vec::new();
        let mut out: Paths = Vec::new();
        let mut changed = false;
        for p in &active {
            if !used.contains(&src(p)) {
                used.push(src(p));
                out.push(*p);
                continue;
            }
            // Same target, a source nobody shows: QDC_ALL_PATHS lists every valid pairing.
            let q = all
                .iter()
                .find(|q| tgt(q) == tgt(p) && !used.contains(&src(q)) && !active.iter().any(|a| src(a) == src(q)))
                .with_context(|| format!("no free desktop for duplicated display {}", path_monitor_id(p)))?;
            let mut q = *q;
            q.flags |= DISPLAYCONFIG_PATH_ACTIVE;
            q.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            q.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            used.push(src(&q));
            out.push(q);
            changed = true;
        }
        if !changed {
            return Ok(false);
        }
        apply(&out, &modes, SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE)?;
        Ok(true)
    }

    pub fn set_extend_all() -> Result<()> {
        let r = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_PATH_ORDER_CHANGES) };
        if r == 0 && inactive_connected()?.is_empty() {
            return Ok(());
        }
        // Fallback: keep the active paths and switch on one path for every connected but
        // inactive target, letting Windows pick its mode and position.
        let (all, modes) = query(QDC_ALL_PATHS)?;
        let mut keep: Paths = all.iter().filter(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0).copied().collect();
        let target = |p: &DISPLAYCONFIG_PATH_INFO| (luid_u64(p.targetInfo.adapterId), p.targetInfo.id);
        let source = |p: &DISPLAYCONFIG_PATH_INFO| (luid_u64(p.sourceInfo.adapterId), p.sourceInfo.id);
        for p in &all {
            if !p.targetInfo.targetAvailable.as_bool() || keep.iter().any(|k| target(k) == target(p)) || keep.iter().any(|k| source(k) == source(p)) {
                continue;
            }
            let mut q = *p;
            q.flags |= DISPLAYCONFIG_PATH_ACTIVE;
            q.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            q.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            keep.push(q);
        }
        apply(&keep, &modes, SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE)
            .with_context(|| format!("extend topology returned {r}; enabling the remaining displays failed"))?;
        let left = inactive_connected()?;
        if !left.is_empty() {
            bail!("these displays are still off: {}", left.join(", "));
        }
        Ok(())
    }

    #[cfg(test)]
    pub mod testing {
        use super::*;

        /// (monitor path, EDID ids) of every active path.
        pub fn active_edids() -> Vec<(String, Option<(u16, u16)>)> {
            let (paths, _) = query(QDC_ONLY_ACTIVE_PATHS).unwrap();
            paths.iter().map(|p| target_name(p.targetInfo.adapterId, p.targetInfo.id)).map(|t| (t.path, t.edid)).collect()
        }

        /// Synthetic active path with source/target mode indices.
        pub fn path(src_mode: u32, tgt_mode: u32, target_id: u32) -> DISPLAYCONFIG_PATH_INFO {
            let mut p = DISPLAYCONFIG_PATH_INFO::default();
            p.flags = DISPLAYCONFIG_PATH_ACTIVE;
            p.targetInfo.id = target_id;
            p.sourceInfo.id = target_id;
            p.sourceInfo.Anonymous.modeInfoIdx = src_mode;
            p.targetInfo.Anonymous.modeInfoIdx = tgt_mode;
            p
        }
        pub fn source(x: i32, y: i32, w: u32, h: u32) -> DISPLAYCONFIG_MODE_INFO {
            let mut m = DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, ..Default::default() };
            m.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE { width: w, height: h, ..Default::default() };
            m.Anonymous.sourceMode.position.x = x;
            m.Anonymous.sourceMode.position.y = y;
            m
        }
        pub fn target(id: u32) -> DISPLAYCONFIG_MODE_INFO {
            DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, id, ..Default::default() }
        }
        pub fn src_idx(p: &DISPLAYCONFIG_PATH_INFO) -> u32 {
            unsafe { p.sourceInfo.Anonymous.modeInfoIdx }
        }
        pub fn tgt_idx(p: &DISPLAYCONFIG_PATH_INFO) -> u32 {
            unsafe { p.targetInfo.Anonymous.modeInfoIdx }
        }
        pub fn pos(m: &DISPLAYCONFIG_MODE_INFO) -> (i32, i32) {
            unsafe { (m.Anonymous.sourceMode.position.x, m.Anonymous.sourceMode.position.y) }
        }
    }
}

#[cfg(all(windows, test))]
pub(crate) fn live_signature() -> Result<Vec<(String, i32, i32, u32, u32)>> {
    imp::signature()
}

// ---------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    fn no_overlaps(v: &[Rect]) {
        for (i, a) in v.iter().enumerate() {
            for b in &v[i + 1..] {
                assert!(!a.overlaps(b), "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn place_each_side() {
        let anchor = r(0, 0, 1920, 1080);
        let m = r(500, 500, 1280, 720);
        assert_eq!(place_next_to(m, anchor, Side::Right), (1920, 0));
        assert_eq!(place_next_to(m, anchor, Side::Left), (-1280, 0));
        assert_eq!(place_next_to(m, anchor, Side::Above), (0, -720));
        assert_eq!(place_next_to(m, anchor, Side::Below), (0, 1080));
        // Anchor itself at negative coordinates.
        let a2 = r(-2560, -300, 2560, 1440);
        assert_eq!(place_next_to(m, a2, Side::Left), (-3840, -300));
        assert_eq!(place_next_to(m, a2, Side::Right), (0, -300));
        assert_eq!(place_next_to(m, a2, Side::Above), (-2560, -1020));
        assert_eq!(place_next_to(m, a2, Side::Below), (-2560, 1140));
    }

    #[test]
    fn temp_layout_can_move_between_threads() {
        fn send<T: Send + 'static>() {}
        send::<TempLayout>();
    }

    #[test]
    fn rect_overlap_edges() {
        assert!(!r(0, 0, 10, 10).overlaps(&r(10, 0, 10, 10)), "touching is not overlapping");
        assert!(r(0, 0, 10, 10).overlaps(&r(9, 9, 10, 10)));
        assert!(!r(-10, -10, 10, 10).overlaps(&r(0, 0, 5, 5)));
    }

    #[test]
    fn arrange_keeps_primary_at_origin() {
        // primary 0, virtual 1 currently right of it; move it left.
        let v = vec![r(0, 0, 1920, 1080), r(1920, 0, 1280, 720)];
        for side in [Side::Left, Side::Right, Side::Above, Side::Below] {
            let out = arrange(&v, 0, 1, 0, side).unwrap();
            assert_eq!((out[0].x, out[0].y), (0, 0), "{side:?}");
            let (x, y) = place_next_to(v[1], v[0], side);
            assert_eq!((out[1].x, out[1].y), (x, y), "{side:?}");
            no_overlaps(&out);
        }
        // Moving the primary: the others shift so the primary is still at 0,0.
        let out = arrange(&v, 0, 0, 1, Side::Right).unwrap();
        assert_eq!((out[0].x, out[0].y), (0, 0));
        assert_eq!((out[1].x, out[1].y), (-1280, 0));
        no_overlaps(&out);
        assert!(arrange(&v, 0, 1, 1, Side::Left).is_err());
        assert!(arrange(&v, 0, 5, 1, Side::Left).is_err());
    }

    #[test]
    fn arrange_pushes_displaced_neighbours() {
        // Three in a row: P | A | B. Put B left of P: fine. Put B right of P: A must move.
        let v = vec![r(0, 0, 1920, 1080), r(1920, 0, 1920, 1080), r(3840, 0, 1280, 720)];
        let out = arrange(&v, 0, 2, 0, Side::Right).unwrap();
        assert_eq!((out[2].x, out[2].y), (1920, 0));
        assert_eq!((out[0].x, out[0].y), (0, 0));
        no_overlaps(&out);
        let out = arrange(&v, 0, 2, 0, Side::Left).unwrap();
        assert_eq!((out[2].x, out[2].y), (-1280, 0));
        assert_eq!(out[1], v[1], "an untouched display stays");
        no_overlaps(&out);
        // Below a display at negative coordinates.
        let v = vec![r(0, 0, 1920, 1080), r(-1280, -720, 1280, 720), r(-1280, 0, 1280, 720)];
        let out = arrange(&v, 0, 2, 1, Side::Above).unwrap();
        assert_eq!((out[2].x, out[2].y), (-1280, -1440));
        no_overlaps(&out);
    }

    #[test]
    fn select_paths_rules() {
        let ids: Vec<String> = ["\\\\?\\DISPLAY#BOE0A1B#1", "\\\\?\\DISPLAY#MTT1337#2", "\\\\?\\DISPLAY#MTT1337#3"].iter().map(|s| s.to_string()).collect();
        assert_eq!(select_paths(&ids, &["\\\\?\\display#mtt1337#3"]).unwrap(), vec![2]);
        assert_eq!(select_paths(&ids, &[&ids[2], &ids[0], &ids[2]]).unwrap(), vec![2, 0], "order kept, duplicates dropped");
        assert!(select_paths(&ids, &[]).is_err());
        assert!(select_paths(&ids, &["nope"]).is_err());
    }

    #[test]
    fn duplicate_mode_is_detected_by_shared_gdi_name() {
        let d = |gdi: &str| Display { id: gdi.into(), gdi_name: gdi.into(), name: String::new(), is_virtual: false, primary: false, x: 0, y: 0, w: 1, h: 1, hz: 60.0, capture: None };
        assert!(!cloned(&[d(r"\\.\DISPLAY1"), d(r"\\.\DISPLAY2")]));
        assert!(cloned(&[d(r"\\.\DISPLAY1"), d(r"\\.\DISPLAY2"), d(r"\\.\display1")]));
        assert!(!cloned(&[]));
    }

    #[test]
    fn vdd_identification() {
        // EDID bytes 0x36 0x94 = "MTT"; DISPLAYCONFIG reports them little-endian.
        assert_eq!(edid_manufacturer(0x9436), "MTT");
        assert!(looks_like_vdd("\\\\?\\DISPLAY#MTT1337#5&2a3f&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}", "", None));
        assert!(looks_like_vdd("", "VDD by MTT", None));
        assert!(looks_like_vdd("", "custom", Some((0x9436, 0x1337))));
        assert!(!looks_like_vdd("\\\\?\\DISPLAY#BOE0A1B#4&1&UID8388688#{e6f07b5f}", "Built-in display", Some((0xe509, 0x0a1b))));
    }

    #[test]
    fn ffmpeg_args_shape() {
        let t = CaptureTarget { adapter: 1, output: 2 };
        let a = ffmpeg_capture_input(t, 60, true);
        assert_eq!(
            a,
            vec![
                "-init_hw_device",
                "d3d11va=lcdda:1",
                "-filter_hw_device",
                "lcdda",
                "-filter_complex",
                "ddagrab=output_idx=2:framerate=60:draw_mouse=1:dup_frames=0[lcv]",
                "-map",
                "[lcv]"
            ]
        );
        let g = ffmpeg_capture_graph(t, 30, false, &["hwmap=derive_device=qsv".into(), String::new(), "format=qsv".into()]);
        assert_eq!(g[5], "ddagrab=output_idx=2:framerate=30:draw_mouse=1,hwmap=derive_device=qsv,format=qsv[lcv]");
    }

    #[cfg(windows)]
    #[test]
    fn subset_config_compacts_and_rebases() {
        use imp::testing::*;
        // Three displays: P(0,0) T0, V1(1920,0) T1, V2(-1280,0) T2; modes interleaved.
        let modes = vec![target(10), source(0, 0, 1920, 1080), target(11), source(1920, 0, 1280, 720), target(12), source(-1280, 0, 1280, 720)];
        let paths = vec![path(1, 0, 10), path(3, 2, 11), path(5, 4, 12)];
        let (p, m) = imp::subset_config(&paths, &modes, &[1]).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(m.len(), 2);
        assert_eq!(p[0].targetInfo.id, 11);
        assert_eq!(pos(&m[src_idx(&p[0]) as usize]), (0, 0), "first kept display becomes primary");
        assert_eq!(m[tgt_idx(&p[0]) as usize].id, 11);
        // Two kept: V2 first, then P; positions shift by V2's offset (+1280).
        let (p, m) = imp::subset_config(&paths, &modes, &[2, 0]).unwrap();
        assert_eq!(p.iter().map(|x| x.targetInfo.id).collect::<Vec<_>>(), vec![12, 10]);
        assert_eq!(m.len(), 4);
        assert_eq!(pos(&m[src_idx(&p[0]) as usize]), (0, 0));
        assert_eq!(pos(&m[src_idx(&p[1]) as usize]), (1280, 0));
        for q in &p {
            assert!((src_idx(q) as usize) < m.len() && (tgt_idx(q) as usize) < m.len());
        }
        assert!(imp::subset_config(&paths, &modes, &[]).is_err());
    }

    // ----- live tests (Windows, real hardware) ------------------------------------------

    #[cfg(windows)]
    fn ffmpeg_exe() -> String {
        if let Ok(f) = std::env::var("LOWCAST_FFMPEG") {
            return f;
        }
        if let Ok(la) = std::env::var("LOCALAPPDATA") {
            let pk = std::path::Path::new(&la).join("Microsoft\\WinGet\\Packages");
            if let Ok(rd) = std::fs::read_dir(&pk) {
                for e in rd.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("Gyan.FFmpeg")) {
                    if let Ok(sub) = std::fs::read_dir(e.path()) {
                        for s in sub.flatten() {
                            let exe = s.path().join("bin\\ffmpeg.exe");
                            if exe.exists() {
                                return exe.to_string_lossy().into_owned();
                            }
                        }
                    }
                }
            }
        }
        "ffmpeg".into()
    }

    /// Grab one frame of `d` through ffmpeg_capture_input; returns (w, h) FFmpeg opened.
    #[cfg(windows)]
    fn grab_size(d: &Display) -> (u32, u32) {
        let t = d.capture.expect("capture target");
        let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-v", "verbose"].iter().map(|s| s.to_string()).collect();
        args.extend(ffmpeg_capture_input(t, 30, false));
        args.extend(["-frames:v", "1", "-f", "null", "-"].iter().map(|s| s.to_string()));
        let out = crate::command(ffmpeg_exe()).args(&args).output().expect("run ffmpeg");
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "ffmpeg failed for {}:\n{text}", d.name);
        let line = text.lines().find(|l| l.contains("Opened dxgi output")).unwrap_or_else(|| panic!("no ddagrab line:\n{text}"));
        let dims = line.rsplit(' ').next().unwrap();
        let (w, h) = dims.split_once('x').unwrap();
        (w.trim().parse().unwrap(), h.trim().parse().unwrap())
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn displays_live_list() {
        let ds = list().unwrap();
        let ads = adapters();
        println!("adapters: {ads:?}");
        for d in &ds {
            println!("{d:?}");
        }
        assert!(!ds.is_empty());
        assert!(!ads.is_empty());
        assert!(ds[0].primary && ds[0].x == 0 && ds[0].y == 0, "primary first at 0,0");
        assert_eq!(ds.iter().filter(|d| d.primary).count(), 1);
        let mut ids: Vec<&str> = ds.iter().map(|d| d.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), ds.len(), "ids unique");
        for d in &ds {
            assert!(d.id.starts_with("\\\\?\\DISPLAY#"), "monitor device path: {}", d.id);
            assert!(d.gdi_name.starts_with("\\\\.\\DISPLAY"), "{}", d.gdi_name);
            assert!(d.w >= 320 && d.h >= 200 && d.hz > 1.0, "{d:?}");
            assert!(!d.name.is_empty());
            let c = d.capture.unwrap_or_else(|| panic!("no capture target for {}", d.name));
            assert!((c.adapter as usize) < ads.len());
            let m = modes(&d.id).unwrap();
            assert!(m.iter().any(|&(w, h, _)| w == d.w && h == d.h), "current mode listed for {}: {m:?}", d.name);
        }
        // The EDID manufacturer decoding (used to recognise VDD) matches the device path.
        for (path, edid) in imp::testing::active_edids() {
            if let Some((m, prod)) = edid {
                let tag = format!("DISPLAY#{}{:04X}#", edid_manufacturer(m), prod);
                println!("{path}: EDID {tag}");
                assert!(path.to_ascii_uppercase().contains(&tag), "{path} vs {tag}");
            }
        }
        let off = inactive_connected().unwrap();
        println!("connected but inactive: {off:?}");
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn displays_live_capture_matches() {
        for d in list().unwrap() {
            let (w, h) = grab_size(&d);
            println!("{} {:?}: ddagrab {w}x{h}", d.name, d.capture);
            assert_eq!((w, h), (d.w, d.h), "{}", d.name);
        }
    }

    #[cfg(windows)]
    fn virtual_or_skip(test: &str) -> Option<Vec<Display>> {
        let v: Vec<Display> = list().unwrap().into_iter().filter(|d| d.is_virtual && !d.primary).collect();
        if v.is_empty() {
            println!("{test}: SKIPPED - no non-primary virtual (VDD) display is active");
            None
        } else {
            Some(v)
        }
    }

    #[cfg(windows)]
    fn real_rects() -> Vec<(String, i32, i32, u32, u32)> {
        let mut v: Vec<_> = list().unwrap().into_iter().filter(|d| !d.is_virtual).map(|d| (d.id, d.x, d.y, d.w, d.h)).collect();
        v.sort();
        v
    }

    #[cfg(windows)]
    fn settle() {
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn displays_live_virtual_set_mode() {
        let Some(vs) = virtual_or_skip("displays_live_virtual_set_mode") else { return };
        let real = real_rects();
        for v in vs {
            let m = modes(&v.id).unwrap();
            let cur = *m.iter().find(|&&(w, h, _)| w == v.w && h == v.h).expect("current mode listed");
            let Some(&other) = m.iter().find(|&&(w, h, _)| (w, h) != (v.w, v.h) && w >= 640) else {
                println!("{}: only one mode, skipped", v.name);
                continue;
            };
            set_mode(&v.id, other.0, other.1, other.2).unwrap();
            settle();
            let now = list().unwrap().into_iter().find(|d| d.id == v.id).unwrap();
            assert_eq!((now.w, now.h), (other.0, other.1));
            assert_eq!(real_rects(), real, "real displays untouched");
            set_mode(&v.id, cur.0, cur.1, cur.2).unwrap();
            settle();
            let now = list().unwrap().into_iter().find(|d| d.id == v.id).unwrap();
            assert_eq!((now.w, now.h), (v.w, v.h), "mode restored");
        }
        assert!(set_mode(&list().unwrap()[0].id, 7, 7, 7).is_err(), "unsupported mode refused before touching anything");
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn displays_live_virtual_place() {
        let Some(vs) = virtual_or_skip("displays_live_virtual_place") else { return };
        let primary = list().unwrap().into_iter().find(|d| d.primary).unwrap();
        let real = real_rects();
        let v = &vs[0];
        let original: Vec<(String, i32, i32)> = list().unwrap().into_iter().map(|d| (d.id, d.x, d.y)).collect();
        for side in [Side::Left, Side::Above, Side::Below, Side::Right] {
            place(&v.id, &primary.id, side).unwrap();
            settle();
            let ds = list().unwrap();
            let now = ds.iter().find(|d| d.id == v.id).unwrap();
            let want = place_next_to(Rect { x: now.x, y: now.y, w: now.w, h: now.h }, Rect { x: 0, y: 0, w: primary.w, h: primary.h }, side);
            assert_eq!((now.x, now.y), want, "{side:?}");
            let rects: Vec<Rect> = ds.iter().map(|d| Rect { x: d.x, y: d.y, w: d.w, h: d.h }).collect();
            no_overlaps(&rects);
            assert_eq!(real_rects(), real, "real displays untouched ({side:?})");
        }
        imp::set_positions(&original, true).unwrap();
        settle();
        let back: Vec<(String, i32, i32)> = list().unwrap().into_iter().map(|d| (d.id, d.x, d.y)).collect();
        assert_eq!(back, original, "positions restored");
    }

    /// Turns off only virtual displays (keeps every real one), then restores, by revert and
    /// by drop.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn displays_live_virtual_show_only() {
        let Some(vs) = virtual_or_skip("displays_live_virtual_show_only") else { return };
        let before = live_signature().unwrap();
        let all = list().unwrap();
        let keep: Vec<&str> = all.iter().filter(|d| !d.is_virtual).map(|d| d.id.as_str()).collect();
        assert!(!keep.is_empty());
        for by_drop in [false, true] {
            let t = show_only(&keep).unwrap();
            settle();
            let now = list().unwrap();
            for v in &vs {
                assert!(!now.iter().any(|d| d.id == v.id), "virtual display {} still active", v.name);
            }
            assert_eq!(real_rects().len(), keep.len());
            if by_drop {
                drop(t);
            } else {
                t.revert().unwrap();
            }
            settle();
            assert_eq!(live_signature().unwrap(), before, "layout restored (by_drop={by_drop})");
        }
    }

    /// "Receiver only" for real: the built-in panel goes dark for ~2 s. Opt-in with
    /// LOWCAST_TEST_PANEL_OFF=1.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn displays_live_virtual_receiver_only() {
        if std::env::var("LOWCAST_TEST_PANEL_OFF").as_deref() != Ok("1") {
            println!("displays_live_virtual_receiver_only: SKIPPED - set LOWCAST_TEST_PANEL_OFF=1");
            return;
        }
        let Some(vs) = virtual_or_skip("displays_live_virtual_receiver_only") else { return };
        let before = live_signature().unwrap();
        let t = show_only(&[vs[0].id.as_str()]).unwrap();
        settle();
        let now = list().unwrap();
        assert_eq!(now.len(), 1);
        assert_eq!(now[0].id, vs[0].id);
        assert!(now[0].primary && now[0].x == 0 && now[0].y == 0);
        assert_eq!(grab_size(&now[0]), (now[0].w, now[0].h), "the only display is capturable");
        t.revert().unwrap();
        settle();
        assert_eq!(live_signature().unwrap(), before, "layout restored");
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn displays_live_virtual_extend_all() {
        let Some(vs) = virtual_or_skip("displays_live_virtual_extend_all") else { return };
        let real = real_rects();
        let keep: Vec<String> = list().unwrap().into_iter().filter(|d| !d.is_virtual).map(|d| d.id).collect();
        let keep: Vec<&str> = keep.iter().map(|s| s.as_str()).collect();
        let t = show_only(&keep).unwrap();
        settle();
        assert!(!inactive_connected().unwrap().is_empty(), "virtual displays are off now");
        std::mem::forget(t); // set_extend_all is the restore under test
        set_extend_all().unwrap();
        settle();
        assert!(inactive_connected().unwrap().is_empty());
        let now = list().unwrap();
        for v in &vs {
            assert!(now.iter().any(|d| d.id == v.id), "{} back on", v.name);
        }
        assert_eq!(real_rects(), real, "real displays untouched");
    }

    /// dup_frames=0 on an idle virtual display must produce far fewer frames than
    /// dup_frames=1 (which always delivers the full frame rate).
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn displays_live_virtual_skip_static() {
        let Some(vs) = virtual_or_skip("displays_live_virtual_skip_static") else { return };
        let t = vs[0].capture.expect("capture target");
        let count = |skip: bool| -> usize {
            let mut args: Vec<String> = ["-hide_banner", "-nostdin"].iter().map(|s| s.to_string()).collect();
            args.extend(ffmpeg_capture_graph(t, 60, skip, &["showinfo".into()]));
            args.extend(["-f", "null", "-"].iter().map(|s| s.to_string()));
            let mut c = crate::command(ffmpeg_exe()).args(&args).stderr(std::process::Stdio::piped()).spawn().unwrap();
            let mut err = c.stderr.take().unwrap();
            let reader = std::thread::spawn(move || {
                let mut s = String::new();
                let _ = std::io::Read::read_to_string(&mut err, &mut s);
                s
            });
            std::thread::sleep(std::time::Duration::from_secs(4));
            let _ = c.kill();
            let _ = c.wait();
            let s = reader.join().unwrap();
            s.lines().filter(|l| l.contains("Parsed_showinfo") && l.contains(" pts_time:")).count()
        };
        let (dup, skip) = (count(false), count(true));
        println!("idle virtual display, 4 s @ 60 fps: dup_frames=1 -> {dup} frames, dup_frames=0 -> {skip} frames");
        assert!(dup >= 120, "dup_frames=1 should keep the rate");
        assert!(skip * 4 < dup, "dup_frames=0 should skip unchanged frames");
    }
}
