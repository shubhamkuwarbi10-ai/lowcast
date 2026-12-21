//! Load measurement while casts run: whole-machine CPU, CPU of the sender processes and
//! all their children (FFmpeg), and GPU engine utilisation (3D, VideoEncode, Copy, ...)
//! from the same per-process counters Task Manager uses. Windows only; elsewhere the
//! monitor records nothing and the report says so.

use crate::stats;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// One instance of `\GPU Engine(*)`, e.g.
/// `pid_1234_luid_0x00000000_0x0000C1E3_phys_0_eng_3_engtype_VideoEncode`.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineInstance {
    pub pid: u32,
    pub luid: String,
    pub phys: u32,
    pub eng: u32,
    pub engtype: String,
}

pub fn parse_engine_instance(s: &str) -> Option<EngineInstance> {
    let rest = s.strip_prefix("pid_")?;
    let (pid, rest) = rest.split_once("_luid_")?;
    let (luid, rest) = rest.split_once("_phys_")?;
    let (phys, rest) = rest.split_once("_eng_")?;
    let (eng, engtype) = rest.split_once("_engtype_")?;
    Some(EngineInstance {
        pid: pid.parse().ok()?,
        luid: luid.to_string(),
        phys: phys.parse().ok()?,
        eng: eng.parse().ok()?,
        engtype: if engtype.is_empty() { "Unknown".into() } else { engtype.to_string() },
    })
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct GpuLoad {
    /// Engine type -> busiest engine of that type (all processes), % (Task Manager style).
    pub sys: BTreeMap<String, f64>,
    /// Same, counting only our processes.
    pub ours: BTreeMap<String, f64>,
    /// "luid engtype" -> busiest engine of that type on that adapter (all processes).
    pub by_adapter: BTreeMap<String, f64>,
    /// "luid engtype" -> busiest engine of that type on that adapter, our processes only.
    pub ours_by_adapter: BTreeMap<String, f64>,
}

/// Per engine (adapter, physical index, engine index): sum over processes. Per engine type:
/// the busiest engine, because a type with several engines is shown by its busiest one.
pub fn aggregate_gpu(items: &[(EngineInstance, f64)], ours: &HashSet<u32>) -> GpuLoad {
    let mut engines: HashMap<(&str, u32, u32), (&str, f64, f64)> = HashMap::new();
    for (e, v) in items {
        let ent = engines.entry((&e.luid, e.phys, e.eng)).or_insert((&e.engtype, 0.0, 0.0));
        ent.1 += v;
        if ours.contains(&e.pid) {
            ent.2 += v;
        }
    }
    let mut g = GpuLoad::default();
    for ((luid, _, _), (ty, all, mine)) in engines {
        let m = |map: &mut BTreeMap<String, f64>, k: String, v: f64| {
            let e = map.entry(k).or_insert(0.0);
            *e = e.max(v);
        };
        m(&mut g.sys, ty.to_string(), all);
        m(&mut g.ours, ty.to_string(), mine);
        m(&mut g.by_adapter, format!("{luid} {ty}"), all);
        m(&mut g.ours_by_adapter, format!("{luid} {ty}"), mine);
    }
    g
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Sample {
    /// End of the interval, seconds since the monitor started.
    pub t: f64,
    pub dt: f64,
    pub sys_cpu_pct: f64,
    pub ours_core_pct: f64,
    pub ours_machine_pct: f64,
    pub by_exe_core_pct: BTreeMap<String, f64>,
    pub procs: usize,
    pub gpu: GpuLoad,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Totals {
    pub samples: usize,
    pub seconds: f64,
    pub ncpu: usize,
    /// Whole machine, % of all logical CPUs.
    pub sys_cpu_pct: f64,
    /// Sender processes + children, % of all logical CPUs.
    pub ours_machine_pct: f64,
    /// The same as % of one core (100 = one core fully busy).
    pub ours_core_pct: f64,
    pub ours_core_pct_peak: f64,
    pub by_exe_core_pct: BTreeMap<String, f64>,
    /// Mean over the samples of each engine type's busiest engine.
    pub gpu: GpuLoad,
}

/// Time-weighted averages of the samples that lie inside [from, to] (monitor seconds).
pub fn totals(samples: &[Sample], from: f64, to: f64, ncpu: usize) -> Option<Totals> {
    let inside: Vec<&Sample> = samples.iter().filter(|s| s.t - s.dt >= from - 0.1 && s.t <= to + 0.1).collect();
    let sel = if inside.is_empty() { samples.iter().filter(|s| s.t > from && s.t - s.dt < to).collect() } else { inside };
    let wall: f64 = sel.iter().map(|s| s.dt).sum();
    if sel.is_empty() || wall <= 0.0 {
        return None;
    }
    let avg = |f: &dyn Fn(&Sample) -> f64| sel.iter().map(|s| f(s) * s.dt).sum::<f64>() / wall;
    let avg_map = |f: &dyn Fn(&Sample) -> &BTreeMap<String, f64>| {
        let mut out = BTreeMap::new();
        for s in &sel {
            for (k, v) in f(s) {
                *out.entry(k.clone()).or_insert(0.0) += v * s.dt / wall;
            }
        }
        out
    };
    Some(Totals {
        samples: sel.len(),
        seconds: wall,
        ncpu,
        sys_cpu_pct: avg(&|s| s.sys_cpu_pct),
        ours_machine_pct: avg(&|s| s.ours_machine_pct),
        ours_core_pct: avg(&|s| s.ours_core_pct),
        ours_core_pct_peak: sel.iter().map(|s| s.ours_core_pct).fold(0.0, f64::max),
        by_exe_core_pct: avg_map(&|s| &s.by_exe_core_pct),
        gpu: GpuLoad { sys: avg_map(&|s| &s.gpu.sys), ours: avg_map(&|s| &s.gpu.ours), by_adapter: avg_map(&|s| &s.gpu.by_adapter),
            ours_by_adapter: avg_map(&|s| &s.gpu.ours_by_adapter),
        },
    })
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct MonitorData {
    pub samples: Vec<Sample>,
    pub ncpu: usize,
    /// Ok(instances seen in the last read) or why GPU counters are unavailable.
    pub gpu_status: String,
    pub gpu_ok: bool,
    /// Executable name -> number of distinct processes seen.
    pub processes: BTreeMap<String, usize>,
}

pub struct Monitor {
    t0: Instant,
    stop: Arc<AtomicBool>,
    roots: Arc<Mutex<Vec<u32>>>,
    handle: Option<JoinHandle<MonitorData>>,
}

impl Monitor {
    pub fn start(interval: Duration) -> Monitor {
        let t0 = Instant::now();
        let stop = Arc::new(AtomicBool::new(false));
        let roots = Arc::new(Mutex::new(Vec::new()));
        let (s, r) = (stop.clone(), roots.clone());
        let handle = std::thread::spawn(move || imp::run(t0, interval, s, r));
        Monitor { t0, stop, roots, handle: Some(handle) }
    }

    /// Track this process and all of its descendants.
    pub fn add_root(&self, pid: u32) {
        self.roots.lock().unwrap().push(pid);
    }

    /// Seconds since the monitor started (the samples' time base).
    pub fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    pub fn finish(mut self) -> MonitorData {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.take().map(|h| h.join().unwrap_or_default()).unwrap_or_default()
    }
}

pub fn ncpu() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

pub use imp::{descendants, is_alive, terminate};

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    use windows::Win32::System::Performance::{
        PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW, PDH_FMT, PDH_FMT_COUNTERVALUE_ITEM_W,
        PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    };
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, GetSystemTimes, OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    const PDH_FMT_NOCAP100: u32 = 0x0000_8000;
    const STILL_ACTIVE: u32 = 259;

    fn ft(f: FILETIME) -> u64 {
        stats::filetime(f.dwLowDateTime, f.dwHighDateTime)
    }

    /// All processes as (pid, parent pid, exe name).
    fn snapshot() -> Vec<(u32, u32, String)> {
        let mut out = Vec::new();
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snap, &mut e).is_ok();
            while ok {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                out.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase()));
                ok = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        out
    }

    /// Roots plus all their descendants, with exe names.
    fn tree(roots: &[u32]) -> Vec<(u32, String)> {
        let all = snapshot();
        let mut found: Vec<(u32, String)> = all.iter().filter(|p| roots.contains(&p.0)).map(|p| (p.0, p.2.clone())).collect();
        let mut i = 0;
        while i < found.len() {
            let parent = found[i].0;
            for p in &all {
                if p.1 == parent && p.0 != parent && !found.iter().any(|f| f.0 == p.0) {
                    found.push((p.0, p.2.clone()));
                }
            }
            i += 1;
        }
        found
    }

    pub fn descendants(roots: &[u32]) -> Vec<u32> {
        tree(roots).into_iter().map(|p| p.0).filter(|p| !roots.contains(p)).collect()
    }

    pub fn is_alive(pid: u32) -> bool {
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
            let mut code = 0u32;
            let alive = GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE;
            let _ = CloseHandle(h);
            alive
        }
    }

    pub fn terminate(pid: u32) {
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                let _ = TerminateProcess(h, 1);
                let _ = CloseHandle(h);
            }
        }
    }

    fn system_times() -> (u64, u64, u64) {
        let (mut i, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
        unsafe {
            let _ = GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u));
        }
        (ft(i), ft(k), ft(u))
    }

    /// (creation time, kernel + user CPU time), 100 ns units.
    fn process_times(h: HANDLE) -> Option<(u64, u64)> {
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).ok()? };
        Some((ft(c), ft(k) + ft(u)))
    }

    struct Gpu {
        q: PDH_HQUERY,
        c: PDH_HCOUNTER,
        buf: Vec<u64>,
    }

    impl Gpu {
        fn open() -> Result<Gpu, String> {
            unsafe {
                let mut q = PDH_HQUERY(std::ptr::null_mut());
                let r = PdhOpenQueryW(PCWSTR::null(), 0, &mut q);
                if r != 0 {
                    return Err(format!("PdhOpenQuery failed 0x{r:08x}"));
                }
                let mut c = PDH_HCOUNTER(std::ptr::null_mut());
                let r = PdhAddEnglishCounterW(q, w!("\\GPU Engine(*)\\Utilization Percentage"), 0, &mut c);
                if r != 0 {
                    let _ = PdhCloseQuery(q);
                    return Err(format!("GPU Engine counter unavailable (0x{r:08x}); needs Windows 10 1709+ and a WDDM 2.x driver"));
                }
                let _ = PdhCollectQueryData(q);
                Ok(Gpu { q, c, buf: Vec::new() })
            }
        }

        fn read(&mut self) -> Vec<(EngineInstance, f64)> {
            let fmt = PDH_FMT(PDH_FMT_DOUBLE.0 | PDH_FMT_NOCAP100);
            let mut out = Vec::new();
            unsafe {
                if PdhCollectQueryData(self.q) != 0 {
                    return out;
                }
                for _ in 0..3 {
                    let (mut size, mut count) = (0u32, 0u32);
                    let r = PdhGetFormattedCounterArrayW(self.c, fmt, &mut size, &mut count, None);
                    if r != PDH_MORE_DATA {
                        return out;
                    }
                    self.buf.resize(size as usize / 8 + 2, 0);
                    let items = self.buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
                    let r = PdhGetFormattedCounterArrayW(self.c, fmt, &mut size, &mut count, Some(items));
                    if r == PDH_MORE_DATA {
                        continue;
                    }
                    if r != 0 {
                        return out;
                    }
                    for i in 0..count as usize {
                        let it = &*items.add(i);
                        // 0 = valid data, 1 = new data; anything else has no rate yet.
                        if it.FmtValue.CStatus > 1 {
                            continue;
                        }
                        let Ok(name) = it.szName.to_string() else { continue };
                        if let Some(e) = parse_engine_instance(&name) {
                            out.push((e, it.FmtValue.Anonymous.doubleValue));
                        }
                    }
                    return out;
                }
            }
            out
        }
    }

    impl Drop for Gpu {
        fn drop(&mut self) {
            unsafe {
                let _ = PdhCloseQuery(self.q);
            }
        }
    }

    struct Proc {
        h: HANDLE,
        last: u64,
        exe: String,
    }

    pub fn run(t0: Instant, interval: Duration, stop: Arc<AtomicBool>, roots: Arc<Mutex<Vec<u32>>>) -> MonitorData {
        let ncpu = ncpu();
        // FILETIME of the monitor start: processes created after it count from zero CPU.
        let start_ft = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64 / 100 + 116_444_736_000_000_000)
            .unwrap_or(0);
        // PDH wildcard queries can take seconds to open and tens of ms per read, so the GPU
        // is read on its own thread; each CPU sample takes the latest GPU reading.
        let ours_shared: Arc<Mutex<HashSet<u32>>> = Arc::default();
        let gpu_latest: Arc<Mutex<(GpuLoad, usize)>> = Arc::default();
        let gpu_thread = {
            let (stop, ours, latest) = (stop.clone(), ours_shared.clone(), gpu_latest.clone());
            std::thread::spawn(move || -> String {
                let t = Instant::now();
                let mut g = match Gpu::open() {
                    Ok(g) => g,
                    Err(e) => return e,
                };
                let opened = t.elapsed().as_secs_f64();
                let mut last_read = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    let wake = last_read + interval;
                    while Instant::now() < wake && !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    last_read = Instant::now();
                    let items = g.read();
                    let load = aggregate_gpu(&items, &ours.lock().unwrap());
                    *latest.lock().unwrap() = (load, items.len());
                }
                format!("PDH opened in {opened:.1} s; {} GPU engine instances in the last read", latest.lock().unwrap().1)
            })
        };
        let mut data = MonitorData { ncpu, ..Default::default() };
        let mut procs: HashMap<u32, Proc> = HashMap::new();
        let mut sys_last = system_times();
        let mut t_last = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let wake = t_last + interval;
            while Instant::now() < wake && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10).min(wake.saturating_duration_since(Instant::now())));
            }
            let roots_now = roots.lock().unwrap().clone();
            for (pid, exe) in tree(&roots_now) {
                if procs.contains_key(&pid) {
                    continue;
                }
                let Ok(h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else { continue };
                let Some((created, cpu)) = process_times(h) else {
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                    continue;
                };
                *data.processes.entry(exe.clone()).or_insert(0) += 1;
                procs.insert(pid, Proc { h, last: if created >= start_ft { 0 } else { cpu }, exe });
            }
            let now = Instant::now();
            let dt = now.duration_since(t_last).as_secs_f64();
            t_last = now;
            let mut ticks = 0u64;
            let mut by_exe: BTreeMap<String, u64> = BTreeMap::new();
            for p in procs.values_mut() {
                if let Some((_, cpu)) = process_times(p.h) {
                    let d = cpu.saturating_sub(p.last);
                    p.last = cpu;
                    ticks += d;
                    *by_exe.entry(p.exe.clone()).or_insert(0) += d;
                }
            }
            let sys = system_times();
            let sys_pct = stats::system_busy_pct(sys.0.saturating_sub(sys_last.0), sys.1.saturating_sub(sys_last.1), sys.2.saturating_sub(sys_last.2));
            sys_last = sys;
            let (machine, core) = stats::process_cpu_pct(ticks, dt, ncpu);
            *ours_shared.lock().unwrap() = procs.keys().copied().collect();
            let gpu_load = gpu_latest.lock().unwrap().0.clone();
            data.samples.push(Sample {
                t: t0.elapsed().as_secs_f64(),
                dt,
                sys_cpu_pct: sys_pct,
                ours_core_pct: core,
                ours_machine_pct: machine,
                by_exe_core_pct: by_exe.into_iter().map(|(k, v)| (k, stats::process_cpu_pct(v, dt, ncpu).1)).collect(),
                procs: procs.len(),
                gpu: gpu_load,
            });
        }
        for p in procs.values() {
            unsafe {
                let _ = CloseHandle(p.h);
            }
        }
        data.gpu_status = gpu_thread.join().unwrap_or_else(|_| "GPU thread panicked".into());
        data.gpu_ok = gpu_latest.lock().unwrap().1 > 0;
        data
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn descendants(_roots: &[u32]) -> Vec<u32> {
        Vec::new()
    }
    pub fn is_alive(_pid: u32) -> bool {
        false
    }
    pub fn terminate(_pid: u32) {}

    pub fn run(_t0: Instant, _interval: Duration, stop: Arc<AtomicBool>, _roots: Arc<Mutex<Vec<u32>>>) -> MonitorData {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
        MonitorData { ncpu: ncpu(), gpu_status: "CPU/GPU load measurement is implemented for Windows only".into(), ..Default::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_engine_names() {
        let e = parse_engine_instance("pid_1234_luid_0x00000000_0x0000C1E3_phys_0_eng_3_engtype_VideoEncode").unwrap();
        assert_eq!(e, EngineInstance { pid: 1234, luid: "0x00000000_0x0000C1E3".into(), phys: 0, eng: 3, engtype: "VideoEncode".into() });
        let e = parse_engine_instance("pid_8_luid_0x00000000_0x0001A2B4_phys_1_eng_12_engtype_Legacy Overlay").unwrap();
        assert_eq!((e.phys, e.eng, e.engtype.as_str()), (1, 12, "Legacy Overlay"));
        assert_eq!(parse_engine_instance("pid_8_luid_0x0_0x1_phys_0_eng_0_engtype_").unwrap().engtype, "Unknown");
        assert!(parse_engine_instance("_Total").is_none());
        assert!(parse_engine_instance("pid_x_luid_0_phys_0_eng_0_engtype_3D").is_none());
    }

    #[test]
    fn gpu_aggregation_sums_processes_per_engine_and_takes_busiest_engine() {
        let p = |s: &str| parse_engine_instance(s).unwrap();
        let items = vec![
            (p("pid_1_luid_0x0_0xA_phys_0_eng_0_engtype_3D"), 10.0),
            (p("pid_2_luid_0x0_0xA_phys_0_eng_0_engtype_3D"), 15.0), // same engine: 25 total
            (p("pid_2_luid_0x0_0xA_phys_0_eng_1_engtype_3D"), 40.0), // another 3D engine: busiest
            (p("pid_1_luid_0x0_0xA_phys_0_eng_5_engtype_VideoEncode"), 30.0),
            (p("pid_3_luid_0x0_0xA_phys_0_eng_5_engtype_VideoEncode"), 5.0),
            (p("pid_9_luid_0x0_0xB_phys_0_eng_0_engtype_3D"), 60.0), // second GPU
        ];
        let ours: HashSet<u32> = [1, 3].into_iter().collect();
        let g = aggregate_gpu(&items, &ours);
        assert_eq!(g.sys["3D"], 60.0);
        assert_eq!(g.sys["VideoEncode"], 35.0);
        assert_eq!(g.ours["3D"], 10.0);
        assert_eq!(g.ours["VideoEncode"], 35.0);
        assert_eq!(g.by_adapter["0x0_0xA 3D"], 40.0);
        assert_eq!(g.by_adapter["0x0_0xB 3D"], 60.0);
        assert_eq!(g.ours_by_adapter["0x0_0xA VideoEncode"], 35.0);
        assert_eq!(g.ours_by_adapter["0x0_0xB 3D"], 0.0);
    }

    #[test]
    fn totals_are_time_weighted_and_windowed() {
        let s = |t: f64, dt: f64, cpu: f64| Sample { t, dt, ours_core_pct: cpu, sys_cpu_pct: cpu / 2.0, ..Default::default() };
        let samples = vec![s(0.5, 0.5, 900.0), s(1.0, 0.5, 100.0), s(2.0, 1.0, 40.0), s(2.5, 0.5, 900.0)];
        let t = totals(&samples, 0.5, 2.0, 8).unwrap();
        assert_eq!(t.samples, 2);
        assert!((t.ours_core_pct - 60.0).abs() < 1e-9); // (100*0.5 + 40*1.0) / 1.5
        assert!((t.sys_cpu_pct - 30.0).abs() < 1e-9);
        assert_eq!(t.ours_core_pct_peak, 100.0);
        assert!(totals(&[], 0.0, 1.0, 8).is_none());
    }
}
