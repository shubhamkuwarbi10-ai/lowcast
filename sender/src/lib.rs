//! LowCast: low-latency screen casting from a PC to Android phones and TVs.
//! Two front ends share this library: `lowcast` (command line) and `lowcast-app` (window).

pub mod audio;
pub mod capture;
pub mod discovery;
pub mod displays;
pub mod engine;
pub mod extend;
pub mod flv;
pub mod link;
pub mod netinfo;
pub mod plan;
pub mod protocol;
pub mod receiver;
pub mod share;
pub mod vdd;

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;

pub fn hostname() -> String {
    gethostname::gethostname().to_string_lossy().into_owned()
}

/// A helper process (FFmpeg) that never opens a console window. The window app has no
/// console, so on Windows every child would otherwise flash a black terminal window.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// Find an FFmpeg tool ("ffmpeg" or "ffplay"). Apps started from the Start menu, Finder or
/// a desktop launcher often have a shorter PATH than a terminal, so also look where the
/// usual installers put it. Order: next to this program, PATH, then installer locations.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())) {
        dirs.push(d);
    }
    if let Some(p) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&p));
    }
    #[cfg(windows)]
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        // winget: a link folder (on PATH only for programs started after the install),
        // and the package folders themselves.
        let wg = PathBuf::from(la).join("Microsoft").join("WinGet");
        dirs.push(wg.join("Links"));
        if let Ok(pkgs) = std::fs::read_dir(wg.join("Packages")) {
            for p in pkgs.flatten().filter(|p| p.file_name().to_string_lossy().to_lowercase().contains("ffmpeg")) {
                if let Ok(subs) = std::fs::read_dir(p.path()) {
                    dirs.extend(subs.flatten().map(|s| s.path().join("bin")));
                }
            }
        }
    }
    #[cfg(windows)]
    for v in ["ProgramFiles", "ChocolateyInstall"] {
        if let Some(d) = std::env::var_os(v) {
            dirs.push(PathBuf::from(&d).join("ffmpeg").join("bin"));
            dirs.push(PathBuf::from(d).join("bin"));
        }
    }
    #[cfg(not(windows))]
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/snap/bin"].map(PathBuf::from));
    dirs.into_iter().map(|d| d.join(&exe)).find(|p| p.is_file())
}
