//! Sample statistics shared by every benchmark group.
//!
//! Manual timing (no criterion): every measurement is a wall-clock sample in
//! milliseconds taken with `std::time::Instant` around a real harness
//! operation. `Stat` reports the distribution the way the performance doc
//! consumes it: n, mean, median, p95 (nearest-rank), min, max.

use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Stat {
    pub n: usize,
    pub mean_ms: f64,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
}

/// p95 by the nearest-rank method on the ascending-sorted samples.
fn p95(sorted: &[f64]) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = ((sorted.len() as f64) * 0.95).ceil() as usize;
    let index = rank.clamp(1, sorted.len()) - 1;
    sorted[index]
}

impl Stat {
    /// `None` when there are no samples (a skipped benchmark stays absent
    /// from the JSON instead of reporting a fabricated zero).
    pub fn from_samples(samples: &[f64]) -> Option<Stat> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.partial_cmp(b).expect("sample times are finite"));
        let n = sorted.len();
        let mean = sorted.iter().sum::<f64>() / n as f64;
        let median = if n % 2 == 1 {
            sorted[n / 2]
        } else {
            (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
        };
        Some(Stat {
            n,
            mean_ms: mean,
            median_ms: median,
            p95_ms: p95(&sorted),
            min_ms: sorted[0],
            max_ms: sorted[n - 1],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_summarizes_odd_and_even_sample_counts() {
        let odd = Stat::from_samples(&[5.0, 1.0, 3.0]).unwrap();
        assert_eq!(odd.n, 3);
        assert_eq!(odd.mean_ms, 3.0);
        assert_eq!(odd.median_ms, 3.0);
        assert_eq!(odd.min_ms, 1.0);
        assert_eq!(odd.max_ms, 5.0);
        assert_eq!(odd.p95_ms, 5.0);

        let even = Stat::from_samples(&[4.0, 2.0, 6.0, 8.0]).unwrap();
        assert_eq!(even.median_ms, 5.0);
        // Nearest rank of 4 samples: ceil(0.95 * 4) = 4 → max.
        assert_eq!(even.p95_ms, 8.0);
    }

    #[test]
    fn p95_nearest_rank_matches_the_definition() {
        let nine: Vec<f64> = (1..=9).map(f64::from).collect();
        assert_eq!(p95(&nine), 9.0);
        let twenty: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(p95(&twenty), 19.0);
    }

    #[test]
    fn empty_samples_yield_no_stat() {
        assert!(Stat::from_samples(&[]).is_none());
    }
}
