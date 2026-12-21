//! Receivers as extra screens: turns "this device is a screen of this size, on this side
//! of the main one" into virtual monitors (Virtual Display Driver), sized and placed, and
//! tells each cast which display to capture.
//!
//! All driver and layout work runs on one background thread (a driver reload takes
//! seconds). Callers state what they want with [`Extend::set`]; casts read their screen
//! with [`Extend::assigned`] and restart when [`Extend::generation`] changes.

use crate::displays::{self, CaptureTarget, Side, TempLayout};
use crate::vdd::{self, VirtualMode};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long "only this device" lasts before it reverts unless the user keeps it.
pub const KEEP_WITHIN: Duration = Duration::from_secs(15);

/// One receiver that should be its own screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Want {
    /// Caller's key for the receiver.
    pub key: String,
    pub mode: VirtualMode,
    /// Where it sits next to the main screen (Extend). Ignored when `only`.
    pub side: Side,
    /// The PC's own screens switch off while this one is shown.
    pub only: bool,
}

/// A receiver's virtual screen, ready to capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assigned {
    /// `displays::Display::id`
    pub id: String,
    pub target: CaptureTarget,
    /// Its size and refresh rate: a change restarts the capture, like a new target.
    pub mode: VirtualMode,
}

#[derive(Default)]
struct State {
    want: Vec<Want>,
    /// What the worker last finished applying (`None` = never).
    applied: Option<Vec<Want>>,
    assigned: HashMap<String, Result<Assigned, String>>,
    /// Per receiver: bumped when its screen changed.
    generation: HashMap<String, u64>,
    /// "Only this device" timed out for these: treated as extra screens until the caller
    /// stops asking for "only".
    refused: HashSet<String>,
    reverted: Vec<String>,
    busy: bool,
    /// "Only this device" active since, and whether the user kept it.
    only_since: Option<Instant>,
    kept: bool,
    quit: bool,
}

pub struct Extend {
    state: Mutex<State>,
    wake: Condvar,
}

impl Extend {
    pub fn start() -> Arc<Extend> {
        let e = Arc::new(Extend { state: Mutex::new(State::default()), wake: Condvar::new() });
        let w = e.clone();
        std::thread::Builder::new().name("lowcast-extend".into()).spawn(move || w.run()).expect("thread");
        e
    }

    /// The screens wanted now, in any order. Cheap when nothing changed.
    pub fn set(&self, mut want: Vec<Want>) {
        want.sort_by(|a, b| a.key.cmp(&b.key));
        let mut s = self.state.lock().unwrap();
        for w in want.iter_mut() {
            if s.refused.contains(&w.key) {
                if w.only {
                    w.only = false;
                } else {
                    s.refused.remove(&w.key);
                }
            }
        }
        if s.want != want {
            s.want = want;
            self.wake.notify_all();
        }
    }

    /// The receiver's screen: None while it is being set up (or not wanted), Err if it failed.
    pub fn assigned(&self, key: &str) -> Option<Result<Assigned, String>> {
        let s = self.state.lock().unwrap();
        if s.applied.as_ref() != Some(&s.want) {
            return None; // a change is pending: the old answer may be stale
        }
        s.assigned.get(key).cloned()
    }

    /// Changes whenever this receiver's screen changed (new output to capture): its cast
    /// restarts then.
    pub fn generation(&self, key: &str) -> u64 {
        self.state.lock().unwrap().generation.get(key).copied().unwrap_or(0)
    }

    /// Receivers whose "only this device" reverted because nobody pressed Keep in time.
    pub fn take_reverted(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().reverted)
    }

    pub fn busy(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.busy || s.applied.as_ref() != Some(&s.want)
    }

    /// Seconds left before "only this device" reverts, while the user has not kept it.
    pub fn only_countdown(&self) -> Option<Duration> {
        let s = self.state.lock().unwrap();
        match (s.only_since, s.kept) {
            (Some(t), false) => Some(KEEP_WITHIN.saturating_sub(t.elapsed())),
            _ => None,
        }
    }

    pub fn keep(&self) {
        self.state.lock().unwrap().kept = true;
    }

    /// Put the PC's screens back and remove the virtual ones; waits until done.
    pub fn shutdown(&self) {
        let mut s = self.state.lock().unwrap();
        s.want.clear();
        s.quit = true;
        self.wake.notify_all();
        let t = Instant::now();
        while (s.busy || s.applied.as_ref().is_some_and(|a| !a.is_empty())) && t.elapsed() < Duration::from_secs(20) {
            s = self.wake.wait_timeout(s, Duration::from_millis(100)).unwrap().0;
        }
    }

    fn run(self: Arc<Self>) {
        let mut only: Option<TempLayout> = None;
        loop {
            let want = {
                let mut s = self.state.lock().unwrap();
                loop {
                    // Unkept "only" layout times out: the desired state drops `only`.
                    if let (Some(t), false) = (s.only_since, s.kept) {
                        if t.elapsed() >= KEEP_WITHIN {
                            let keys: Vec<String> = s.want.iter().filter(|w| w.only).map(|w| w.key.clone()).collect();
                            for w in s.want.iter_mut() {
                                w.only = false;
                            }
                            s.refused.extend(keys.iter().cloned());
                            s.reverted.extend(keys);
                            s.only_since = None;
                        }
                    }
                    if s.applied.as_ref() != Some(&s.want) {
                        break;
                    }
                    if s.quit {
                        return;
                    }
                    s = self.wake.wait_timeout(s, Duration::from_millis(250)).unwrap().0;
                }
                s.busy = true;
                s.want.clone()
            };
            let (assigned, only_on) = apply(&want, &mut only);
            let mut s = self.state.lock().unwrap();
            let changed: Vec<String> = assigned.keys().chain(s.assigned.keys()).filter(|k| assigned.get(*k) != s.assigned.get(*k)).cloned().collect();
            for k in changed {
                *s.generation.entry(k).or_insert(0) += 1;
            }
            s.assigned = assigned;
            s.applied = Some(want);
            match (only_on, s.only_since) {
                (true, None) => {
                    s.only_since = Some(Instant::now());
                    s.kept = false;
                }
                (false, _) => {
                    s.only_since = None;
                    s.kept = false;
                }
                _ => {}
            }
            s.busy = false;
            self.wake.notify_all();
        }
    }
}

/// Modes the driver must offer, one per screen, in `want` order.
pub fn modes(want: &[Want]) -> Vec<VirtualMode> {
    want.iter().map(|w| w.mode).collect()
}

/// Sizes the app offers, added to the driver's list up front: picking one later then needs
/// no driver restart.
pub const COMMON_MODES: [VirtualMode; 4] = [
    VirtualMode { w: 1280, h: 720, hz: 60 },
    VirtualMode { w: 1920, h: 1080, hz: 60 },
    VirtualMode { w: 2560, h: 1440, hz: 60 },
    VirtualMode { w: 3840, h: 2160, hz: 60 },
];

/// How many virtual monitors to keep and which modes to offer. Every driver restart is a
/// crash of its host process, and Windows stops restarting a driver that crashes too
/// often, so the pool never shrinks (unused monitors are only taken off the desktop) and
/// all common modes are added in the same restart as the first screen.
pub fn pool(want: &[Want], present: usize) -> (usize, Vec<VirtualMode>) {
    let n = want.len().max(present).max(1);
    let mut m = modes(want);
    for c in COMMON_MODES {
        if !m.contains(&c) {
            m.push(c);
        }
    }
    (n, m)
}

/// For each screen, what it is placed next to: the previous screen on the same side, or
/// the main screen (None). Keeps several "right of" screens in a row instead of stacked.
pub fn anchors(want: &[Want]) -> Vec<Option<usize>> {
    want.iter()
        .enumerate()
        .map(|(i, w)| (0..i).rev().find(|&j| !want[j].only && !w.only && want[j].side == w.side))
        .collect()
}

/// Make the layout match `want`. Returns each receiver's screen and whether "only" is on.
fn apply(want: &[Want], only: &mut Option<TempLayout>) -> (HashMap<String, Result<Assigned, String>>, bool) {
    // Any "only" layout is rebuilt from the real one.
    if let Some(l) = only.take() {
        let _ = l.revert();
    }
    let fail = |e: String| (want.iter().map(|w| (w.key.clone(), Err(e.clone()))).collect(), false);
    if want.is_empty() {
        // The driver keeps at least one monitor; take its screens off the desktop instead.
        if let Ok(ms) = vdd::monitors() {
            let ids: Vec<&str> = ms.iter().filter(|m| m.active).map(|m| m.id.as_str()).collect();
            if !ids.is_empty() {
                let _ = displays::switch_off(&ids);
            }
        }
        return (HashMap::new(), false);
    }
    let present = vdd::monitors().map(|m| m.len()).unwrap_or(0);
    let (n, offer) = pool(want, present);
    let mut ids = match vdd::set_monitors_pool(n, want.len(), &offer) {
        Ok(ids) => ids,
        // New monitors can arrive switched off (Windows remembers that); switch them on.
        Err(_) => match displays::set_extend_all().map_err(|e| format!("{e:#}")).and_then(|_| vdd::set_monitors_pool(n, want.len(), &offer).map_err(|e| format!("{e:#}"))) {
            Ok(ids) => ids,
            Err(e) => return fail(e),
        },
    };
    if ids.len() < want.len() {
        return fail(format!("expected {} virtual screens, Windows has {}", want.len(), ids.len()));
    }
    // Spare monitors of the pool stay connected but off the desktop.
    let spare = ids.split_off(want.len());
    if let Ok(ms) = vdd::monitors() {
        let on: Vec<&str> = ms.iter().filter(|m| m.active && spare.contains(&m.id)).map(|m| m.id.as_str()).collect();
        if !on.is_empty() {
            let _ = displays::switch_off(&on);
        }
    }
    // Windows may have put the new set of monitors in "Duplicate": modes and positions can
    // only be set per screen once each has its own part of the desktop.
    if displays::list().map(|l| displays::cloned(&l)).unwrap_or(false) {
        if let Err(e) = displays::unclone() {
            return fail(format!("the screens are duplicated and separating them failed: {e:#}"));
        }
        if displays::list().map(|l| displays::cloned(&l)).unwrap_or(false) {
            return fail("the screens are still duplicated (Win+P: Extend)".into());
        }
    }
    let mut errs: HashMap<usize, String> = HashMap::new();
    for (i, (w, id)) in want.iter().zip(&ids).enumerate() {
        if let Err(e) = displays::set_mode(id, w.mode.w, w.mode.h, w.mode.hz) {
            errs.insert(i, format!("cannot set {}x{} @ {} Hz: {e:#}", w.mode.w, w.mode.h, w.mode.hz));
        }
    }
    let main = displays::list().ok().and_then(|l| l.into_iter().find(|d| d.primary && !d.is_virtual)).map(|d| d.id);
    if let Some(main) = &main {
        for (i, a) in anchors(want).into_iter().enumerate() {
            if want[i].only {
                continue;
            }
            let next_to = a.map(|j| ids[j].as_str()).unwrap_or(main);
            if let Err(e) = displays::place(&ids[i], next_to, want[i].side) {
                errs.entry(i).or_insert(format!("cannot place the screen: {e:#}"));
            }
        }
    }
    let only_on = match want.iter().position(|w| w.only) {
        Some(o) => {
            // That receiver first (it becomes the main screen), then the other virtual ones.
            let mut keep: Vec<&str> = vec![ids[o].as_str()];
            keep.extend(ids.iter().enumerate().filter(|(i, _)| *i != o).map(|(_, id)| id.as_str()));
            match displays::show_only(&keep) {
                Ok(l) => {
                    *only = Some(l);
                    true
                }
                Err(e) => {
                    errs.insert(o, format!("cannot switch the PC's screens off: {e:#}"));
                    false
                }
            }
        }
        None => false,
    };
    // Output numbers change with the layout: look them up last.
    let list = displays::list().unwrap_or_default();
    let out = want
        .iter()
        .zip(&ids)
        .enumerate()
        .map(|(i, (w, id))| {
            let r = match (errs.remove(&i), list.iter().find(|d| d.id.eq_ignore_ascii_case(id))) {
                (Some(e), _) => Err(e),
                (None, Some(d)) => d.capture.map(|target| Assigned { id: id.clone(), target, mode: w.mode }).ok_or_else(|| "the virtual screen cannot be captured".to_string()),
                (None, None) => Err("the virtual screen is not on the desktop".to_string()),
            };
            (w.key.clone(), r)
        })
        .collect();
    (out, only_on)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(key: &str, side: Side, only: bool) -> Want {
        Want { key: key.into(), mode: VirtualMode { w: 1920, h: 1080, hz: 60 }, side, only }
    }

    #[test]
    fn screens_on_one_side_line_up() {
        let want = [w("a", Side::Right, false), w("b", Side::Left, false), w("c", Side::Right, false), w("d", Side::Right, false)];
        assert_eq!(anchors(&want), vec![None, None, Some(0), Some(2)]);
    }

    #[test]
    fn only_screens_are_not_anchors() {
        let want = [w("a", Side::Right, true), w("b", Side::Right, false)];
        assert_eq!(anchors(&want), vec![None, None]);
    }

    #[test]
    fn the_pool_never_shrinks_and_offers_common_sizes() {
        let one = [w("a", Side::Right, false)];
        let (n, m) = pool(&one, 0);
        assert_eq!(n, 1);
        assert_eq!(m[0], VirtualMode { w: 1920, h: 1080, hz: 60 }, "wanted modes first");
        assert!(COMMON_MODES.iter().all(|c| m.contains(c)));
        assert_eq!(m.len(), 4, "no duplicates");
        assert_eq!(pool(&one, 3).0, 3, "three exist: keep them, use one");
        assert_eq!(pool(&[], 0).0, 1, "the driver's minimum");
        let mut odd = w("p", Side::Left, false);
        odd.mode = VirtualMode { w: 2400, h: 1080, hz: 120 };
        let (n, m) = pool(&[odd, w("a", Side::Right, false)], 1);
        assert_eq!(n, 2);
        assert_eq!(m.len(), 5);
    }

    #[test]
    fn modes_follow_want_order() {
        let mut a = w("a", Side::Right, false);
        a.mode = VirtualMode { w: 3840, h: 2160, hz: 60 };
        let want = [a, w("b", Side::Right, false)];
        assert_eq!(modes(&want), vec![VirtualMode { w: 3840, h: 2160, hz: 60 }, VirtualMode { w: 1920, h: 1080, hz: 60 }]);
    }

    #[test]
    fn no_answer_while_a_change_is_pending() {
        let e = Extend { state: Mutex::new(State::default()), wake: Condvar::new() };
        {
            let mut s = e.state.lock().unwrap();
            s.applied = Some(vec![]);
            s.assigned.insert("a".into(), Err("x".into()));
        }
        assert!(e.assigned("a").is_some());
        e.set(vec![w("a", Side::Right, false)]);
        assert!(e.assigned("a").is_none());
        assert!(e.busy());
    }
}
