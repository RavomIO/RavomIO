//! Cold-start and wake-up phase timing breakdown for framework initialization
//! through the first valid frame (separate from build-to-UART timing in #12).
//!
//! Tracks five ordered phases:
//! 1. [`StartupPhase::Reset`]
//! 2. [`StartupPhase::AssetPrep`]
//! 3. [`StartupPhase::PanelInit`]
//! 4. [`StartupPhase::FirstFrameDraw`]
//! 5. [`StartupPhase::BacklightOn`]
//!
//! Host-simulated timings and board-side measurements are explicitly labeled
//! via [`MeasureSource`]. On boards without an optical sensor
//! ([`MeasureSource::BoardNoOptics`]), only `first_frame_submit_us` is reported
//! as the end-to-end latency.

use std::fmt;

/// Boot category tracked separately in startup summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BootKind {
    ColdBoot,
    WakeFromSleep,
}

impl BootKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ColdBoot => "cold_boot",
            Self::WakeFromSleep => "wake_from_sleep",
        }
    }
}

/// Origin of the timing measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeasureSource {
    /// Simulated monotonic timeline on the host.
    HostSimulated,
    /// Board-side timestamps without an optical sensor; reports first-frame submit only.
    BoardNoOptics,
    /// Board-side timestamps with an optical sensor confirming the first valid frame.
    BoardWithOptics,
}

impl MeasureSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostSimulated => "host_simulated",
            Self::BoardNoOptics => "board_no_optics",
            Self::BoardWithOptics => "board_with_optics",
        }
    }
}

/// Canonical startup phases from reset to backlight on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StartupPhase {
    Reset,
    AssetPrep,
    PanelInit,
    FirstFrameDraw,
    BacklightOn,
}

impl StartupPhase {
    /// Expected chronological order for cold boot and wake-up.
    pub const ALL: [Self; 5] = [
        Self::Reset,
        Self::AssetPrep,
        Self::PanelInit,
        Self::FirstFrameDraw,
        Self::BacklightOn,
    ];

    pub const fn order(self) -> usize {
        match self {
            Self::Reset => 0,
            Self::AssetPrep => 1,
            Self::PanelInit => 2,
            Self::FirstFrameDraw => 3,
            Self::BacklightOn => 4,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reset => "reset",
            Self::AssetPrep => "asset_prep",
            Self::PanelInit => "panel_init",
            Self::FirstFrameDraw => "first_frame_draw",
            Self::BacklightOn => "backlight_on",
        }
    }
}

/// A single measured phase interval in monotonic microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhaseEvent {
    pub phase: StartupPhase,
    pub start_us: u64,
    pub end_us: u64,
}

impl PhaseEvent {
    pub const fn new(phase: StartupPhase, start_us: u64, end_us: u64) -> Self {
        Self {
            phase,
            start_us,
            end_us,
        }
    }

    /// Returns the duration in microseconds, or `None` if `end_us < start_us`.
    pub const fn duration_us(self) -> Option<u64> {
        self.end_us.checked_sub(self.start_us)
    }
}

/// Anomalies detected when verifying a [`StartupTrace`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupAnomaly {
    MissingPhase(StartupPhase),
    InvertedInterval {
        phase: StartupPhase,
        start_us: u64,
        end_us: u64,
    },
    OutOfOrder {
        prev: StartupPhase,
        next: StartupPhase,
        prev_start_us: u64,
        next_start_us: u64,
    },
    Overlap {
        first: StartupPhase,
        second: StartupPhase,
        overlap_us: u64,
    },
}

/// Recorded startup events for a single cold boot or wake-up cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupTrace {
    pub kind: BootKind,
    pub source: MeasureSource,
    pub events: Vec<PhaseEvent>,
    /// Timestamp (us) when the first frame was submitted to the display driver.
    pub first_frame_submit_us: Option<u64>,
}

impl StartupTrace {
    pub fn new(kind: BootKind, source: MeasureSource) -> Self {
        Self {
            kind,
            source,
            events: Vec::new(),
            first_frame_submit_us: None,
        }
    }

    pub fn record(&mut self, phase: StartupPhase, start_us: u64, end_us: u64) {
        self.events.push(PhaseEvent::new(phase, start_us, end_us));
    }

    pub fn set_first_frame_submit_us(&mut self, ts_us: u64) {
        self.first_frame_submit_us = Some(ts_us);
    }

    /// Verifies phase ordering, overlaps, missing phases, and computes summary metrics.
    pub fn analyze(&self) -> StartupReport {
        let mut anomalies = Vec::new();
        let mut phase_durations_us = [None; 5];

        // Check inverted intervals and collect per-phase durations.
        for ev in &self.events {
            match ev.duration_us() {
                Some(dur) => {
                    let slot = &mut phase_durations_us[ev.phase.order()];
                    *slot = Some(slot.unwrap_or(0) + dur);
                }
                None => anomalies.push(StartupAnomaly::InvertedInterval {
                    phase: ev.phase,
                    start_us: ev.start_us,
                    end_us: ev.end_us,
                }),
            }
        }

        // Check missing phases.
        for phase in StartupPhase::ALL {
            if phase_durations_us[phase.order()].is_none()
                && !self.events.iter().any(|e| e.phase == phase)
            {
                anomalies.push(StartupAnomaly::MissingPhase(phase));
            }
        }

        // Check chronological ordering of recorded events.
        for pair in self.events.windows(2) {
            let prev = pair[0];
            let next = pair[1];
            if next.start_us < prev.start_us || next.phase.order() < prev.phase.order() {
                anomalies.push(StartupAnomaly::OutOfOrder {
                    prev: prev.phase,
                    next: next.phase,
                    prev_start_us: prev.start_us,
                    next_start_us: next.start_us,
                });
            }
        }

        // Check pairwise interval overlaps.
        for i in 0..self.events.len() {
            let a = self.events[i];
            if a.end_us < a.start_us {
                continue;
            }
            for b in &self.events[(i + 1)..] {
                if b.end_us < b.start_us {
                    continue;
                }
                let start = a.start_us.max(b.start_us);
                let end = a.end_us.min(b.end_us);
                if end > start {
                    anomalies.push(StartupAnomaly::Overlap {
                        first: a.phase,
                        second: b.phase,
                        overlap_us: end - start,
                    });
                }
            }
        }

        let total_span_us = self
            .events
            .iter()
            .filter(|e| e.end_us >= e.start_us)
            .map(|e| e.start_us)
            .min()
            .and_then(|min_start| {
                self.events
                    .iter()
                    .filter(|e| e.end_us >= e.start_us)
                    .map(|e| e.end_us)
                    .max()
                    .map(|max_end| max_end.saturating_sub(min_start))
            });

        // Without an optical sensor on a real board, only report first-frame submit.
        let reported_latency_us = match self.source {
            MeasureSource::BoardNoOptics => self.first_frame_submit_us,
            MeasureSource::HostSimulated | MeasureSource::BoardWithOptics => total_span_us,
        };

        StartupReport {
            kind: self.kind,
            source: self.source,
            phase_durations_us,
            total_span_us,
            first_frame_submit_us: self.first_frame_submit_us,
            reported_latency_us,
            anomalies,
        }
    }
}

/// Analyzed result for a single [`StartupTrace`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupReport {
    pub kind: BootKind,
    pub source: MeasureSource,
    pub phase_durations_us: [Option<u64>; 5],
    pub total_span_us: Option<u64>,
    pub first_frame_submit_us: Option<u64>,
    pub reported_latency_us: Option<u64>,
    pub anomalies: Vec<StartupAnomaly>,
}

impl StartupReport {
    /// Returns `true` when no missing, out-of-order, inverted, or overlapping events occurred.
    pub fn is_clean(&self) -> bool {
        self.anomalies.is_empty()
    }

    pub fn duration_of(&self, phase: StartupPhase) -> Option<u64> {
        self.phase_durations_us[phase.order()]
    }
}

impl fmt::Display for StartupReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "kind={} source={} clean={}",
            self.kind.as_str(),
            self.source.as_str(),
            self.is_clean()
        )?;
        for phase in StartupPhase::ALL {
            match self.duration_of(phase) {
                Some(us) => writeln!(f, "  phase.{}={}us", phase.as_str(), us)?,
                None => writeln!(f, "  phase.{}=missing", phase.as_str())?,
            }
        }
        match self.source {
            MeasureSource::BoardNoOptics => {
                writeln!(
                    f,
                    "  reported_latency(first_frame_submit_only)={:?}us",
                    self.first_frame_submit_us
                )?;
            }
            MeasureSource::HostSimulated | MeasureSource::BoardWithOptics => {
                writeln!(
                    f,
                    "  reported_latency(total_span)={:?}us",
                    self.reported_latency_us
                )?;
            }
        }
        if !self.anomalies.is_empty() {
            writeln!(f, "  anomalies={}", self.anomalies.len())?;
        }
        Ok(())
    }
}

/// Separate aggregate statistics for cold boot vs wake-from-sleep traces.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StartupSummary {
    pub cold_boot_latencies_us: Vec<u64>,
    pub wake_latencies_us: Vec<u64>,
}

impl StartupSummary {
    pub fn push(&mut self, report: &StartupReport) {
        if let Some(lat) = report.reported_latency_us {
            match report.kind {
                BootKind::ColdBoot => self.cold_boot_latencies_us.push(lat),
                BootKind::WakeFromSleep => self.wake_latencies_us.push(lat),
            }
        }
    }

    pub fn mean_us(samples: &[u64]) -> Option<u64> {
        if samples.is_empty() {
            return None;
        }
        let sum: u128 = samples.iter().map(|&v| u128::from(v)).sum();
        Some((sum / samples.len() as u128) as u64)
    }

    pub fn cold_boot_mean_us(&self) -> Option<u64> {
        Self::mean_us(&self.cold_boot_latencies_us)
    }

    pub fn wake_mean_us(&self) -> Option<u64> {
        Self::mean_us(&self.wake_latencies_us)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cold_boot(source: MeasureSource) -> StartupTrace {
        let mut trace = StartupTrace::new(BootKind::ColdBoot, source);
        trace.record(StartupPhase::Reset, 0, 1_200);
        trace.record(StartupPhase::AssetPrep, 1_200, 4_500);
        trace.record(StartupPhase::PanelInit, 4_500, 18_500);
        trace.record(StartupPhase::FirstFrameDraw, 18_500, 26_000);
        trace.set_first_frame_submit_us(26_000);
        trace.record(StartupPhase::BacklightOn, 26_000, 27_500);
        trace
    }

    #[test]
    fn clean_cold_boot_has_no_anomalies() {
        let report = sample_cold_boot(MeasureSource::HostSimulated).analyze();
        assert!(report.is_clean());
        assert_eq!(report.duration_of(StartupPhase::Reset), Some(1_200));
        assert_eq!(report.duration_of(StartupPhase::AssetPrep), Some(3_300));
        assert_eq!(report.duration_of(StartupPhase::PanelInit), Some(14_000));
        assert_eq!(
            report.duration_of(StartupPhase::FirstFrameDraw),
            Some(7_500)
        );
        assert_eq!(report.duration_of(StartupPhase::BacklightOn), Some(1_500));
        assert_eq!(report.total_span_us, Some(27_500));
        assert_eq!(report.reported_latency_us, Some(27_500));

        let text = report.to_string();
        assert!(text.contains("kind=cold_boot"));
        assert!(text.contains("source=host_simulated"));
    }

    #[test]
    fn board_without_optics_reports_only_first_frame_submit() {
        let report = sample_cold_boot(MeasureSource::BoardNoOptics).analyze();
        assert!(report.is_clean());
        assert_eq!(report.first_frame_submit_us, Some(26_000));
        assert_eq!(report.reported_latency_us, Some(26_000));
        assert_ne!(report.reported_latency_us, report.total_span_us);

        let text = report.to_string();
        assert!(text.contains("source=board_no_optics"));
        assert!(text.contains("first_frame_submit_only"));
    }

    #[test]
    fn detects_missing_overlap_out_of_order_and_inverted_events() {
        let mut trace = StartupTrace::new(BootKind::ColdBoot, MeasureSource::HostSimulated);
        trace.record(StartupPhase::Reset, 0, 1_000);
        // Out-of-order: PanelInit before AssetPrep, and overlapping Reset.
        trace.record(StartupPhase::PanelInit, 800, 3_000);
        trace.record(StartupPhase::AssetPrep, 2_500, 2_000); // inverted
        // FirstFrameDraw and BacklightOn are missing.

        let report = trace.analyze();
        assert!(!report.is_clean());
        assert!(
            report
                .anomalies
                .contains(&StartupAnomaly::MissingPhase(StartupPhase::FirstFrameDraw))
        );
        assert!(
            report
                .anomalies
                .contains(&StartupAnomaly::MissingPhase(StartupPhase::BacklightOn))
        );
        assert!(report.anomalies.iter().any(|a| matches!(
            a,
            StartupAnomaly::Overlap {
                first: StartupPhase::Reset,
                second: StartupPhase::PanelInit,
                overlap_us: 200
            }
        )));
        assert!(report.anomalies.iter().any(|a| matches!(
            a,
            StartupAnomaly::OutOfOrder {
                prev: StartupPhase::PanelInit,
                next: StartupPhase::AssetPrep,
                ..
            }
        )));
        assert!(report.anomalies.iter().any(|a| matches!(
            a,
            StartupAnomaly::InvertedInterval {
                phase: StartupPhase::AssetPrep,
                start_us: 2_500,
                end_us: 2_000
            }
        )));
    }

    #[test]
    fn summary_separates_cold_boot_and_wake_stats() {
        let cold = sample_cold_boot(MeasureSource::HostSimulated).analyze();

        let mut wake_trace = StartupTrace::new(BootKind::WakeFromSleep, MeasureSource::HostSimulated);
        wake_trace.record(StartupPhase::Reset, 0, 100);
        wake_trace.record(StartupPhase::AssetPrep, 100, 300);
        wake_trace.record(StartupPhase::PanelInit, 300, 2_300);
        wake_trace.record(StartupPhase::FirstFrameDraw, 2_300, 4_800);
        wake_trace.set_first_frame_submit_us(4_800);
        wake_trace.record(StartupPhase::BacklightOn, 4_800, 5_000);
        let wake = wake_trace.analyze();

        let mut summary = StartupSummary::default();
        summary.push(&cold);
        summary.push(&wake);

        assert_eq!(summary.cold_boot_mean_us(), Some(27_500));
        assert_eq!(summary.wake_mean_us(), Some(5_000));
    }
}
