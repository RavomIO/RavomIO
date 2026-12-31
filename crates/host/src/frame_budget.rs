//! Per-scene, per-run frame time budget calibration.
//!
//! Computes P95 within each valid run first, then reports the typical (median)
//! and worst (max) per-run P95 across runs so a single slow run is not diluted
//! by pooling all samples together. Invalid runs (e.g. occluded window) are
//! preserved with their reason.

/// Quantile algorithm used to summarize frame time samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantileMethod {
    /// Nearest-rank quantile: index `ceil(p / 100 * n) - 1` on sorted samples.
    NearestRank,
}

impl QuantileMethod {
    /// Canonical string identifier for reports and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NearestRank => "nearest_rank",
        }
    }
}

/// Validity status of a single benchmark run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunValidity {
    Valid,
    Invalid { reason: String },
}

/// Raw frame duration samples captured in a single run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameRun {
    pub run_id: u32,
    pub samples_us: Vec<u64>,
    pub validity: RunValidity,
}

impl FrameRun {
    /// Creates a valid run with the given microsecond frame samples.
    pub fn valid(run_id: u32, samples_us: Vec<u64>) -> Self {
        Self {
            run_id,
            samples_us,
            validity: RunValidity::Valid,
        }
    }

    /// Creates an invalid run preserving both its samples and the reason it was excluded.
    pub fn invalid(run_id: u32, samples_us: Vec<u64>, reason: impl Into<String>) -> Self {
        Self {
            run_id,
            samples_us,
            validity: RunValidity::Invalid {
                reason: reason.into(),
            },
        }
    }
}

/// Per-run summary preserved in [`CalibrationReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub run_id: u32,
    pub sample_count: usize,
    pub p95_us: Option<u64>,
    pub validity: RunValidity,
}

/// Configuration for calibrating a scene's frame time budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalibrationConfig {
    pub min_valid_runs: usize,
    pub min_samples_per_run: usize,
    pub safety_margin_pct: u32,
    /// Existing approved budget, if any. Calibration never raises this automatically.
    pub approved_budget_us: Option<u64>,
    /// Shared CI wall-clock timing is non-blocking by default.
    pub ci_wall_clock_blocking: bool,
    pub quantile_method: QuantileMethod,
}

impl Default for CalibrationConfig {
    fn default() -> Self {
        Self {
            min_valid_runs: 3,
            min_samples_per_run: 20,
            safety_margin_pct: 20,
            approved_budget_us: None,
            ci_wall_clock_blocking: false,
            quantile_method: QuantileMethod::NearestRank,
        }
    }
}

/// Calibration output for a single scene.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalibrationReport {
    pub scene: String,
    pub quantile_method: QuantileMethod,
    pub runs: Vec<RunSummary>,
    /// Median of per-run P95 values across valid runs.
    pub typical_p95_us: Option<u64>,
    /// Worst (maximum) per-run P95 value across valid runs.
    pub worst_p95_us: Option<u64>,
    /// P95 computed over all valid samples pooled together, for comparison.
    pub pooled_p95_us: Option<u64>,
    /// Suggested threshold derived from `worst_p95_us` + `safety_margin_pct`.
    /// Never exceeds `approved_budget_us` automatically.
    pub suggested_threshold_us: Option<u64>,
    /// Existing approved budget preserved verbatim.
    pub approved_budget_us: Option<u64>,
    pub exceeds_approved_budget: bool,
    pub ci_wall_clock_blocking: bool,
    pub warnings: Vec<String>,
}

/// Computes the nearest-rank percentile (`0..=100`) of `samples`.
pub fn percentile_nearest_rank(samples: &[u64], pct: u32) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let pct = pct.min(100) as usize;
    let rank = (pct * sorted.len()).div_ceil(100);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[idx])
}

/// Calibrates a frame time budget for `scene` from per-run samples.
pub fn calibrate_scene(
    scene: impl Into<String>,
    runs: &[FrameRun],
    config: &CalibrationConfig,
) -> CalibrationReport {
    let scene = scene.into();
    let mut run_summaries = Vec::with_capacity(runs.len());
    let mut valid_p95s = Vec::new();
    let mut pooled_valid_samples = Vec::new();
    let mut warnings = Vec::new();

    for run in runs {
        let p95_us = percentile_nearest_rank(&run.samples_us, 95);
        match &run.validity {
            RunValidity::Valid => {
                if run.samples_us.len() < config.min_samples_per_run {
                    warnings.push(format!(
                        "insufficient samples in run {}: got {}, need >= {}",
                        run.run_id,
                        run.samples_us.len(),
                        config.min_samples_per_run
                    ));
                }
                if let Some(p95) = p95_us {
                    valid_p95s.push(p95);
                    pooled_valid_samples.extend_from_slice(&run.samples_us);
                }
            }
            RunValidity::Invalid { reason } => {
                warnings.push(format!(
                    "excluded invalid run {} ({} samples): {}",
                    run.run_id,
                    run.samples_us.len(),
                    reason
                ));
            }
        }
        run_summaries.push(RunSummary {
            run_id: run.run_id,
            sample_count: run.samples_us.len(),
            p95_us,
            validity: run.validity.clone(),
        });
    }

    if valid_p95s.len() < config.min_valid_runs {
        warnings.push(format!(
            "insufficient valid runs: got {}, need >= {}",
            valid_p95s.len(),
            config.min_valid_runs
        ));
    }

    let typical_p95_us = if valid_p95s.is_empty() {
        None
    } else {
        let mut sorted = valid_p95s.clone();
        sorted.sort_unstable();
        let mid = (sorted.len() - 1) / 2;
        Some(sorted[mid])
    };

    let worst_p95_us = valid_p95s.iter().copied().max();
    let pooled_p95_us = percentile_nearest_rank(&pooled_valid_samples, 95);

    let raw_suggested = worst_p95_us.map(|w| {
        let margin = (u128::from(w) * u128::from(config.safety_margin_pct)).div_ceil(100);
        w.saturating_add(margin as u64)
    });

    let (suggested_threshold_us, exceeds_approved_budget) =
        match (raw_suggested, config.approved_budget_us) {
            (Some(suggested), Some(approved)) if suggested > approved => {
                warnings.push(format!(
                    "suggested threshold {suggested}us exceeds approved budget {approved}us; auto-raising approved budget is forbidden"
                ));
                (Some(approved), true)
            }
            (suggested, _) => (suggested, false),
        };

    CalibrationReport {
        scene,
        quantile_method: config.quantile_method,
        runs: run_summaries,
        typical_p95_us,
        worst_p95_us,
        pooled_p95_us,
        suggested_threshold_us,
        approved_budget_us: config.approved_budget_us,
        exceeds_approved_budget,
        ci_wall_clock_blocking: config.ci_wall_clock_blocking,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_run_differs_from_pooled_samples() {
        // 4 normal runs at 1000us, 1 slow run at 5000us (20 samples each).
        let runs = vec![
            FrameRun::valid(1, vec![1000; 20]),
            FrameRun::valid(2, vec![1000; 20]),
            FrameRun::valid(3, vec![1000; 20]),
            FrameRun::valid(4, vec![1000; 20]),
            FrameRun::valid(5, vec![5000; 20]),
        ];
        let report = calibrate_scene("scroll_list", &runs, &CalibrationConfig::default());

        assert_eq!(report.typical_p95_us, Some(1000));
        assert_eq!(report.worst_p95_us, Some(5000));
        // Pooled P95 across 100 samples (80x1000, 20x5000) is 5000,
        // wait: let's add enough normal runs so pooled P95 is 1000 while worst run P95 is 5000.
        let mut many_runs = (1..=20)
            .map(|id| FrameRun::valid(id, vec![1000; 20]))
            .collect::<Vec<_>>();
        many_runs.push(FrameRun::valid(21, vec![5000; 20]));

        let many_report = calibrate_scene("scroll_list", &many_runs, &CalibrationConfig::default());
        assert_eq!(many_report.typical_p95_us, Some(1000));
        assert_eq!(many_report.worst_p95_us, Some(5000));
        assert_eq!(many_report.pooled_p95_us, Some(1000));
        assert_ne!(many_report.worst_p95_us, many_report.pooled_p95_us);
        assert_eq!(report.quantile_method.as_str(), "nearest_rank");
        assert!(!report.ci_wall_clock_blocking);
    }

    #[test]
    fn preserves_invalid_runs_warns_on_insufficient_samples_and_forbids_auto_raise() {
        let runs = vec![
            FrameRun::valid(1, vec![2000; 5]),
            FrameRun::invalid(2, vec![99_000; 20], "window occluded"),
        ];
        let config = CalibrationConfig {
            min_valid_runs: 3,
            min_samples_per_run: 20,
            safety_margin_pct: 20,
            approved_budget_us: Some(2200),
            ci_wall_clock_blocking: false,
            quantile_method: QuantileMethod::NearestRank,
        };

        let report = calibrate_scene("dashboard", &runs, &config);
        assert_eq!(report.runs.len(), 2);
        assert_eq!(
            report.runs[1].validity,
            RunValidity::Invalid {
                reason: "window occluded".to_string()
            }
        );
        assert_eq!(report.worst_p95_us, Some(2000));
        assert_eq!(report.approved_budget_us, Some(2200));
        assert_eq!(report.suggested_threshold_us, Some(2200));
        assert!(report.exceeds_approved_budget);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("insufficient samples"))
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("insufficient valid runs"))
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("window occluded"))
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("auto-raising approved budget is forbidden"))
        );
    }
}
