//! Control of the Virtual Display Driver (github.com/VirtualDrivers/Virtual-Display-Driver,
//! MIT): adds virtual monitors that Windows treats like real ones, so a receiver can be an
//! extra display. Windows only; elsewhere everything reports NotSupported.
//!
//! How the driver works (source: `Virtual Display Driver (HDR)/MttVDD/Driver.cpp`, release
//! 26.12.3.103 = commit dc71c43 of 2026-12-03):
//! - Settings: `<dir>\vdd_settings.xml`, `<dir>` = registry `HKLM\SOFTWARE\MikeTheTech\
//!   VirtualDisplayDriver` value `VDDPATH`, else `C:\VirtualDisplayDriver` (`initpath`).
//!   They are read only when the device starts (`loadSettings` in `DeviceAdd`): the monitor
//!   count (`<count>`), the render GPU (`<friendlyname>`), the modes (every `<width>`,
//!   `<height>`, `<refresh_rate>` triple, plus each `<g_refresh_rate>` for every resolution;
//!   at most 100 distinct modes, the first one is the preferred mode).
//! - Named pipe `\\.\pipe\MTTVirtualDisplayPipe`, one UTF-16 command per connection:
//!   `SETDISPLAYCOUNT n` and `SETGPU "name"` write the XML and then "reload" the driver.
//!   That reload (`ReloadDriver`) crashes the driver's host process (upstream issue #351);
//!   Windows then restarts the device, which reads the XML again. It works, but it is a
//!   crash, so when we have administrator rights we restart the device properly instead
//!   (SetupAPI DICS_PROPCHANGE, the same as Device Manager's disable + enable).
//! - Each virtual monitor has a fixed EDID: manufacturer "MTT", product 0x1337, name
//!   "VDD by MTT" (`hardcodedEdid` + `modifyEdid`).

use anyhow::{bail, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct VirtualMode {
    pub w: u32,
    pub h: u32,
    pub hz: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum Status {
    NotSupported,
    NotInstalled,
    /// Installed; `monitors` = virtual monitors currently present.
    Installed { version: Option<String>, monitors: u32 },
}

/// A virtual monitor Windows knows about right now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VirtualMonitor {
    /// `DISPLAYCONFIG_TARGET_DEVICE_NAME.monitorDevicePath` (= `displays::Display::id`).
    pub id: String,
    /// Monitor name from the EDID ("VDD by MTT").
    pub name: String,
    /// Part of the desktop (an active display path), not only connected.
    pub active: bool,
    /// The driver's connector index (0 = first virtual monitor).
    pub connector: u32,
}

/// Hardware id of the driver's root-enumerated device (MttVDD.inf).
pub const HARDWARE_ID: &str = r"Root\MttVDD";
/// The driver's control pipe.
pub const PIPE_NAME: &str = r"\\.\pipe\MTTVirtualDisplayPipe";
/// Settings folder when the registry does not name another one.
pub const DEFAULT_SETTINGS_DIR: &str = r"C:\VirtualDisplayDriver";
pub const SETTINGS_FILE: &str = "vdd_settings.xml";
/// More virtual monitors than this is a mistake, not a use case.
pub const MAX_MONITORS: usize = 16;
/// How long to wait for Windows to show the new set of virtual monitors.
pub const WAIT: Duration = Duration::from_secs(15);
/// The settings shipped with driver 26.12.3.103, used when a package has none.
pub const DEFAULT_SETTINGS_XML: &str = include_str!("../tests/fixtures/vdd_settings.xml");

/// The one rule that says whether a monitor is one of the driver's virtual monitors.
/// `monitor_device_path` looks like `\\?\DISPLAY#MTT1337#5&1a2b3c&0&UID256#{e6f07b5f-...}`
/// (the device instance id `DISPLAY\MTT1337\...` is accepted too): "MTT" + product 0x1337
/// is the driver's EDID. The driver forces these EDID ids even for a custom EDID unless
/// `PreventSpoof` is on; the EDID's monitor name "VDD by MTT" covers the default EDID too.
pub fn is_vdd_monitor(monitor_device_path: &str, friendly_name: &str) -> bool {
    let p = monitor_device_path.to_ascii_uppercase();
    p.contains("#MTT1337#") || p.contains(r"\MTT1337\") || friendly_name.trim().eq_ignore_ascii_case("VDD by MTT")
}

/// Folder holding vdd_settings.xml (registry VDDPATH, else C:\VirtualDisplayDriver).
pub fn settings_dir() -> PathBuf {
    #[cfg(windows)]
    if let Some(p) = win::registry_vdd_path() {
        return PathBuf::from(p);
    }
    PathBuf::from(DEFAULT_SETTINGS_DIR)
}

pub fn settings_path() -> PathBuf {
    settings_dir().join(SETTINGS_FILE)
}

/// Can this process change vdd_settings.xml (replace it with a new file)? Opens the file
/// for writing without changing it, and creates + removes a file in the folder.
pub fn settings_writable() -> bool {
    let p = settings_path();
    let file_ok = std::fs::OpenOptions::new().append(true).open(&p).is_ok();
    let probe = settings_dir().join(".lowcast-write-test");
    let dir_ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    file_ok && dir_ok
}

pub fn status() -> Status {
    #[cfg(windows)]
    {
        win::status()
    }
    #[cfg(not(windows))]
    {
        Status::NotSupported
    }
}

/// The driver's monitors Windows currently has (connected; `active` = part of the desktop),
/// ordered by connector.
pub fn monitors() -> Result<Vec<VirtualMonitor>> {
    #[cfg(windows)]
    {
        win::vdd_targets()
    }
    #[cfg(not(windows))]
    {
        bail!("virtual monitors are only supported on Windows")
    }
}

/// Is this process running with administrator rights (elevated token)?
pub fn is_elevated() -> bool {
    #[cfg(windows)]
    {
        win::is_elevated()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Run `exe args` with administrator rights (UAC prompt), wait for it, return its exit code.
pub fn run_elevated(exe: &Path, args: &[&str]) -> Result<i32> {
    #[cfg(windows)]
    {
        win::run_elevated(exe, args)
    }
    #[cfg(not(windows))]
    {
        let _ = (exe, args);
        bail!("not supported on this system")
    }
}

/// Install the driver from an unpacked driver-only package (folder with the .inf).
/// Needs administrator rights (see `run_elevated`). Idempotent: creates the `Root\MttVDD`
/// device only if there is none, installs the driver only if it is missing or another
/// version, creates the settings folder + file only if missing (never overwrites user
/// settings), and lets Users and the driver (LOCAL SERVICE) change that folder.
pub fn install(driver_dir: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let _g = lock();
        win::install(driver_dir)
    }
    #[cfg(not(windows))]
    {
        let _ = driver_dir;
        bail!("the virtual display driver is only available on Windows")
    }
}

/// Remove every `Root\MttVDD` device and the driver package from the driver store. Needs
/// administrator rights. Leaves the settings folder alone. Idempotent.
pub fn uninstall() -> Result<()> {
    #[cfg(windows)]
    {
        let _g = lock();
        win::uninstall()
    }
    #[cfg(not(windows))]
    {
        bail!("the virtual display driver is only available on Windows")
    }
}

/// Restart the driver's device (it re-reads vdd_settings.xml). Needs administrator rights.
pub fn restart_device() -> Result<()> {
    #[cfg(windows)]
    {
        let _g = lock();
        win::restart_device()
    }
    #[cfg(not(windows))]
    {
        bail!("the virtual display driver is only available on Windows")
    }
}

/// Send one command over the driver's pipe and collect what it writes back until it hangs
/// up or `timeout` passes. Replies are UTF-8 log lines (GETSETTINGS: UTF-16).
pub fn pipe_command(command: &str, timeout: Duration) -> Result<String> {
    #[cfg(windows)]
    {
        win::pipe_command(command, timeout)
    }
    #[cfg(not(windows))]
    {
        let _ = (command, timeout);
        bail!("the virtual display driver is only available on Windows")
    }
}

/// Is the driver running and taking commands on its pipe? (Only the driver creates that
/// pipe. Its "PONG" reply can be lost: the driver hangs up right after writing it.)
pub fn ping() -> bool {
    pipe_command("PING", Duration::from_secs(3)).is_ok()
}

/// Make exactly `modes.len()` virtual monitors exist, each able to use its mode, and wait
/// until Windows lists them. Returns their `displays::Display::id`s, in order.
///
/// Edits only `<count>` and adds missing modes to `<resolutions>` in vdd_settings.xml, then
/// restarts the device (elevated) or asks the driver over its pipe (not elevated). With no
/// modes the device is disabled (needs administrator rights: the driver's minimum is 1).
pub fn set_monitors(modes: &[VirtualMode]) -> Result<Vec<String>> {
    #[cfg(windows)]
    {
        let _g = lock();
        win::set_monitors(modes)
    }
    #[cfg(not(windows))]
    {
        let _ = modes;
        bail!("virtual monitors are only supported on Windows")
    }
}

/// Like [`set_monitors`], but for a pool that is kept between uses so the driver restarts
/// rarely (each restart is a crash of its host process that Windows limits): `n` monitors
/// exist, all `modes` are offered, and only the first `active` (by connector) have to be
/// on the desktop. Returns all `n` ids in connector order.
pub fn set_monitors_pool(n: usize, active: usize, modes: &[VirtualMode]) -> Result<Vec<String>> {
    #[cfg(windows)]
    {
        let _g = lock();
        win::set_monitors_pool(n, active, modes)
    }
    #[cfg(not(windows))]
    {
        let _ = (n, active, modes);
        bail!("virtual monitors are only supported on Windows")
    }
}

/// GPU the virtual monitors are rendered on (DXGI adapter description, e.g.
/// "NVIDIA GeForce RTX 3060 Laptop GPU"); None = the driver's default. The driver matches
/// the name case-insensitively and falls back to its best GPU if there is no such adapter.
pub fn set_gpu(adapter_name: Option<&str>) -> Result<()> {
    #[cfg(windows)]
    {
        let _g = lock();
        win::set_gpu(adapter_name)
    }
    #[cfg(not(windows))]
    {
        let _ = adapter_name;
        bail!("virtual monitors are only supported on Windows")
    }
}

/// One driver operation at a time in this process.
#[cfg(windows)]
fn lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Quote one argument for a Windows command line (CommandLineToArgvW rules).
pub fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// `DriverVer = 12/03/2026, 26.12.3.103` in an .inf's text -> "26.12.3.103".
pub fn inf_driver_version(inf_text: &str) -> Option<String> {
    inf_text.lines().find_map(|line| {
        let line = line.split(';').next().unwrap_or("");
        let (k, v) = line.split_once('=')?;
        if !k.trim().eq_ignore_ascii_case("DriverVer") {
            return None;
        }
        let ver = v.split(',').nth(1)?.trim();
        (!ver.is_empty()).then(|| ver.to_string())
    })
}

/// Reading and editing vdd_settings.xml. Pure string work (no XML crate): only the elements
/// we change are touched; every other byte (comments, layout, unknown settings) is kept.
/// Element names are matched by local name, like the driver's IXmlReader loop.
pub mod settings {
    use std::collections::BTreeSet;
    use std::ops::Range;

    /// How the file was stored, so it is written back the same way.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Encoding {
        Utf8,
        Utf8Bom,
        Utf16LeBom,
    }

    pub fn decode(bytes: &[u8]) -> (String, Encoding) {
        if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
            (String::from_utf8_lossy(rest).into_owned(), Encoding::Utf8Bom)
        } else if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            (String::from_utf16_lossy(&units), Encoding::Utf16LeBom)
        } else {
            (String::from_utf8_lossy(bytes).into_owned(), Encoding::Utf8)
        }
    }

    pub fn encode(text: &str, enc: Encoding) -> Vec<u8> {
        match enc {
            Encoding::Utf8 => text.as_bytes().to_vec(),
            Encoding::Utf8Bom => [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat(),
            Encoding::Utf16LeBom => {
                let mut v = vec![0xFF, 0xFE];
                v.extend(text.encode_utf16().flat_map(|u| u.to_le_bytes()));
                v
            }
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Tok {
        /// `<name ...>` or `<name .../>`; `range` covers the whole tag.
        Start { name: String, range: Range<usize>, empty: bool },
        End { name: String, range: Range<usize> },
    }

    fn local(name: &str) -> &str {
        name.rsplit(':').next().unwrap_or(name)
    }

    /// Start and end tags, skipping comments, CDATA, processing instructions and DOCTYPE.
    fn tokens(x: &str) -> Vec<Tok> {
        let mut out = Vec::new();
        let mut i = 0;
        let skip = |from: usize, pat: &str| x[from..].find(pat).map(|p| from + p + pat.len()).unwrap_or(x.len());
        while let Some(off) = x[i..].find('<') {
            let s = i + off;
            let rest = &x[s..];
            if rest.starts_with("<!--") {
                i = skip(s + 4, "-->");
            } else if rest.starts_with("<![CDATA[") {
                i = skip(s + 9, "]]>");
            } else if rest.starts_with("<?") {
                i = skip(s + 2, "?>");
            } else if rest.starts_with("<!") {
                i = skip(s + 2, ">");
            } else if let Some(r) = rest.strip_prefix("</") {
                let e = skip(s + 2, ">");
                let name = r.split(|c: char| c == '>' || c.is_whitespace()).next().unwrap_or("");
                out.push(Tok::End { name: local(name).to_string(), range: s..e });
                i = e;
            } else {
                // Find the closing '>' outside attribute quotes.
                let mut quote: Option<char> = None;
                let mut e = x.len();
                for (k, c) in rest.char_indices().skip(1) {
                    match (quote, c) {
                        (Some(q), c) if c == q => quote = None,
                        (Some(_), _) => {}
                        (None, '"' | '\'') => quote = Some(c),
                        (None, '>') => {
                            e = s + k + 1;
                            break;
                        }
                        _ => {}
                    }
                }
                let empty = x[..e].ends_with("/>");
                let name = rest[1..].split(|c: char| c == '>' || c == '/' || c.is_whitespace()).next().unwrap_or("");
                if name.is_empty() {
                    i = s + 1; // a stray '<'
                    continue;
                }
                out.push(Tok::Start { name: local(name).to_string(), range: s..e, empty });
                i = e;
            }
        }
        out
    }

    /// An element without child elements: `<n>text</n>` or `<n/>`.
    #[derive(Clone, Debug)]
    struct Leaf {
        name: String,
        /// Whole element.
        outer: Range<usize>,
        /// Between the tags; None for `<n/>`.
        inner: Option<Range<usize>>,
    }

    fn leaves(x: &str) -> Vec<Leaf> {
        let t = tokens(x);
        let mut out = Vec::new();
        for (k, tok) in t.iter().enumerate() {
            match tok {
                Tok::Start { name, range, empty: true } => {
                    out.push(Leaf { name: name.clone(), outer: range.clone(), inner: None })
                }
                Tok::Start { name, range, empty: false } => {
                    if let Some(Tok::End { name: en, range: er }) = t.get(k + 1) {
                        if en == name {
                            out.push(Leaf { name: name.clone(), outer: range.start..er.end, inner: Some(range.end..er.start) });
                        }
                    }
                }
                Tok::End { .. } => {}
            }
        }
        out
    }

    fn strip_comments(s: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(p) = rest.find("<!--") {
            out.push_str(&rest[..p]);
            rest = match rest[p + 4..].find("-->") {
                Some(e) => &rest[p + 4 + e + 3..],
                None => "",
            };
        }
        out.push_str(rest);
        out
    }

    pub fn unescape(s: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(p) = rest.find('&') {
            out.push_str(&rest[..p]);
            let after = &rest[p..];
            let end = after.find(';').filter(|&e| e <= 10);
            let ent = end.map(|e| &after[1..e]);
            let rep = match ent {
                Some("amp") => Some('&'),
                Some("lt") => Some('<'),
                Some("gt") => Some('>'),
                Some("quot") => Some('"'),
                Some("apos") => Some('\''),
                Some(n) if n.starts_with("#x") || n.starts_with("#X") => u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32),
                Some(n) if n.starts_with('#') => n[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            match (rep, end) {
                (Some(c), Some(e)) => {
                    out.push(c);
                    rest = &after[e + 1..];
                }
                _ => {
                    out.push('&');
                    rest = &after[1..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    pub fn escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    fn leaf_text(x: &str, l: &Leaf) -> String {
        l.inner.as_ref().map(|r| unescape(strip_comments(&x[r.clone()]).trim())).unwrap_or_default()
    }

    /// What the driver reads from the file (`loadSettings`).
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Parsed {
        /// `<count>` as written (the driver turns 0 into 1).
        pub count: Option<u32>,
        /// `<friendlyname>`; "default" or empty = driver's choice.
        pub gpu: Option<String>,
        /// Every `<refresh_rate>`, with the `<width>`/`<height>` before it.
        pub explicit: Vec<(u32, u32, f64)>,
        /// Every `<width>`/`<height>` pair.
        pub resolutions: BTreeSet<(u32, u32)>,
        /// `<g_refresh_rate>`: applied to every resolution.
        pub globals: Vec<u32>,
    }

    fn num(s: &str) -> Option<u32> {
        // Like C++ stoi: leading digits count.
        let d: String = s.trim().chars().take_while(|c| c.is_ascii_digit()).collect();
        d.parse().ok()
    }

    pub fn parse(x: &str) -> Parsed {
        let mut p = Parsed::default();
        let (mut w, mut h) = (0u32, 0u32);
        for l in leaves(x) {
            let t = leaf_text(x, &l);
            if t.is_empty() {
                continue; // no text node: the driver ignores it
            }
            match l.name.as_str() {
                "count" => p.count = num(&t).or(p.count),
                "friendlyname" => p.gpu = Some(t),
                "width" => w = num(&t).unwrap_or(800),
                "height" => {
                    h = num(&t).unwrap_or(600);
                    p.resolutions.insert((w, h));
                }
                "refresh_rate" => p.explicit.push((w, h, t.trim().parse::<f64>().unwrap_or(30.0))),
                "g_refresh_rate" => p.globals.extend(num(&t)),
                _ => {}
            }
        }
        p
    }

    /// The driver keeps the first 100 distinct modes (`SetMonitorModes`, IddCx limit).
    pub const MAX_DRIVER_MODES: usize = 100;

    /// The modes the driver will offer, in its order: explicit ones in document order, then
    /// each global rate for each resolution (sorted, as the driver's std::set), first 100
    /// distinct. The first one is the preferred mode of a new virtual monitor.
    pub fn effective_modes(p: &Parsed) -> Vec<(u32, u32, f64)> {
        let mut out: Vec<(u32, u32, f64)> = Vec::new();
        let all = p.explicit.iter().copied().chain(
            p.globals.iter().flat_map(|&g| p.resolutions.iter().map(move |&(w, h)| (w, h, g as f64))),
        );
        for m in all {
            if m.0 == 0 || m.1 == 0 || m.2 <= 0.0 {
                continue;
            }
            if out.iter().any(|o| o.0 == m.0 && o.1 == m.1 && (o.2 - m.2).abs() < 0.0001) {
                continue;
            }
            if out.len() == MAX_DRIVER_MODES {
                break;
            }
            out.push(m);
        }
        out
    }

    pub fn supports(p: &Parsed, w: u32, h: u32, hz: u32) -> bool {
        effective_modes(p).iter().any(|m| m.0 == w && m.1 == h && (m.2 - hz as f64).abs() < 0.01)
    }

    fn newline(x: &str) -> &'static str {
        if x.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    }

    /// Indentation of the line `pos` is on, if only whitespace comes before it on that line.
    fn indent_at(x: &str, pos: usize) -> Option<String> {
        let line_start = x[..pos].rfind('\n').map(|p| p + 1).unwrap_or(0);
        let before = &x[line_start..pos];
        before.chars().all(|c| c == ' ' || c == '\t').then(|| before.to_string())
    }

    fn unit(base: &str) -> &'static str {
        if base.contains('\t') {
            "\t"
        } else {
            "    "
        }
    }

    /// Position + indentation to add a new child at the end of the root element.
    fn root_insert(x: &str) -> Option<(usize, String, bool)> {
        let t = tokens(x);
        let root = t.iter().find_map(|k| match k {
            Tok::Start { name, empty: false, .. } => Some(name.clone()),
            _ => None,
        })?;
        let close = t.iter().rev().find_map(|k| match k {
            Tok::End { name, range } if *name == root => Some(range.start),
            _ => None,
        })?;
        Some(match indent_at(x, close) {
            // `</root>` on its own line: insert at that line's start.
            Some(ind) => (close - ind.len(), format!("{ind}{}", unit(&ind)), true),
            None => (close, String::new(), false),
        })
    }

    /// Add `block` (lines already joined with the file's newline, without leading
    /// indentation on the first line) as the last child of the root element.
    fn append_to_root(x: &str, make_block: impl Fn(&str) -> String) -> String {
        let nl = newline(x);
        match root_insert(x) {
            Some((pos, ind, own_line)) => {
                let block = make_block(&ind);
                if own_line {
                    format!("{}{ind}{block}{nl}{}", &x[..pos], &x[pos..])
                } else {
                    format!("{}{block}{}", &x[..pos], &x[pos..])
                }
            }
            None => format!("{x}{nl}{}", make_block("")),
        }
    }

    /// Set every `<count>` (the driver reads all and keeps the last; its own updater writes
    /// all). Adds `<monitors><count>` if there is none.
    pub fn set_count(x: &str, n: u32) -> String {
        set_leaves(x, "count", &n.to_string(), "monitors")
    }

    /// Set the render GPU (`<gpu><friendlyname>`); None = "default".
    pub fn set_gpu(x: &str, name: Option<&str>) -> String {
        let v = name.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default");
        set_leaves(x, "friendlyname", &escape(v), "gpu")
    }

    /// Replace the text of every leaf `name`; if there is none, add one inside the first
    /// `<parent>`, or add `<parent><name>` to the root.
    fn set_leaves(x: &str, name: &str, value: &str, parent: &str) -> String {
        let ls: Vec<Leaf> = leaves(x).into_iter().filter(|l| l.name == name).collect();
        let nl = newline(x);
        if !ls.is_empty() {
            let mut out = x.to_string();
            for l in ls.iter().rev() {
                match &l.inner {
                    Some(r) => {
                        if x[r.clone()] != *value {
                            out.replace_range(r.clone(), value)
                        }
                    }
                    None => out.replace_range(l.outer.clone(), &format!("<{name}>{value}</{name}>")),
                }
            }
            return out;
        }
        let t = tokens(x);
        let parent_tok = t.iter().find_map(|k| match k {
            Tok::Start { name: n, range, empty } if n == parent => Some((range.clone(), *empty)),
            _ => None,
        });
        match parent_tok {
            Some((r, false)) => {
                let ind = indent_at(x, r.start).unwrap_or_default();
                let child = format!("{nl}{ind}{}<{name}>{value}</{name}>", unit(&ind));
                format!("{}{child}{}", &x[..r.end], &x[r.end..])
            }
            Some((r, true)) => {
                let ind = indent_at(x, r.start).unwrap_or_default();
                let u = unit(&ind);
                let el = format!("<{parent}>{nl}{ind}{u}<{name}>{value}</{name}>{nl}{ind}</{parent}>");
                format!("{}{el}{}", &x[..r.start], &x[r.end..])
            }
            None => append_to_root(x, |ind| {
                let u = unit(ind);
                format!("<{parent}>{nl}{ind}{u}<{name}>{value}</{name}>{nl}{ind}</{parent}>")
            }),
        }
    }

    fn resolution_block(nl: &str, ind: &str, w: u32, h: u32, hz: u32) -> String {
        let u = unit(ind);
        format!(
            "<resolution> <!-- added by LowCast -->{nl}{ind}{u}<width>{w}</width>{nl}{ind}{u}<height>{h}</height>{nl}{ind}{u}<refresh_rate>{hz}</refresh_rate>{nl}{ind}</resolution>"
        )
    }

    /// Make every mode one the driver offers: each one missing (or beyond the driver's
    /// 100-mode limit) is added as a `<resolution>` at the top of `<resolutions>`, so it is
    /// among the first modes. Returns the text unchanged when nothing is missing.
    pub fn ensure_modes(x: &str, modes: &[(u32, u32, u32)]) -> String {
        let p = parse(x);
        let mut missing: Vec<(u32, u32, u32)> = Vec::new();
        for &m in modes {
            if !supports(&p, m.0, m.1, m.2) && !missing.contains(&m) {
                missing.push(m);
            }
        }
        if missing.is_empty() {
            return x.to_string();
        }
        let nl = newline(x);
        let t = tokens(x);
        let res = t.iter().find_map(|k| match k {
            Tok::Start { name, range, empty } if name == "resolutions" => Some((range.clone(), *empty)),
            _ => None,
        });
        let blocks = |ind: &str| -> String {
            missing.iter().map(|&(w, h, hz)| format!("{nl}{ind}{}", resolution_block(nl, ind, w, h, hz))).collect()
        };
        match res {
            Some((r, false)) => {
                let base = indent_at(x, r.start).unwrap_or_default();
                let ind = format!("{base}{}", unit(&base));
                format!("{}{}{}", &x[..r.end], blocks(&ind), &x[r.end..])
            }
            Some((r, true)) => {
                let base = indent_at(x, r.start).unwrap_or_default();
                let ind = format!("{base}{}", unit(&base));
                format!("{}<resolutions>{}{nl}{base}</resolutions>{}", &x[..r.start], blocks(&ind), &x[r.end..])
            }
            None => append_to_root(x, |base| {
                let ind = format!("{base}{}", unit(base));
                format!("<resolutions>{}{nl}{base}</resolutions>", blocks(&ind))
            }),
        }
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use anyhow::{anyhow, Context};
    use std::time::Instant;
    use windows::core::{w, BOOL, HSTRING, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::*;
    use windows::Win32::Devices::Display::*;
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_ACTIVE;
    use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows::Win32::Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING};
    use windows::Win32::System::Pipes::{SetNamedPipeHandleState, WaitNamedPipeW, PIPE_READMODE_MESSAGE};
    use windows::Win32::System::Registry::*;
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject, INFINITE,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn from_wide(b: &[u16]) -> String {
        let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        String::from_utf16_lossy(&b[..n])
    }

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    // ---------- elevation ----------

    pub fn is_elevated() -> bool {
        unsafe {
            let mut tok = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
                return false;
            }
            let tok = Handle(tok);
            let mut e = TOKEN_ELEVATION::default();
            let mut len = 0u32;
            GetTokenInformation(
                tok.0,
                TokenElevation,
                Some(&mut e as *mut _ as *mut _),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            )
            .is_ok()
                && e.TokenIsElevated != 0
        }
    }

    pub fn run_elevated(exe: &Path, args: &[&str]) -> Result<i32> {
        let file = HSTRING::from(exe.as_os_str());
        let params = HSTRING::from(args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" "));
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        unsafe {
            if let Err(e) = ShellExecuteExW(&mut sei) {
                if e.code() == ERROR_CANCELLED.to_hresult() {
                    bail!("administrator rights were not granted (the Windows prompt was cancelled)");
                }
                return Err(anyhow!(e).context(format!("could not start {} as administrator", exe.display())));
            }
            if sei.hProcess.is_invalid() {
                bail!("Windows started {} as administrator but gave no process to wait for", exe.display());
            }
            let p = Handle(sei.hProcess);
            WaitForSingleObject(p.0, INFINITE);
            let mut code = 0u32;
            GetExitCodeProcess(p.0, &mut code)?;
            Ok(code as i32)
        }
    }

    fn need_admin(what: &str) -> Result<()> {
        if !is_elevated() {
            bail!("{what} needs administrator rights: run it through vdd::run_elevated (Windows asks for permission)");
        }
        Ok(())
    }

    // ---------- registry ----------

    fn reg_string(key: HKEY, sub: PCWSTR, name: &str) -> Option<String> {
        let name = wide(name);
        let mut buf = vec![0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        let r = unsafe {
            RegGetValueW(key, sub, PCWSTR(name.as_ptr()), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len as *mut u32))
        };
        r.is_ok().then(|| from_wide(&buf)).filter(|s| !s.is_empty())
    }

    pub fn registry_vdd_path() -> Option<String> {
        reg_string(HKEY_LOCAL_MACHINE, w!(r"SOFTWARE\MikeTheTech\VirtualDisplayDriver"), "VDDPATH")
    }

    // ---------- devices ----------

    struct DevInfo(HDEVINFO);
    impl Drop for DevInfo {
        fn drop(&mut self) {
            unsafe {
                let _ = SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }

    #[derive(Debug, Clone)]
    pub struct Dev {
        /// The devnode exists (not a leftover of a removed device).
        pub present: bool,
        pub disabled: bool,
        /// Driver version, None = no driver installed on this device.
        pub version: Option<String>,
        /// oemNN.inf of the installed driver.
        pub inf: Option<String>,
    }

    fn hardware_ids(set: HDEVINFO, did: &SP_DEVINFO_DATA) -> Vec<String> {
        let mut buf = vec![0u8; 2048];
        let mut req = 0u32;
        let ok = unsafe { SetupDiGetDeviceRegistryPropertyW(set, did, SPDRP_HARDWAREID, None, Some(&mut buf), Some(&mut req as *mut u32)) };
        if ok.is_err() {
            return Vec::new();
        }
        let units: Vec<u16> = buf.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        units.split(|&u| u == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    }

    /// Visit every device with our hardware id (present or not).
    fn each_device(mut f: impl FnMut(HDEVINFO, &SP_DEVINFO_DATA) -> Result<()>) -> Result<usize> {
        let set = unsafe { SetupDiGetClassDevsW(None, w!("ROOT"), None, DIGCF_ALLCLASSES) }.context("listing devices")?;
        let set = DevInfo(set);
        let mut n = 0;
        for i in 0.. {
            let mut did = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
            if unsafe { SetupDiEnumDeviceInfo(set.0, i, &mut did) }.is_err() {
                break;
            }
            if hardware_ids(set.0, &did).iter().any(|h| h.eq_ignore_ascii_case(HARDWARE_ID)) {
                f(set.0, &did)?;
                n += 1;
            }
        }
        Ok(n)
    }

    pub fn devices() -> Result<Vec<Dev>> {
        let mut out = Vec::new();
        each_device(|set, did| {
            let (mut st, mut prob) = (CM_DEVNODE_STATUS_FLAGS(0), CM_PROB(0));
            let cr = unsafe { CM_Get_DevNode_Status(&mut st, &mut prob, did.DevInst, 0) };
            let present = cr == CR_SUCCESS;
            let disabled = present && (st.0 & DN_HAS_PROBLEM.0) != 0 && prob == CM_PROB_DISABLED;
            let (mut version, mut inf) = (None, None);
            if let Ok(key) =
                unsafe { SetupDiOpenDevRegKey(set, did, DICS_FLAG_GLOBAL.0, 0, DIREG_DRV, KEY_READ.0) }
            {
                version = reg_string(key, PCWSTR::null(), "DriverVersion");
                inf = reg_string(key, PCWSTR::null(), "InfPath");
                unsafe {
                    let _ = RegCloseKey(key);
                }
            }
            out.push(Dev { present, disabled, version, inf });
            Ok(())
        })?;
        Ok(out)
    }

    fn call_installer(set: HDEVINFO, did: &SP_DEVINFO_DATA, header: *const SP_CLASSINSTALL_HEADER, size: usize, f: DI_FUNCTION) -> Result<()> {
        unsafe {
            SetupDiSetClassInstallParamsW(set, Some(did as *const _), Some(header), size as u32)?;
            SetupDiCallClassInstaller(f, set, Some(did as *const _))?;
        }
        Ok(())
    }

    fn change_state(state: SETUP_DI_STATE_CHANGE, scope: SETUP_DI_PROPERTY_CHANGE_SCOPE) -> Result<usize> {
        each_device(|set, did| {
            let (mut st, mut prob) = (CM_DEVNODE_STATUS_FLAGS(0), CM_PROB(0));
            if unsafe { CM_Get_DevNode_Status(&mut st, &mut prob, did.DevInst, 0) } != CR_SUCCESS {
                return Ok(()); // not present
            }
            let p = SP_PROPCHANGE_PARAMS {
                ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                    cbSize: std::mem::size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                    InstallFunction: DIF_PROPERTYCHANGE,
                },
                StateChange: state,
                Scope: scope,
                HwProfile: 0,
            };
            call_installer(set, did, &p.ClassInstallHeader, std::mem::size_of_val(&p), DIF_PROPERTYCHANGE)
                .with_context(|| format!("changing the state of the virtual display device ({})", state.0))
        })
    }

    pub fn restart_device() -> Result<()> {
        need_admin("Restarting the virtual display driver")?;
        if devices()?.iter().any(|d| d.present && d.disabled) {
            change_state(DICS_ENABLE, DICS_FLAG_GLOBAL)?;
        }
        if change_state(DICS_PROPCHANGE, DICS_FLAG_CONFIGSPECIFIC)? == 0 {
            bail!("the virtual display driver is not installed");
        }
        // A device Windows stopped after repeated crashes (it shows no monitors) needs a
        // full off and on, like Device Manager's Disable + Enable.
        let t = Instant::now();
        while vdd_targets().map(|m| m.is_empty()).unwrap_or(true) && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(250));
        }
        if vdd_targets().map(|m| m.is_empty()).unwrap_or(true) {
            change_state(DICS_DISABLE, DICS_FLAG_GLOBAL)?;
            change_state(DICS_ENABLE, DICS_FLAG_GLOBAL)?;
        }
        Ok(())
    }

    pub fn status() -> Status {
        let devs = match devices() {
            Ok(d) => d,
            Err(_) => return Status::NotInstalled,
        };
        let Some(dev) = devs.iter().find(|d| d.present && d.version.is_some()) else {
            return Status::NotInstalled;
        };
        let monitors = vdd_targets().map(|t| t.iter().filter(|m| m.active).count() as u32).unwrap_or(0);
        Status::Installed { version: dev.version.clone(), monitors }
    }

    // ---------- install / uninstall ----------

    fn find_inf(dir: &Path) -> Result<PathBuf> {
        let preferred = dir.join("MttVDD.inf");
        if preferred.is_file() {
            return Ok(preferred);
        }
        std::fs::read_dir(dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("inf")))
            .ok_or_else(|| anyhow!("no .inf file in {}", dir.display()))
    }

    fn create_root_device() -> Result<()> {
        unsafe {
            let set = DevInfo(SetupDiCreateDeviceInfoList(Some(&GUID_DEVCLASS_DISPLAY as *const _), None)?);
            let mut did = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
            SetupDiCreateDeviceInfoW(set.0, w!("Display"), &GUID_DEVCLASS_DISPLAY, PCWSTR::null(), None, DICD_GENERATE_ID, Some(&mut did as *mut _))
                .context("creating the virtual display device")?;
            let ids: Vec<u8> = format!("{HARDWARE_ID}\0\0").encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            SetupDiSetDeviceRegistryPropertyW(set.0, &mut did, SPDRP_HARDWAREID, Some(&ids)).context("setting the device's hardware id")?;
            SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set.0, Some(&did as *const _)).context("registering the virtual display device")?;
        }
        Ok(())
    }

    fn remove_devices() -> Result<usize> {
        each_device(|set, did| {
            let p = SP_REMOVEDEVICE_PARAMS {
                ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                    cbSize: std::mem::size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                    InstallFunction: DIF_REMOVE,
                },
                Scope: DI_REMOVEDEVICE_GLOBAL,
                HwProfile: 0,
            };
            call_installer(set, did, &p.ClassInstallHeader, std::mem::size_of_val(&p), DIF_REMOVE).context("removing the virtual display device")
        })
    }

    pub fn install(dir: &Path) -> Result<()> {
        need_admin("Installing the virtual display driver")?;
        let inf = std::path::absolute(find_inf(dir)?)?;
        let inf_text = settings::decode(&std::fs::read(&inf).with_context(|| format!("reading {}", inf.display()))?).0;
        let want = inf_driver_version(&inf_text);

        let devs = devices()?;
        let created = !devs.iter().any(|d| d.present);
        if created {
            create_root_device()?;
        }
        let current = devs.iter().find(|d| d.present).and_then(|d| d.version.clone());
        if created || current.is_none() || current != want {
            let inf_w = HSTRING::from(inf.as_os_str());
            let mut reboot = BOOL(0);
            let r = unsafe {
                UpdateDriverForPlugAndPlayDevicesW(None, w!(r"Root\MttVDD"), PCWSTR(inf_w.as_ptr()), INSTALLFLAG_FORCE, Some(&mut reboot as *mut BOOL))
            };
            if let Err(e) = r {
                if created {
                    let _ = remove_devices(); // do not leave a device without a driver behind
                }
                return Err(anyhow!(e).context(format!("installing the driver from {}", inf.display())));
            }
            if reboot.as_bool() {
                eprintln!("vdd: Windows asks for a restart to finish the driver install");
            }
        }

        // Settings folder: create if missing; never overwrite the user's settings.
        let sdir = settings_dir();
        std::fs::create_dir_all(&sdir).with_context(|| format!("creating {}", sdir.display()))?;
        let spath = sdir.join(SETTINGS_FILE);
        if !spath.exists() {
            let shipped = dir.join(SETTINGS_FILE);
            let bytes = std::fs::read(&shipped).unwrap_or_else(|_| DEFAULT_SETTINGS_XML.as_bytes().to_vec());
            std::fs::write(&spath, bytes).with_context(|| format!("writing {}", spath.display()))?;
        }
        // Users (to change the settings without a prompt) and LOCAL SERVICE (the driver's
        // own account; its pipe commands rewrite the file) may modify the folder.
        let out = crate::command("icacls")
            .arg(&sdir)
            .args(["/grant", "*S-1-5-32-545:(OI)(CI)M", "*S-1-5-19:(OI)(CI)M", "/Q"])
            .output()
            .context("running icacls")?;
        if !out.status.success() {
            bail!("icacls could not grant access to {}: {}", sdir.display(), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// oemNN.inf names in the driver store that hold this driver.
    fn store_infs() -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Ok(devs) = devices() {
            out.extend(devs.into_iter().filter_map(|d| d.inf));
        }
        let windir = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        if let Ok(rd) = std::fs::read_dir(windir.join("INF")) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let lower = name.to_ascii_lowercase();
                if !(lower.starts_with("oem") && lower.ends_with(".inf")) {
                    continue;
                }
                if let Ok(b) = std::fs::read(e.path()) {
                    let t = settings::decode(&b).0.to_ascii_lowercase().replace([' ', '\t'], "");
                    if t.contains(r"root\mttvdd") || t.contains("catalogfile=mttvdd.cat") {
                        out.push(name);
                    }
                }
            }
        }
        out.sort_by_key(|s| s.to_ascii_lowercase());
        out.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        out
    }

    pub fn uninstall() -> Result<()> {
        need_admin("Removing the virtual display driver")?;
        let infs = store_infs();
        remove_devices()?;
        for inf in infs {
            let w = wide(&inf);
            if !unsafe { SetupUninstallOEMInfW(PCWSTR(w.as_ptr()), SUOI_FORCEDELETE, None) }.as_bool() {
                let e = windows::core::Error::from_win32();
                bail!("could not remove {inf} from the driver store: {e}");
            }
        }
        Ok(())
    }

    // ---------- display configuration ----------

    pub fn vdd_targets() -> Result<Vec<VirtualMonitor>> {
        let (paths, _modes) = query_config(QDC_ALL_PATHS)?;
        // One entry per target (QDC_ALL_PATHS lists every source x target combination).
        let mut targets: Vec<(LUID, u32, bool)> = Vec::new();
        for p in &paths {
            let t = &p.targetInfo;
            let active = p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0;
            if !t.targetAvailable.as_bool() && !active {
                continue;
            }
            match targets.iter_mut().find(|(a, id, _)| a.LowPart == t.adapterId.LowPart && a.HighPart == t.adapterId.HighPart && *id == t.id) {
                Some(e) => e.2 |= active,
                None => targets.push((t.adapterId, t.id, active)),
            }
        }
        let mut out = Vec::new();
        for (adapter, id, active) in targets {
            let mut n = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            n.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            n.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            n.header.adapterId = adapter;
            n.header.id = id;
            if unsafe { DisplayConfigGetDeviceInfo(&mut n.header) } != 0 {
                continue;
            }
            let path = from_wide(&n.monitorDevicePath);
            let name = from_wide(&n.monitorFriendlyDeviceName);
            if is_vdd_monitor(&path, &name) {
                out.push(VirtualMonitor { id: path, name, active, connector: n.connectorInstance });
            }
        }
        out.sort_by(|a, b| (a.connector, &a.id).cmp(&(b.connector, &b.id)));
        Ok(out)
    }

    fn query_config(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
        for _ in 0..5 {
            let (mut np, mut nm) = (0u32, 0u32);
            unsafe { GetDisplayConfigBufferSizes(flags, &mut np, &mut nm) }.ok().context("GetDisplayConfigBufferSizes")?;
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
            let r = unsafe { QueryDisplayConfig(flags, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None) };
            if r == ERROR_INSUFFICIENT_BUFFER {
                continue; // displays changed between the two calls
            }
            r.ok().context("QueryDisplayConfig")?;
            paths.truncate(np as usize);
            modes.truncate(nm as usize);
            return Ok((paths, modes));
        }
        bail!("the display configuration kept changing")
    }

    /// Wait until exactly `n` virtual monitors exist and all are part of the desktop.
    pub fn wait_for(n: usize, timeout: Duration) -> Result<Vec<String>> {
        wait_for_active(n, n, timeout)
    }

    /// Wait until exactly `n` virtual monitors exist and the first `active` of them (by
    /// connector) are on the desktop.
    pub fn wait_for_active(n: usize, active_n: usize, timeout: Duration) -> Result<Vec<String>> {
        let end = Instant::now() + timeout;
        // Windows remembers a monitor that was taken off the desktop and leaves it off when
        // it comes back: after a short grace period, switch the virtual ones on ourselves.
        let mut all_there: Option<Instant> = None;
        let mut switched_on = false;
        loop {
            let t = vdd_targets()?;
            let active = t.iter().take(active_n).filter(|m| m.active).count();
            if t.len() == n && active == active_n {
                return Ok(t.into_iter().map(|m| m.id).collect());
            }
            if t.len() == n && !switched_on && all_there.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(1) {
                switched_on = true;
                let off: Vec<&str> = t.iter().take(active_n).filter(|m| !m.active).map(|m| m.id.as_str()).collect();
                let _ = crate::displays::switch_on(&off);
                continue;
            }
            if Instant::now() >= end {
                if t.len() == n {
                    bail!(
                        "Windows has the {n} virtual monitor(s), but only {active} are part of the desktop; extend the desktop onto them"
                    );
                }
                bail!("asked for {n} virtual monitor(s), Windows shows {} after {} s", t.len(), timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    // ---------- pipe ----------

    struct Event(HANDLE);
    impl Event {
        fn new() -> Result<Self> {
            Ok(Event(unsafe { CreateEventW(None, true, false, PCWSTR::null()) }?))
        }
    }
    impl Drop for Event {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn open_pipe(deadline: Instant) -> Result<Handle> {
        let name = wide(PIPE_NAME);
        loop {
            let r = unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            match r {
                Ok(h) => return Ok(Handle(h)),
                Err(e) => {
                    let code = WIN32_ERROR::from_error(&e);
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        if code == Some(ERROR_FILE_NOT_FOUND) {
                            bail!("the virtual display driver is not running (no pipe {PIPE_NAME})");
                        }
                        return Err(anyhow!(e).context("connecting to the virtual display driver"));
                    }
                    if code == Some(ERROR_PIPE_BUSY) {
                        unsafe {
                            let _ = WaitNamedPipeW(PCWSTR(name.as_ptr()), left.as_millis().min(2000) as u32);
                        }
                    } else if code == Some(ERROR_FILE_NOT_FOUND) {
                        // The driver re-creates the pipe between clients.
                        std::thread::sleep(Duration::from_millis(80));
                    } else {
                        return Err(anyhow!(e).context("connecting to the virtual display driver"));
                    }
                }
            }
        }
    }

    pub fn pipe_command(command: &str, timeout: Duration) -> Result<String> {
        if command.encode_utf16().count() > 127 {
            bail!("pipe command too long (the driver reads at most 127 characters)");
        }
        let start = Instant::now();
        let deadline = start + timeout;
        let pipe = open_pipe(start + timeout.min(Duration::from_millis(1500)))?;
        unsafe {
            SetNamedPipeHandleState(pipe.0, Some(&PIPE_READMODE_MESSAGE as *const _), None, None).context("pipe mode")?;
        }
        // The driver writes its reply and hangs up at once, which throws away unread data:
        // a read must already be pending when the command arrives.
        let rev = Event::new()?;
        let mut rbuf = vec![0u8; 4096];
        let mut rov = OVERLAPPED { hEvent: rev.0, ..Default::default() };
        let mut reply: Vec<u8> = Vec::new();
        let mut pending = arm_read(&pipe, &mut rbuf, &mut rov, &mut reply)?;

        let wev = Event::new()?;
        let mut wov = OVERLAPPED { hEvent: wev.0, ..Default::default() };
        let msg: Vec<u8> = command.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut written = 0u32;
        let wr = unsafe { WriteFile(pipe.0, Some(&msg), None, Some(&mut wov as *mut _)) };
        if let Err(e) = wr {
            if WIN32_ERROR::from_error(&e) != Some(ERROR_IO_PENDING) {
                cancel(&pipe, &rov, pending);
                return Err(anyhow!(e).context("sending to the virtual display driver"));
            }
        }
        let wait_ms = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
        if let Err(e) = unsafe { GetOverlappedResultEx(pipe.0, &wov, &mut written, wait_ms.max(1), false) } {
            unsafe {
                let _ = CancelIoEx(pipe.0, Some(&wov as *const _));
                let _ = GetOverlappedResult(pipe.0, &wov, &mut written, true);
            }
            cancel(&pipe, &rov, pending);
            return Err(anyhow!(e).context("sending to the virtual display driver"));
        }

        // Collect messages until the driver hangs up (or the time is up).
        while pending {
            let wait_ms = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
            let mut n = 0u32;
            match unsafe { GetOverlappedResultEx(pipe.0, &rov, &mut n, wait_ms.max(1), false) } {
                Ok(()) => {
                    reply.extend_from_slice(&rbuf[..n as usize]);
                    pending = arm_read(&pipe, &mut rbuf, &mut rov, &mut reply)?;
                }
                Err(e) => match WIN32_ERROR::from_error(&e) {
                    Some(ERROR_MORE_DATA) => {
                        reply.extend_from_slice(&rbuf[..n as usize]);
                        pending = arm_read(&pipe, &mut rbuf, &mut rov, &mut reply)?;
                    }
                    Some(ERROR_BROKEN_PIPE) | Some(ERROR_PIPE_NOT_CONNECTED) | Some(ERROR_OPERATION_ABORTED) => pending = false,
                    _ => {
                        // Timed out: keep what came.
                        cancel(&pipe, &rov, true);
                        pending = false;
                    }
                },
            }
        }
        Ok(decode_reply(command, &reply))
    }

    /// Start an overlapped read. Data that arrives at once is appended and the next read is
    /// started. Returns whether a read is pending.
    fn arm_read(pipe: &Handle, buf: &mut [u8], ov: &mut OVERLAPPED, reply: &mut Vec<u8>) -> Result<bool> {
        loop {
            let ev = ov.hEvent;
            *ov = OVERLAPPED { hEvent: ev, ..Default::default() };
            let r = unsafe { ReadFile(pipe.0, Some(&mut *buf), None, Some(ov as *mut _)) };
            let code = r.as_ref().err().and_then(WIN32_ERROR::from_error);
            match (r, code) {
                (Err(_), Some(ERROR_IO_PENDING)) => return Ok(true),
                (Err(_), Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)) => return Ok(false),
                (Err(e), c) if c != Some(ERROR_MORE_DATA) => {
                    return Err(anyhow!(e).context("reading from the virtual display driver"))
                }
                _ => {
                    // Completed at once (or a part of a longer message): keep it, read on.
                    let mut n = 0u32;
                    let _ = unsafe { GetOverlappedResult(pipe.0, ov, &mut n, false) };
                    reply.extend_from_slice(&buf[..n as usize]);
                }
            }
        }
    }

    fn cancel(pipe: &Handle, ov: &OVERLAPPED, pending: bool) {
        if pending {
            let mut n = 0u32;
            unsafe {
                let _ = CancelIoEx(pipe.0, Some(ov as *const _));
                let _ = GetOverlappedResult(pipe.0, ov, &mut n, true);
            }
        }
    }

    fn decode_reply(command: &str, b: &[u8]) -> String {
        let s = if command.starts_with("GETSETTINGS") {
            let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16_lossy(&u)
        } else {
            String::from_utf8_lossy(b).into_owned()
        };
        s.replace('\0', "").trim().to_string()
    }

    // ---------- settings + reload ----------

    fn read_settings() -> Result<(String, settings::Encoding)> {
        let p = settings_path();
        let b = std::fs::read(&p).with_context(|| {
            format!("reading {} (reinstall the virtual display driver to create it)", p.display())
        })?;
        Ok(settings::decode(&b))
    }

    pub fn write_settings_bytes(bytes: &[u8]) -> Result<()> {
        let p = settings_path();
        let tmp = p.with_extension("xml.lowcast-tmp");
        let res = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, &p));
        if let Err(e) = res {
            let _ = std::fs::remove_file(&tmp);
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                bail!(
                    "cannot change {}: only administrators may. Install the driver again (it lets Users change that folder) or run LowCast as administrator",
                    p.display()
                );
            }
            return Err(anyhow!(e).context(format!("writing {}", p.display())));
        }
        Ok(())
    }

    /// Minimum time between two reloads (the official control app uses 3 s too).
    const RELOAD_GAP: Duration = Duration::from_secs(3);

    /// Make the driver read its settings again: restart the device when elevated, else the
    /// driver's own pipe command (`pipe_cmd`, which also writes its value into the XML).
    pub fn reload(pipe_cmd: &str) -> Result<()> {
        static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = *last {
            let since = t.elapsed();
            if since < RELOAD_GAP {
                std::thread::sleep(RELOAD_GAP - since);
            }
        }
        let r = if is_elevated() {
            restart_device()
        } else if devices()?.iter().any(|d| d.present && d.disabled) {
            Err(anyhow!("the virtual display device is disabled; turning it on needs administrator rights"))
        } else {
            // The driver hangs up while it restarts; the reply does not matter.
            pipe_command(pipe_cmd, Duration::from_secs(10)).map(|_| ())
        };
        *last = Some(Instant::now());
        r
    }

    fn installed() -> Result<()> {
        if !devices()?.iter().any(|d| d.present && d.version.is_some()) {
            bail!("the virtual display driver is not installed");
        }
        Ok(())
    }

    pub fn set_monitors(modes: &[VirtualMode]) -> Result<Vec<String>> {
        set_monitors_pool(modes.len(), modes.len(), modes)
    }

    pub fn set_monitors_pool(n: usize, active_n: usize, modes: &[VirtualMode]) -> Result<Vec<String>> {
        installed()?;
        if n == 0 {
            need_admin("Turning off all virtual monitors")?;
            change_state(DICS_DISABLE, DICS_FLAG_GLOBAL)?;
            return wait_for(0, WAIT);
        }
        if n > MAX_MONITORS {
            bail!("at most {MAX_MONITORS} virtual monitors");
        }
        if let Some(m) = modes.iter().find(|m| m.w == 0 || m.h == 0 || m.hz == 0) {
            bail!("invalid mode {}x{} at {} Hz", m.w, m.h, m.hz);
        }
        let (xml, enc) = read_settings()?;
        let wanted: Vec<(u32, u32, u32)> = modes.iter().map(|m| (m.w, m.h, m.hz)).collect();
        let new = settings::ensure_modes(&settings::set_count(&xml, n as u32), &wanted);
        let changed = new != xml;
        if changed {
            write_settings_bytes(&settings::encode(&new, enc))?;
        }
        let present = vdd_targets()?.len();
        let disabled = devices()?.iter().any(|d| d.present && d.disabled);
        if changed || present != n || disabled {
            reload(&format!("SETDISPLAYCOUNT {n}"))?;
        }
        wait_for_active(n, active_n, WAIT)
    }

    pub fn set_gpu(name: Option<&str>) -> Result<()> {
        installed()?;
        let clean: String = name.unwrap_or("default").chars().filter(|c| !matches!(c, '"' | '\r' | '\n' | '\0')).collect();
        let clean = clean.trim();
        if clean.encode_utf16().count() > 100 {
            bail!("GPU name too long");
        }
        let (xml, enc) = read_settings()?;
        let new = settings::set_gpu(&xml, Some(clean));
        if new == xml {
            return Ok(());
        }
        let before = vdd_targets()?.len();
        write_settings_bytes(&settings::encode(&new, enc))?;
        reload(&format!("SETGPU \"{clean}\""))?;
        // The monitors come back once the device has restarted on the new GPU.
        wait_for(before, WAIT).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::settings::*;
    use super::settings::set_gpu;
    use super::*;

    const FIXTURE: &str = include_str!("../tests/fixtures/vdd_settings.xml");

    /// Remove `added` once from `s`, so the rest can be compared with the original.
    fn without(s: &str, added: &str) -> String {
        let p = s.find(added).unwrap_or_else(|| panic!("{added:?} not in result"));
        format!("{}{}", &s[..p], &s[p + added.len()..])
    }

    #[test]
    fn fixture_parses_like_the_driver() {
        let p = parse(FIXTURE);
        assert_eq!(p.count, Some(1));
        assert_eq!(p.gpu.as_deref(), Some("default"));
        assert_eq!(p.explicit, vec![(1920, 1080, 60.0), (2560, 1440, 60.0), (3840, 2160, 60.0)]);
        assert_eq!(p.globals, vec![60, 90, 120, 144, 165, 240]);
        assert_eq!(p.resolutions.len(), 3);
        // 3 explicit + 3 resolutions x 6 globals, the 3 x 60 Hz duplicates removed.
        let eff = effective_modes(&p);
        assert_eq!(eff.len(), 18);
        assert_eq!(eff[0], (1920, 1080, 60.0), "first mode = preferred mode");
        assert!(supports(&p, 2560, 1440, 144));
        assert!(!supports(&p, 1280, 720, 60));
        assert!(!supports(&p, 1920, 1080, 75));
    }

    #[test]
    fn set_count_changes_only_the_count() {
        let out = set_count(FIXTURE, 3);
        assert_eq!(out, FIXTURE.replacen("<count>1</count>", "<count>3</count>", 1));
        assert_eq!(parse(&out).count, Some(3));
        assert_eq!(set_count(&out, 1), FIXTURE, "round trip restores every byte");
        assert_eq!(set_count(FIXTURE, 1), FIXTURE, "no change when already set");
    }

    #[test]
    fn count_in_comment_is_ignored_and_all_counts_set() {
        let x = "<vdd_settings>\n  <!-- <count>9</count> -->\n  <monitors><count>2</count></monitors>\n  <other><count>5</count></other>\n</vdd_settings>\n";
        assert_eq!(parse(x).count, Some(5), "driver keeps the last <count>");
        let out = set_count(x, 4);
        assert!(out.contains("<!-- <count>9</count> -->"));
        assert_eq!(out.matches("<count>4</count>").count(), 2);
        assert_eq!(parse(&out).count, Some(4));
    }

    #[test]
    fn set_count_adds_monitors_when_missing() {
        let x = "<?xml version='1.0'?>\r\n<vdd_settings>\r\n    <gpu><friendlyname>default</friendlyname></gpu>\r\n</vdd_settings>\r\n";
        let out = set_count(x, 2);
        assert_eq!(parse(&out).count, Some(2));
        assert_eq!(
            out,
            "<?xml version='1.0'?>\r\n<vdd_settings>\r\n    <gpu><friendlyname>default</friendlyname></gpu>\r\n    <monitors>\r\n        <count>2</count>\r\n    </monitors>\r\n</vdd_settings>\r\n"
        );
        let x2 = "<vdd_settings><monitors>\n</monitors></vdd_settings>";
        assert_eq!(parse(&set_count(x2, 3)).count, Some(3));
        let x3 = "<vdd_settings><monitors/><count/></vdd_settings>";
        assert_eq!(parse(&set_count(x3, 2)).count, Some(2));
    }

    #[test]
    fn set_gpu_edits_friendlyname_only() {
        let name = "NVIDIA GeForce RTX 3060 Laptop GPU";
        let out = set_gpu(FIXTURE, Some(name));
        assert_eq!(out, FIXTURE.replacen("<friendlyname>default</friendlyname>", &format!("<friendlyname>{name}</friendlyname>"), 1));
        assert_eq!(set_gpu(&out, None), FIXTURE);
        let odd = set_gpu(FIXTURE, Some("A&B <x>"));
        assert!(odd.contains("<friendlyname>A&amp;B &lt;x&gt;</friendlyname>"));
        assert_eq!(parse(&odd).gpu.as_deref(), Some("A&B <x>"));
        let empty = "<vdd_settings>\n    <gpu>\n        <friendlyname/>\n    </gpu>\n</vdd_settings>\n";
        assert_eq!(parse(&set_gpu(empty, Some("X"))).gpu.as_deref(), Some("X"));
        let none = "<vdd_settings>\n    <monitors><count>1</count></monitors>\n</vdd_settings>\n";
        let added = set_gpu(none, Some("X"));
        assert_eq!(parse(&added).gpu.as_deref(), Some("X"));
        assert_eq!(parse(&added).count, Some(1));
    }

    #[test]
    fn ensure_modes_keeps_supported_and_adds_missing() {
        assert_eq!(ensure_modes(FIXTURE, &[(1920, 1080, 60), (3840, 2160, 240)]), FIXTURE);
        let out = ensure_modes(FIXTURE, &[(1280, 720, 60), (1920, 1080, 60), (2400, 1080, 120), (1280, 720, 60)]);
        let p = parse(&out);
        assert!(supports(&p, 1280, 720, 60));
        assert!(supports(&p, 2400, 1080, 120));
        assert_eq!(effective_modes(&p)[0], (1280, 720, 60.0), "new modes go first");
        // Exactly the two blocks were added, in the file's style (8/12 spaces).
        let nl = if FIXTURE.contains("\r\n") { "\r\n" } else { "\n" };
        let b1 = format!(
            "{nl}        <resolution> <!-- added by LowCast -->{nl}            <width>1280</width>{nl}            <height>720</height>{nl}            <refresh_rate>60</refresh_rate>{nl}        </resolution>"
        );
        let b2 = b1.replace("1280", "2400").replace("720", "1080").replace(">60<", ">120<");
        assert_eq!(without(&without(&out, &b1), &b2), FIXTURE);
        let lf_fixture = FIXTURE.replace("\r\n", "\n");
        let lf_b1 = b1.replace("\r\n", "\n");
        let lf_b2 = lf_b1.replace("1280", "2400").replace("720", "1080").replace(">60<", ">120<");
        let lf_out = ensure_modes(&lf_fixture, &[(1280, 720, 60), (2400, 1080, 120)]);
        assert_eq!(without(&without(&lf_out, &lf_b1), &lf_b2), lf_fixture);
        assert_eq!(ensure_modes(&out, &[(1280, 720, 60), (2400, 1080, 120)]), out, "idempotent");
        // Other settings untouched.
        assert_eq!(p.count, Some(1));
        assert_eq!(p.gpu.as_deref(), Some("default"));
        assert_eq!(p.globals, parse(FIXTURE).globals);
    }

    #[test]
    fn ensure_modes_respects_driver_mode_limit() {
        let mut x = String::from("<vdd_settings>\n<resolutions>\n");
        for i in 0..120 {
            x += &format!("<resolution><width>{}</width><height>600</height><refresh_rate>60</refresh_rate></resolution>\n", 800 + i * 2);
        }
        x += "</resolutions>\n</vdd_settings>\n";
        let p = parse(&x);
        assert_eq!(effective_modes(&p).len(), MAX_DRIVER_MODES);
        assert!(!supports(&p, 800 + 110 * 2, 600, 60), "mode 111 is cut by the driver");
        let out = ensure_modes(&x, &[(1020, 600, 60)]);
        assert!(supports(&parse(&out), 1020, 600, 60));
    }

    #[test]
    fn ensure_modes_without_or_with_empty_resolutions() {
        let x = "<vdd_settings>\n    <monitors>\n        <count>1</count>\n    </monitors>\n</vdd_settings>\n";
        let out = ensure_modes(x, &[(1280, 720, 60)]);
        assert!(supports(&parse(&out), 1280, 720, 60));
        assert!(out.starts_with("<vdd_settings>\n    <monitors>\n        <count>1</count>\n    </monitors>\n    <resolutions>\n        <resolution>"));
        assert!(out.ends_with("    </resolutions>\n</vdd_settings>\n"));
        let y = "<vdd_settings>\n    <resolutions/>\n</vdd_settings>\n";
        let out = ensure_modes(y, &[(1280, 720, 60)]);
        assert!(supports(&parse(&out), 1280, 720, 60));
        assert_eq!(tokens_balanced(&out), true);
    }

    fn tokens_balanced(x: &str) -> bool {
        // Every start tag has its end tag (sanity check of generated text).
        let opens = x.matches("<resolutions>").count();
        let closes = x.matches("</resolutions>").count();
        opens == closes && x.matches("<resolution>").count() == x.matches("</resolution>").count()
    }

    #[test]
    fn tags_in_attributes_cdata_and_comments_are_skipped() {
        let x = r#"<?xml version="1.0"?><!DOCTYPE x><vdd_settings a="1>2"><![CDATA[<count>7</count>]]><monitors b='x>'><count>3</count></monitors><ns:width>1000</ns:width><height>500</height><refresh_rate>59.94</refresh_rate></vdd_settings>"#;
        let p = parse(x);
        assert_eq!(p.count, Some(3));
        assert_eq!(p.explicit, vec![(1000, 500, 59.94)]);
        assert!(!supports(&p, 1000, 500, 60));
        assert_eq!(parse(&set_count(x, 2)).count, Some(2));
        assert!(set_count(x, 2).contains("<![CDATA[<count>7</count>]]>"));
    }

    #[test]
    fn encodings_round_trip() {
        for enc in [Encoding::Utf8, Encoding::Utf8Bom, Encoding::Utf16LeBom] {
            let b = encode(FIXTURE, enc);
            let (s, e) = decode(&b);
            assert_eq!(e, enc);
            assert_eq!(s, FIXTURE);
            assert_eq!(encode(&s, e), b);
        }
        // What the driver's IXmlWriter writes back (UTF-8 with BOM) still parses.
        let (s, _) = decode(&encode(&set_count(FIXTURE, 2), Encoding::Utf8Bom));
        assert_eq!(parse(&s).count, Some(2));
    }

    #[test]
    fn unescape_entities() {
        assert_eq!(unescape("a&amp;b&lt;&gt;&quot;&apos;&#65;&#x42;&bogus;&"), "a&b<>\"'AB&bogus;&");
    }

    #[test]
    fn identifies_vdd_monitors() {
        assert!(is_vdd_monitor(r"\\?\DISPLAY#MTT1337#5&2b3f1a2&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}", ""));
        assert!(is_vdd_monitor(r"\\?\display#mtt1337#5&2b3f1a2&0&uid257#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}", "Generic"));
        assert!(is_vdd_monitor(r"DISPLAY\MTT1337\5&2B3F1A2&0&UID256", ""));
        assert!(is_vdd_monitor("", "VDD by MTT"));
        assert!(!is_vdd_monitor(r"\\?\DISPLAY#SAM7139#5&1&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}", "SAMSUNG"));
        assert!(!is_vdd_monitor(r"\\?\DISPLAY#MTT13370#x", "VDD"));
    }

    #[test]
    fn quotes_arguments() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg(r"C:\Program Files\x"), r#""C:\Program Files\x""#);
        assert_eq!(quote_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
    }

    #[test]
    fn reads_inf_version() {
        let inf = "[Version]\r\nClass = Display\r\nDriverVer   = 12/03/2026, 26.12.3.103 ; note\r\n";
        assert_eq!(inf_driver_version(inf).as_deref(), Some("26.12.3.103"));
        assert_eq!(inf_driver_version("[Version]\nClass=Display\n"), None);
        // The real package (UTF-16 with BOM), when it is on this machine.
        let pkg = Path::new(r"C:\Users\Tpaha\AppData\Local\Temp\claude\s\355058861473\scratchpad\vdd-dl\x\MttVDD.inf");
        if let Ok(b) = std::fs::read(pkg) {
            let (t, e) = decode(&b);
            assert_eq!(e, Encoding::Utf16LeBom);
            assert_eq!(inf_driver_version(&t).as_deref(), Some("26.12.3.103"));
        }
    }

    #[test]
    fn default_settings_embedded() {
        assert_eq!(parse(DEFAULT_SETTINGS_XML).count, Some(1));
        assert_eq!(settings_path().file_name().unwrap(), SETTINGS_FILE);
    }

    #[cfg(windows)]
    #[test]
    fn read_only_queries_do_not_fail() {
        // Safe on any machine: reads device + display state, changes nothing.
        let _ = is_elevated();
        let s = status();
        assert!(matches!(s, Status::NotInstalled | Status::Installed { .. }), "{s:?}");
        let m = monitors().expect("display configuration query");
        assert!(m.iter().all(|m| is_vdd_monitor(&m.id, &m.name)));
        if s == Status::NotInstalled {
            assert!(m.is_empty(), "virtual monitors without the driver: {m:?}");
            let e = pipe_command("PING", Duration::from_secs(2)).expect_err("no driver, no pipe");
            assert!(e.to_string().contains("not running"), "{e:#}");
            assert!(!ping());
            assert!(set_monitors(&[VirtualMode { w: 1920, h: 1080, hz: 60 }]).is_err());
            assert!(super::set_gpu(None).is_err());
        }
        if !is_elevated() {
            let e = install(Path::new(".")).expect_err("install needs admin");
            assert!(e.to_string().contains("administrator"), "{e:#}");
            assert!(uninstall().is_err());
            assert!(restart_device().is_err());
        }
    }

    // ---------- live tests: need the driver installed; they change the displays ----------
    // cargo test --lib vdd_live -- --ignored --nocapture --test-threads=1

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn vdd_live_status() {
        let s = status();
        println!("status: {s:?}");
        let Status::Installed { version, monitors: active } = s else { panic!("driver not installed: {s:?}") };
        assert_eq!(version.as_deref(), Some("26.12.3.103"), "unexpected driver version");
        let m = monitors().unwrap();
        println!("virtual monitors: {m:#?}");
        assert_eq!(m.iter().filter(|m| m.active).count() as u32, active);
        let pong = pipe_command("PING", Duration::from_secs(3)).expect("driver pipe");
        println!("PING reply: {pong:?}");
        assert!(ping(), "driver does not take commands on {PIPE_NAME}");
        let (xml, _) = settings::decode(&std::fs::read(settings_path()).expect("settings file"));
        let p = parse(&xml);
        println!("settings: count {:?}, gpu {:?}, {} modes", p.count, p.gpu, effective_modes(&p).len());
        assert!(p.count.is_some(), "no <count> in {}", settings_path().display());
        println!("settings writable without admin: {}", settings_writable());
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn vdd_live_set_two_monitors_and_restore() {
        assert!(matches!(status(), Status::Installed { .. }), "driver not installed");
        let path = settings_path();
        let orig_bytes = std::fs::read(&path).expect("settings file");
        let orig = parse(&settings::decode(&orig_bytes).0);
        let before = monitors().unwrap();
        let before_active = before.iter().filter(|m| m.active).count();
        println!("before: {before:#?}");
        assert!(!before.is_empty() || is_elevated(), "precondition: driver enabled with at least 1 monitor (or run elevated)");

        let wanted = [VirtualMode { w: 1920, h: 1080, hz: 60 }, VirtualMode { w: 1280, h: 720, hz: 60 }];
        let body = std::panic::catch_unwind(|| {
            let ids = set_monitors(&wanted).expect("set_monitors(2)");
            println!("ids: {ids:#?}");
            assert_eq!(ids.len(), 2);
            assert_ne!(ids[0], ids[1]);
            assert!(ids.iter().all(|i| is_vdd_monitor(i, "")));
            let now = monitors().unwrap();
            assert_eq!(now.iter().filter(|m| m.active).count(), 2);
            let p = parse(&settings::decode(&std::fs::read(settings_path()).unwrap()).0);
            assert_eq!(p.count, Some(2));
            assert!(wanted.iter().all(|m| supports(&p, m.w, m.h, m.hz)));
            // Second call with the same modes changes nothing and returns the same ids.
            assert_eq!(set_monitors(&wanted).expect("set_monitors again"), ids);
        });

        // Always restore: the original file, then the original number of monitors.
        let _g = lock();
        win::write_settings_bytes(&orig_bytes).expect("restore settings file");
        if before.is_empty() {
            drop(_g);
            set_monitors(&[]).expect("restore: no virtual monitors");
        } else {
            let n = orig.count.unwrap_or(1).max(1);
            win::reload(&format!("SETDISPLAYCOUNT {n}")).expect("restore: reload");
            let deadline = std::time::Instant::now() + WAIT;
            while monitors().unwrap().len() != before.len() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(250));
            }
            // The driver's pipe command rewrites the file: put the original bytes back.
            win::write_settings_bytes(&orig_bytes).expect("restore settings file again");
            drop(_g);
        }
        std::thread::sleep(Duration::from_secs(2));
        let after = monitors().unwrap();
        println!("after: {after:#?}");
        assert_eq!(std::fs::read(&path).unwrap(), orig_bytes, "settings file not restored");
        assert_eq!(after.len(), before.len(), "number of virtual monitors not restored");
        assert_eq!(after.iter().filter(|m| m.active).count(), before_active, "active virtual monitors not restored");
        if let Err(e) = body {
            std::panic::resume_unwind(e);
        }
    }
}
