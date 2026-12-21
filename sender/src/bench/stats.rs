//! Small, separately tested math: percentiles, CPU time deltas, scaling cost.

use serde::Serialize;

/// Nearest-rank percentile of an ascending slice (p in 0..=100).
pub fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    Some(sorted[rank.clamp(1, sorted.len()) - 1])
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Summary {
    pub n: usize,
    pub min: f64,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

pub fn summarize(mut v: Vec<f64>) -> Option<Summary> {
    v.retain(|x| x.is_finite());
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    Some(Summary {
        n: v.len(),
        min: v[0],
        mean: v.iter().sum::<f64>() / v.len() as f64,
        p50: percentile(&v, 50.0)?,
        p95: percentile(&v, 95.0)?,
        p99: percentile(&v, 99.0)?,
        max: v[v.len() - 1],
    })
}

/// Windows FILETIME halves to 100 ns ticks.
pub fn filetime(lo: u32, hi: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

/// Whole-machine busy % from GetSystemTimes deltas (kernel time includes idle time).
pub fn system_busy_pct(idle_d: u64, kernel_d: u64, user_d: u64) -> f64 {
    let total = kernel_d + user_d;
    if total == 0 {
        return 0.0;
    }
    (total.saturating_sub(idle_d)) as f64 * 100.0 / total as f64
}

/// Process CPU time delta (100 ns ticks) over a wall interval, as
/// (% of the whole machine, % of one logical core).
pub fn process_cpu_pct(cpu_ticks: u64, wall_s: f64, ncpu: usize) -> (f64, f64) {
    if wall_s <= 0.0 {
        return (0.0, 0.0);
    }
    let core = cpu_ticks as f64 / 1e7 / wall_s * 100.0;
    (core / ncpu.max(1) as f64, core)
}

/// How a cost grows with the number of streams. `costs[k]` is the cost at k+1 streams.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Scaling {
    /// costs[k] - costs[k-1] for k >= 1 (one entry per added stream).
    pub marginal: Vec<f64>,
    /// (cost(n) - cost(1)) / (n - 1): average cost of each stream after the first.
    pub per_extra_stream: Option<f64>,
    /// cost(n) / (n * cost(1)): 1.0 = no sharing, below 1 = streams share work.
    pub vs_independent: Option<f64>,
}

pub fn scaling(costs: &[f64]) -> Scaling {
    let marginal = costs.windows(2).map(|w| w[1] - w[0]).collect();
    let n = costs.len();
    let per_extra_stream = (n >= 2).then(|| (costs[n - 1] - costs[0]) / (n - 1) as f64);
    let vs_independent = (n >= 2 && costs[0] > 0.0).then(|| costs[n - 1] / (n as f64 * costs[0]));
    Scaling { marginal, per_extra_stream, vs_independent }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_percentiles() {
        let v: Vec<f64> = (1..=100).map(|x| x as f64).collect();
        assert_eq!(percentile(&v, 50.0), Some(50.0));
        assert_eq!(percentile(&v, 95.0), Some(95.0));
        assert_eq!(percentile(&v, 99.0), Some(99.0));
        assert_eq!(percentile(&v, 100.0), Some(100.0));
        assert_eq!(percentile(&v, 0.0), Some(1.0));
        assert_eq!(percentile(&[7.0], 99.0), Some(7.0));
        assert_eq!(percentile(&[], 50.0), None);
        let s = summarize(vec![3.0, 1.0, 2.0, f64::NAN, 4.0]).unwrap();
        assert_eq!((s.n, s.min, s.max, s.mean, s.p50), (4, 1.0, 4.0, 2.5, 2.0));
        assert!(summarize(vec![]).is_none());
    }

    #[test]
    fn cpu_delta_math() {
        assert_eq!(filetime(0x10, 0x1), (1u64 << 32) + 16);
        // 1 s wall on a 4-CPU machine: kernel (incl. idle) 2 s, user 2 s, idle 3 s -> 25 % busy.
        assert!((system_busy_pct(30_000_000, 20_000_000, 20_000_000) - 25.0).abs() < 1e-9);
        assert_eq!(system_busy_pct(0, 0, 0), 0.0);
        // 0.5 s of CPU in 1 s on 8 CPUs = 50 % of a core = 6.25 % of the machine.
        let (m, c) = process_cpu_pct(5_000_000, 1.0, 8);
        assert!((c - 50.0).abs() < 1e-9 && (m - 6.25).abs() < 1e-9);
        // Two busy cores over 2 s.
        let (m, c) = process_cpu_pct(40_000_000, 2.0, 16);
        assert!((c - 200.0).abs() < 1e-9 && (m - 12.5).abs() < 1e-9);
        assert_eq!(process_cpu_pct(1, 0.0, 4), (0.0, 0.0));
    }

    #[test]
    fn scaling_math() {
        let s = scaling(&[10.0, 14.0, 20.0]);
        assert_eq!(s.marginal, vec![4.0, 6.0]);
        assert_eq!(s.per_extra_stream, Some(5.0));
        assert!((s.vs_independent.unwrap() - 20.0 / 30.0).abs() < 1e-12);
        let one = scaling(&[10.0]);
        assert!(one.marginal.is_empty() && one.per_extra_stream.is_none() && one.vs_independent.is_none());
    }
}
