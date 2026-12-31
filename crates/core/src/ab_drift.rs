//! Balanced A/B experiment scheduling and same-binary anchor drift checks
//! for cross-framework benchmarks (Refs #11, #64, #133).

use serde::{Deserialize, Serialize};

/// Execution target class. Desktop and hardware board results must not be
/// mixed in the same ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKind {
    Desktop,
    HardwareBoard,
}

/// Benchmark workload category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkloadKind {
    /// Local/incremental text or region update.
    Partial,
    /// Full-frame redraw.
    Full,
    /// Idle loop with no intentional damage.
    Idle,
}

/// A single scheduled benchmark run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ScheduleEntry {
    pub round: usize,
    pub config: String,
    pub workload: WorkloadKind,
    pub is_anchor: bool,
}

/// Generates a reproducible, balanced alternating schedule with same-binary
/// anchor runs inserted at the start of every round.
pub fn generate_balanced_schedule(
    configs: &[&str],
    anchor: &str,
    rounds: usize,
    workloads: &[WorkloadKind],
    seed: u64,
) -> Vec<ScheduleEntry> {
    if configs.is_empty() || rounds == 0 || workloads.is_empty() {
        return Vec::new();
    }

    let n = configs.len();
    let base_offset = (seed as usize) % n;
    let mut schedule = Vec::with_capacity(rounds * workloads.len() * (n + 1));

    for round in 0..rounds {
        for &workload in workloads {
            schedule.push(ScheduleEntry {
                round,
                config: anchor.to_string(),
                workload,
                is_anchor: true,
            });

            let shift = (base_offset + round) % n;
            let reverse = round % 2 == 1;
            for i in 0..n {
                let idx = if reverse {
                    (shift + (n - 1 - i)) % n
                } else {
                    (shift + i) % n
                };
                schedule.push(ScheduleEntry {
                    round,
                    config: configs[idx].to_string(),
                    workload,
                    is_anchor: false,
                });
            }
        }
    }

    schedule
}

/// Raw measurement record preserved verbatim from a benchmark run.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct RunSample {
    pub round: usize,
    pub config: String,
    pub target: TargetKind,
    pub workload: WorkloadKind,
    pub is_anchor: bool,
    pub cpu_ms: f64,
    /// Actual completed frames. `None` means the frame count was missing and
    /// per-frame CPU must not be extrapolated.
    pub completed_frames: Option<u64>,
    /// Separately reported dropped frames.
    pub dropped_frames: Option<u64>,
}

impl RunSample {
    /// Computes CPU milliseconds per completed frame, or `None` when
    /// `completed_frames` is missing or zero.
    pub fn cpu_per_completed_frame_ms(&self) -> Option<f64> {
        let frames = self.completed_frames?;
        if frames == 0 {
            return None;
        }
        Some(self.cpu_ms / frames as f64)
    }
}

/// Drift summary derived from same-binary anchor runs across rounds.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct DriftAssessment {
    pub anchor_config: String,
    pub workload: WorkloadKind,
    pub baseline_cpu_ms: f64,
    pub latest_cpu_ms: f64,
    /// Relative change `(latest_cpu_ms - baseline_cpu_ms) / baseline_cpu_ms`.
    pub drift_ratio: f64,
    pub drifted: bool,
}

/// Compares the earliest and latest same-binary anchor runs for `workload`.
/// Returns `None` if fewer than two anchor runs exist or baseline is zero.
pub fn detect_anchor_drift(
    samples: &[RunSample],
    workload: WorkloadKind,
    threshold: f64,
) -> Option<DriftAssessment> {
    let mut anchors: Vec<&RunSample> = samples
        .iter()
        .filter(|s| s.is_anchor && s.workload == workload)
        .collect();
    if anchors.len() < 2 {
        return None;
    }

    anchors.sort_by_key(|s| s.round);
    let baseline = anchors[0];
    let latest = anchors[anchors.len() - 1];
    if baseline.cpu_ms <= 0.0 {
        return None;
    }

    let drift_ratio = (latest.cpu_ms - baseline.cpu_ms) / baseline.cpu_ms;
    Some(DriftAssessment {
        anchor_config: baseline.config.clone(),
        workload,
        baseline_cpu_ms: baseline.cpu_ms,
        latest_cpu_ms: latest.cpu_ms,
        drift_ratio,
        drifted: drift_ratio.abs() >= threshold,
    })
}

/// Ranking entry scoped to a single [`TargetKind`] and [`WorkloadKind`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct RankedEntry {
    pub config: String,
    pub target: TargetKind,
    pub workload: WorkloadKind,
    pub completed_frames: Option<u64>,
    pub dropped_frames: Option<u64>,
    pub cpu_ms: f64,
    pub cpu_per_frame_ms: Option<f64>,
}

/// Ranks raw samples strictly within a single `target` and `workload`, so
/// desktop and hardware board results are never mixed. Samples with missing
/// frame counts keep `cpu_per_frame_ms == None` and sort after measured ones.
pub fn rank_by_target(
    samples: &[RunSample],
    target: TargetKind,
    workload: WorkloadKind,
) -> Vec<RankedEntry> {
    let mut entries: Vec<RankedEntry> = samples
        .iter()
        .filter(|s| s.target == target && s.workload == workload && !s.is_anchor)
        .map(|s| RankedEntry {
            config: s.config.clone(),
            target: s.target,
            workload: s.workload,
            completed_frames: s.completed_frames,
            dropped_frames: s.dropped_frames,
            cpu_ms: s.cpu_ms,
            cpu_per_frame_ms: s.cpu_per_completed_frame_ms(),
        })
        .collect();

    entries.sort_by(|a, b| match (a.cpu_per_frame_ms, b.cpu_per_frame_ms) {
        (Some(x), Some(y)) => x.total_cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.cpu_ms.total_cmp(&b.cpu_ms),
    });

    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balanced_schedule_is_reproducible_and_includes_anchors() {
        let configs = ["fw-a", "fw-b", "fw-c"];
        let workloads = [WorkloadKind::Partial, WorkloadKind::Full, WorkloadKind::Idle];

        let s1 = generate_balanced_schedule(&configs, "anchor-v0", 4, &workloads, 42);
        let s2 = generate_balanced_schedule(&configs, "anchor-v0", 4, &workloads, 42);
        assert_eq!(s1, s2);

        // 4 rounds * 3 workloads * (3 configs + 1 anchor) = 48 entries.
        assert_eq!(s1.len(), 48);
        assert_eq!(s1.iter().filter(|e| e.is_anchor).count(), 12);
    }

    #[test]
    fn anchor_detects_synthetic_throttling_drift() {
        // Synthetic per-round throttling: anchor CPU rises 10% per round.
        let samples = vec![
            RunSample {
                round: 0,
                config: "anchor-v0".into(),
                target: TargetKind::Desktop,
                workload: WorkloadKind::Full,
                is_anchor: true,
                cpu_ms: 100.0,
                completed_frames: Some(60),
                dropped_frames: Some(0),
            },
            RunSample {
                round: 1,
                config: "anchor-v0".into(),
                target: TargetKind::Desktop,
                workload: WorkloadKind::Full,
                is_anchor: true,
                cpu_ms: 110.0,
                completed_frames: Some(58),
                dropped_frames: Some(2),
            },
            RunSample {
                round: 2,
                config: "anchor-v0".into(),
                target: TargetKind::Desktop,
                workload: WorkloadKind::Full,
                is_anchor: true,
                cpu_ms: 121.0,
                completed_frames: Some(54),
                dropped_frames: Some(6),
            },
        ];

        let drift = detect_anchor_drift(&samples, WorkloadKind::Full, 0.05)
            .expect("should produce drift assessment");
        assert!(drift.drifted);
        assert!((drift.drift_ratio - 0.21).abs() < 1e-9);
    }

    #[test]
    fn missing_frames_do_not_extrapolate_cpu_per_frame() {
        let missing = RunSample {
            round: 0,
            config: "fw-a".into(),
            target: TargetKind::HardwareBoard,
            workload: WorkloadKind::Partial,
            is_anchor: false,
            cpu_ms: 50.0,
            completed_frames: None,
            dropped_frames: Some(1),
        };
        assert_eq!(missing.cpu_per_completed_frame_ms(), None);

        let zero = RunSample {
            completed_frames: Some(0),
            ..missing.clone()
        };
        assert_eq!(zero.cpu_per_completed_frame_ms(), None);
    }

    #[test]
    fn desktop_and_board_results_are_not_mixed_in_rankings() {
        let samples = vec![
            RunSample {
                round: 0,
                config: "desktop-fast".into(),
                target: TargetKind::Desktop,
                workload: WorkloadKind::Partial,
                is_anchor: false,
                cpu_ms: 10.0,
                completed_frames: Some(60),
                dropped_frames: Some(0),
            },
            RunSample {
                round: 0,
                config: "board-a".into(),
                target: TargetKind::HardwareBoard,
                workload: WorkloadKind::Partial,
                is_anchor: false,
                cpu_ms: 120.0,
                completed_frames: Some(30),
                dropped_frames: Some(2),
            },
            RunSample {
                round: 0,
                config: "board-missing".into(),
                target: TargetKind::HardwareBoard,
                workload: WorkloadKind::Partial,
                is_anchor: false,
                cpu_ms: 80.0,
                completed_frames: None,
                dropped_frames: Some(0),
            },
        ];

        let desktop_rank = rank_by_target(&samples, TargetKind::Desktop, WorkloadKind::Partial);
        assert_eq!(desktop_rank.len(), 1);
        assert_eq!(desktop_rank[0].config, "desktop-fast");

        let board_rank = rank_by_target(&samples, TargetKind::HardwareBoard, WorkloadKind::Partial);
        assert_eq!(board_rank.len(), 2);
        assert_eq!(board_rank[0].config, "board-a");
        assert_eq!(board_rank[0].cpu_per_frame_ms, Some(4.0));
        assert_eq!(board_rank[1].config, "board-missing");
        assert_eq!(board_rank[1].cpu_per_frame_ms, None);
    }
}
