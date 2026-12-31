//! Deterministic cross-version animation performance regression gate.
//!
//! Host-only module: does not add heap allocations or host dependencies to the
//! `#![no_std]` MCU rendering hot path in `ravomio-ui`.
//!
//! Host wall-clock timing (`host_wall_us`) is recorded for trend visibility only
//! and never fails the regression gate. On-target measurements (`hardware_frame_us`)
//! are tracked separately from simulated results.

use std::fmt;

use ravomio_ui::IRect;

/// Origin of a recorded regression metric snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricSource {
    /// Deterministic host simulator replay.
    Simulated,
    /// Measured directly on physical target hardware.
    Hardware,
}

impl fmt::Display for MetricSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Simulated => write!(f, "simulated"),
            Self::Hardware => write!(f, "hardware"),
        }
    }
}

/// Fixed, replayable animation scenarios covered by the regression gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScenarioKind {
    /// Repeated directional input with mid-flight reversal.
    KeyReverse,
    /// Sequential list scroll trajectory.
    ListScroll,
    /// Full page transition trajectory.
    PageSwitch,
    /// Steady idle period (expected zero writes after settle).
    Idle,
}

impl ScenarioKind {
    /// Canonical list of all replayable scenarios.
    pub const ALL: [Self; 4] = [
        Self::KeyReverse,
        Self::ListScroll,
        Self::PageSwitch,
        Self::Idle,
    ];

    /// Stable identifier used in reports and baseline records.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::KeyReverse => "key_reverse",
            Self::ListScroll => "list_scroll",
            Self::PageSwitch => "page_switch",
            Self::Idle => "idle",
        }
    }
}

impl fmt::Display for ScenarioKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deterministic version and target configuration attached to every baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineConfig {
    /// Baseline schema version.
    pub schema_version: &'static str,
    /// RavomIO version / git revision tag.
    pub ravomio_version: String,
    /// Named configuration profile (e.g. `host-sim-rgb565-240x240`).
    pub profile: String,
    /// Virtual or physical panel width in pixels.
    pub width: i32,
    /// Virtual or physical panel height in pixels.
    pub height: i32,
    /// Distinguishes host simulation from real hardware measurements.
    pub source: MetricSource,
}

/// Metrics collected across a single replayable scenario run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioMetrics {
    pub scenario: ScenarioKind,
    /// Total dirty pixels written across all frames.
    pub dirty_pixels: u64,
    /// Total display flush windows/rectangles submitted.
    pub flush_windows: u64,
    /// Number of frames that wrote pixels/windows despite having no state change.
    pub empty_frame_writes: u64,
    /// Optional firmware `.text` size in bytes (build/hardware artifact).
    pub firmware_text_bytes: Option<u64>,
    /// Optional firmware RAM (`.data` + `.bss`) size in bytes.
    pub firmware_ram_bytes: Option<u64>,
    /// Host wall-clock duration in microseconds (trend-only; never gates CI).
    pub host_wall_us: Option<u64>,
    /// On-target hardware frame time in microseconds (tracked separately).
    pub hardware_frame_us: Option<u64>,
}

/// Versioned snapshot of all scenarios under a single configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegressionBaseline {
    pub config: BaselineConfig,
    pub scenarios: Vec<ScenarioMetrics>,
}

/// A single deterministic regression violation detected against a baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegressionDiff {
    pub scenario: ScenarioKind,
    pub metric: &'static str,
    pub baseline: u64,
    pub current: u64,
}

impl RegressionDiff {
    /// Signed delta (`current - baseline`).
    #[inline]
    pub const fn delta(&self) -> i128 {
        self.current as i128 - self.baseline as i128
    }
}

/// Outcome of comparing a current run against a stored [`RegressionBaseline`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegressionReport {
    pub config_mismatch: Option<String>,
    pub diffs: Vec<RegressionDiff>,
    pub trend_notes: Vec<String>,
}

impl RegressionReport {
    /// Returns `true` when configuration matches and no deterministic metric regressed.
    #[inline]
    pub fn passed(&self) -> bool {
        self.config_mismatch.is_none() && self.diffs.is_empty()
    }

    /// Formats a concise human-readable report with diff details and baseline update guidance.
    pub fn format_report(&self) -> String {
        let mut out = String::new();
        if let Some(msg) = &self.config_mismatch {
            out.push_str(&format!("FAIL: baseline config mismatch: {msg}\n"));
        }
        for d in &self.diffs {
            out.push_str(&format!(
                "FAIL: [{}] {} regressed: baseline={}, current={} (delta={:+})\n",
                d.scenario,
                d.metric,
                d.baseline,
                d.current,
                d.delta()
            ));
        }
        for note in &self.trend_notes {
            out.push_str(&format!("TREND (non-gating): {note}\n"));
        }
        if self.passed() {
            out.push_str("PASS: no deterministic animation regressions detected.\n");
        } else {
            out.push_str(
                "To update the baseline intentionally: re-run the replay command after \
                 verifying pixel equivalence and commit the new baseline with updated \
                 ravomio_version and profile metadata.\n",
            );
        }
        out
    }
}

/// Compares `current` against `baseline` on deterministic metrics only.
///
/// `host_wall_us` is reported in `trend_notes` and never causes a failure.
pub fn compare_against_baseline(
    baseline: &RegressionBaseline,
    current: &RegressionBaseline,
) -> RegressionReport {
    let mut report = RegressionReport {
        config_mismatch: None,
        diffs: Vec::new(),
        trend_notes: Vec::new(),
    };

    if baseline.config.profile != current.config.profile
        || baseline.config.source != current.config.source
        || baseline.config.width != current.config.width
        || baseline.config.height != current.config.height
    {
        report.config_mismatch = Some(format!(
            "baseline=({}, {}, {}x{}) vs current=({}, {}, {}x{})",
            baseline.config.profile,
            baseline.config.source,
            baseline.config.width,
            baseline.config.height,
            current.config.profile,
            current.config.source,
            current.config.width,
            current.config.height,
        ));
        return report;
    }

    for base in &baseline.scenarios {
        let Some(cur) = current
            .scenarios
            .iter()
            .find(|s| s.scenario == base.scenario)
        else {
            report.diffs.push(RegressionDiff {
                scenario: base.scenario,
                metric: "missing_scenario",
                baseline: 1,
                current: 0,
            });
            continue;
        };

        check_u64(&mut report.diffs, base.scenario, "dirty_pixels", base.dirty_pixels, cur.dirty_pixels);
        check_u64(&mut report.diffs, base.scenario, "flush_windows", base.flush_windows, cur.flush_windows);
        check_u64(
            &mut report.diffs,
            base.scenario,
            "empty_frame_writes",
            base.empty_frame_writes,
            cur.empty_frame_writes,
        );

        if let (Some(b), Some(c)) = (base.firmware_text_bytes, cur.firmware_text_bytes) {
            check_u64(&mut report.diffs, base.scenario, "firmware_text_bytes", b, c);
        }
        if let (Some(b), Some(c)) = (base.firmware_ram_bytes, cur.firmware_ram_bytes) {
            check_u64(&mut report.diffs, base.scenario, "firmware_ram_bytes", b, c);
        }

        if let (Some(b), Some(c)) = (base.host_wall_us, cur.host_wall_us)
            && c != b
        {
            report.trend_notes.push(format!(
                "[{}] host_wall_us: baseline={}us, current={}us (delta={:+}us)",
                base.scenario,
                b,
                c,
                c as i128 - b as i128
            ));
        }
    }

    report
}

fn check_u64(
    diffs: &mut Vec<RegressionDiff>,
    scenario: ScenarioKind,
    metric: &'static str,
    baseline: u64,
    current: u64,
) {
    if current > baseline {
        diffs.push(RegressionDiff {
            scenario,
            metric,
            baseline,
            current,
        });
    }
}

/// A single scripted frame in a deterministic replay trajectory.
#[derive(Debug, Clone)]
pub struct ScriptedFrame {
    pub has_state_change: bool,
    pub dirty_rects: Vec<IRect>,
}

/// Replays a scripted trajectory and aggregates deterministic display metrics.
pub fn replay_trajectory(scenario: ScenarioKind, frames: &[ScriptedFrame]) -> ScenarioMetrics {
    let mut dirty_pixels = 0u64;
    let mut flush_windows = 0u64;
    let mut empty_frame_writes = 0u64;

    for frame in frames {
        let mut frame_wrote = false;
        for rect in &frame.dirty_rects {
            let w = rect.x1.saturating_sub(rect.x0).max(0) as u64;
            let h = rect.y1.saturating_sub(rect.y0).max(0) as u64;
            let area = w.saturating_mul(h);
            if area > 0 {
                dirty_pixels = dirty_pixels.saturating_add(area);
                flush_windows = flush_windows.saturating_add(1);
                frame_wrote = true;
            }
        }
        if !frame.has_state_change && frame_wrote {
            empty_frame_writes = empty_frame_writes.saturating_add(1);
        }
    }

    ScenarioMetrics {
        scenario,
        dirty_pixels,
        flush_windows,
        empty_frame_writes,
        firmware_text_bytes: None,
        firmware_ram_bytes: None,
        host_wall_us: None,
        hardware_frame_us: None,
    }
}

/// Builds the fixed, deterministic 4-scenario replay suite for a panel size.
pub fn default_replay_suite(ravomio_version: &str, width: i32, height: i32) -> RegressionBaseline {
    let key_reverse = vec![
        ScriptedFrame {
            has_state_change: true,
            dirty_rects: vec![IRect::new(10, 20, 80, 24)],
        },
        ScriptedFrame {
            has_state_change: true,
            dirty_rects: vec![IRect::new(14, 20, 80, 24)],
        },
        ScriptedFrame {
            has_state_change: false,
            dirty_rects: vec![],
        },
    ];
    let list_scroll = vec![
        ScriptedFrame {
            has_state_change: true,
            dirty_rects: vec![IRect::new(0, 40, width, 32)],
        },
        ScriptedFrame {
            has_state_change: true,
            dirty_rects: vec![IRect::new(0, 72, width, 32)],
        },
    ];
    let page_switch = vec![ScriptedFrame {
        has_state_change: true,
        dirty_rects: vec![IRect::new(0, 0, width, height)],
    }];
    let idle = vec![
        ScriptedFrame {
            has_state_change: false,
            dirty_rects: vec![],
        },
        ScriptedFrame {
            has_state_change: false,
            dirty_rects: vec![],
        },
    ];

    RegressionBaseline {
        config: BaselineConfig {
            schema_version: "1.0",
            ravomio_version: ravomio_version.to_string(),
            profile: format!("host-sim-rgb565-{width}x{height}"),
            width,
            height,
            source: MetricSource::Simulated,
        },
        scenarios: vec![
            replay_trajectory(ScenarioKind::KeyReverse, &key_reverse),
            replay_trajectory(ScenarioKind::ListScroll, &list_scroll),
            replay_trajectory(ScenarioKind::PageSwitch, &page_switch),
            replay_trajectory(ScenarioKind::Idle, &idle),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_suite_is_deterministic() {
        let a = default_replay_suite("0.1.0", 240, 240);
        let b = default_replay_suite("0.1.0", 240, 240);
        assert_eq!(a, b);
        assert_eq!(a.scenarios.len(), ScenarioKind::ALL.len());
        let idle = a
            .scenarios
            .iter()
            .find(|s| s.scenario == ScenarioKind::Idle)
            .unwrap();
        assert_eq!(idle.dirty_pixels, 0);
        assert_eq!(idle.flush_windows, 0);
        assert_eq!(idle.empty_frame_writes, 0);
    }

    #[test]
    fn gate_passes_on_matching_baseline() {
        let baseline = default_replay_suite("0.1.0", 240, 240);
        let current = default_replay_suite("0.1.1", 240, 240);
        let report = compare_against_baseline(&baseline, &current);
        assert!(report.passed(), "{}", report.format_report());
    }

    #[test]
    fn gate_fails_on_redundant_refresh_with_diff_and_update_guidance() {
        let baseline = default_replay_suite("0.1.0", 240, 240);
        let mut regressed = default_replay_suite("0.1.1", 240, 240);

        // Intentionally inject a redundant idle-frame refresh.
        let idle = regressed
            .scenarios
            .iter_mut()
            .find(|s| s.scenario == ScenarioKind::Idle)
            .unwrap();
        let injected = replay_trajectory(
            ScenarioKind::Idle,
            &[ScriptedFrame {
                has_state_change: false,
                dirty_rects: vec![IRect::new(0, 0, 20, 10)],
            }],
        );
        idle.dirty_pixels = injected.dirty_pixels;
        idle.flush_windows = injected.flush_windows;
        idle.empty_frame_writes = injected.empty_frame_writes;

        let report = compare_against_baseline(&baseline, &regressed);
        assert!(!report.passed());
        assert_eq!(report.diffs.len(), 3);
        let text = report.format_report();
        assert!(text.contains("[idle] dirty_pixels regressed"));
        assert!(text.contains("[idle] flush_windows regressed"));
        assert!(text.contains("[idle] empty_frame_writes regressed"));
        assert!(text.contains("To update the baseline intentionally"));
    }

    #[test]
    fn host_wall_clock_is_trend_only() {
        let mut baseline = default_replay_suite("0.1.0", 240, 240);
        let mut current = default_replay_suite("0.1.1", 240, 240);
        baseline.scenarios[0].host_wall_us = Some(100);
        current.scenarios[0].host_wall_us = Some(500);

        let report = compare_against_baseline(&baseline, &current);
        assert!(report.passed(), "{}", report.format_report());
        assert_eq!(report.trend_notes.len(), 1);
        assert!(report.trend_notes[0].contains("host_wall_us"));
    }

    #[test]
    fn gate_rejects_simulated_vs_hardware_mismatch() {
        let baseline = default_replay_suite("0.1.0", 240, 240);
        let mut current = default_replay_suite("0.1.0", 240, 240);
        current.config.source = MetricSource::Hardware;

        let report = compare_against_baseline(&baseline, &current);
        assert!(!report.passed());
        assert!(report.config_mismatch.is_some());
    }
}
