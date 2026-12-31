//! Simulated interaction-jitter evaluator for concurrent LED strip transmission
//! and LCD DMA refresh (Issue #198).
//!
//! This module compares three same-period workloads (`DisplayOnly`, `StripOnly`,
//! and `Concurrent`) on the exact same deterministic input trace, recording:
//! - P95 service latency (`p95_latency_us`)
//! - Longest unserviced interval (`max_unserviced_us`)
//! - Simulated LED strip transmit errors (`led_tx_errors`, deadline overruns)
//! - Overlaps between LED data preparation, LCD DMA wait, and button events
//!
//! # Evidence boundary
//! All metrics produced here are **simulation-only scheduling estimates**. They do
//! not measure physical ESP32-C3 RMT/SPI electrical signal integrity, DMA bus
//! arbitration on silicon, or LED strip flicker. Real hardware measurement is
//! required before inferring flicker-free output.

/// Workload configuration evaluated against a shared [`WorkloadTrace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkloadMode {
    /// LCD DMA refresh only (LED strip idle).
    DisplayOnly,
    /// LED strip prepare + transmit only (LCD DMA idle).
    StripOnly,
    /// Both LCD DMA refresh and LED strip active in the same period.
    Concurrent,
}

/// Evidence tier attached to every [`JitterReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceLevel {
    /// Host-side deterministic scheduling model only; no physical board data.
    SimulationOnly,
}

/// Shared periodic input trace used to compare all three workload modes fairly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadTrace {
    /// Scheduling period in microseconds.
    pub period_us: u64,
    /// Number of periods to simulate.
    pub ticks: usize,
    /// Per-tick LCD DMA wait duration in microseconds.
    pub display_wait_us: Vec<u64>,
    /// Per-tick LED strip buffer preparation duration in microseconds.
    pub led_prepare_us: Vec<u64>,
    /// Per-tick LED strip transmit duration in microseconds.
    pub led_tx_us: Vec<u64>,
    /// Button event timestamps relative to trace start, in microseconds.
    pub button_events_us: Vec<u64>,
}

impl WorkloadTrace {
    /// Returns a deterministic default trace modeled after a CATCAT-style
    /// 60 Hz (`16_666 us`) periodic loop with occasional DMA/LED spikes and
    /// button presses.
    pub fn catcat_default() -> Self {
        let ticks = 16;
        let period_us = 16_666;
        let display_wait_us = (0..ticks)
            .map(|i| if i % 4 == 3 { 8_500 } else { 4_200 })
            .collect();
        let led_prepare_us = (0..ticks)
            .map(|i| if i % 4 == 3 { 4_500 } else { 2_100 })
            .collect();
        let led_tx_us = (0..ticks)
            .map(|i| if i % 4 == 3 { 5_200 } else { 3_600 })
            .collect();
        let button_events_us = vec![
            1_000,
            period_us * 3 + 5_000,
            period_us * 7 + 3_000,
            period_us * 11 + 6_000,
        ];
        Self {
            period_us,
            ticks,
            display_wait_us,
            led_prepare_us,
            led_tx_us,
            button_events_us,
        }
    }

    fn at(slice: &[u64], idx: usize) -> u64 {
        slice.get(idx).copied().unwrap_or(0)
    }
}

/// Counts of window overlaps observed across a simulated trace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OverlapStats {
    /// Ticks where LED data preparation overlapped LCD DMA wait.
    pub led_prepare_and_display_wait: usize,
    /// Button events falling inside the LED data preparation window.
    pub led_prepare_and_button: usize,
    /// Button events falling inside the LCD DMA wait window.
    pub display_wait_and_button: usize,
    /// Button events falling inside both LED prepare and LCD DMA wait windows.
    pub all_three_overlap: usize,
}

/// Summary report for one [`WorkloadMode`] run over a [`WorkloadTrace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitterReport {
    /// Evaluated workload mode.
    pub mode: WorkloadMode,
    /// Evidence level (always [`EvidenceLevel::SimulationOnly`] on host).
    pub evidence: EvidenceLevel,
    /// 95th-percentile per-tick service latency in microseconds.
    pub p95_latency_us: u64,
    /// Longest unserviced interval across the trace in microseconds.
    pub max_unserviced_us: u64,
    /// Number of LED strip transmit deadline overruns in the simulation.
    pub led_tx_errors: usize,
    /// Recorded overlaps between LED preparation, LCD wait, and button events.
    pub overlaps: OverlapStats,
    /// Whether this report may be used to infer flicker-free LED output.
    /// Always `false` for [`EvidenceLevel::SimulationOnly`].
    pub infers_flicker_free: bool,
}

/// Computes the nearest-rank P95 value of `samples` in microseconds.
pub fn p95_us(samples: &[u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = (sorted.len() * 95).div_ceil(100).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

/// Evaluates a single [`WorkloadMode`] over the provided [`WorkloadTrace`].
pub fn evaluate_mode(trace: &WorkloadTrace, mode: WorkloadMode) -> JitterReport {
    let use_display = matches!(mode, WorkloadMode::DisplayOnly | WorkloadMode::Concurrent);
    let use_strip = matches!(mode, WorkloadMode::StripOnly | WorkloadMode::Concurrent);

    let mut latencies = Vec::with_capacity(trace.ticks);
    let mut max_unserviced_us = 0u64;
    let mut led_tx_errors = 0usize;
    let mut overlaps = OverlapStats::default();

    for tick in 0..trace.ticks {
        let tick_start = trace.period_us.saturating_mul(tick as u64);
        let disp_us = if use_display {
            WorkloadTrace::at(&trace.display_wait_us, tick)
        } else {
            0
        };
        let prep_us = if use_strip {
            WorkloadTrace::at(&trace.led_prepare_us, tick)
        } else {
            0
        };
        let tx_us = if use_strip {
            WorkloadTrace::at(&trace.led_tx_us, tick)
        } else {
            0
        };

        // Total busy/wait work scheduled within this period.
        let total_us = disp_us.saturating_add(prep_us).saturating_add(tx_us);
        latencies.push(total_us);
        if total_us > max_unserviced_us {
            max_unserviced_us = total_us;
        }

        // Flag a simulated LED transmit error if active strip work overruns the period.
        if use_strip && total_us > trace.period_us {
            led_tx_errors += 1;
        }

        // Overlap model: display DMA wait starts at tick_start; LED prepare also
        // starts at tick_start when both are active, representing contention.
        let disp_end = tick_start.saturating_add(disp_us);
        let prep_end = tick_start.saturating_add(prep_us);
        if use_display && use_strip && disp_us > 0 && prep_us > 0 {
            overlaps.led_prepare_and_display_wait += 1;
        }

        for &btn_ts in &trace.button_events_us {
            let in_disp = use_display && btn_ts >= tick_start && btn_ts < disp_end;
            let in_prep = use_strip && btn_ts >= tick_start && btn_ts < prep_end;
            if in_prep {
                overlaps.led_prepare_and_button += 1;
            }
            if in_disp {
                overlaps.display_wait_and_button += 1;
            }
            if in_disp && in_prep {
                overlaps.all_three_overlap += 1;
            }
        }
    }

    JitterReport {
        mode,
        evidence: EvidenceLevel::SimulationOnly,
        p95_latency_us: p95_us(&latencies),
        max_unserviced_us,
        led_tx_errors,
        overlaps,
        infers_flicker_free: false,
    }
}

/// Evaluates `DisplayOnly`, `StripOnly`, and `Concurrent` on the exact same trace.
pub fn compare_all_modes(trace: &WorkloadTrace) -> [JitterReport; 3] {
    [
        evaluate_mode(trace, WorkloadMode::DisplayOnly),
        evaluate_mode(trace, WorkloadMode::StripOnly),
        evaluate_mode(trace, WorkloadMode::Concurrent),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p95_handles_empty_single_and_unsorted() {
        assert_eq!(p95_us(&[]), 0);
        assert_eq!(p95_us(&[42]), 42);
        let samples = vec![100, 10, 50, 20, 90, 30, 80, 40, 70, 60];
        assert_eq!(p95_us(&samples), 100);
    }

    #[test]
    fn compare_all_modes_uses_same_trace_and_marks_simulation_only() {
        let trace = WorkloadTrace::catcat_default();
        let [disp, strip, both] = compare_all_modes(&trace);

        assert_eq!(disp.mode, WorkloadMode::DisplayOnly);
        assert_eq!(strip.mode, WorkloadMode::StripOnly);
        assert_eq!(both.mode, WorkloadMode::Concurrent);

        for report in [disp, strip, both] {
            assert_eq!(report.evidence, EvidenceLevel::SimulationOnly);
            assert!(!report.infers_flicker_free);
        }

        // Single-subsystem runs have no cross-subsystem overlap.
        assert_eq!(disp.overlaps.led_prepare_and_display_wait, 0);
        assert_eq!(strip.overlaps.led_prepare_and_display_wait, 0);
        assert_eq!(both.overlaps.led_prepare_and_display_wait, trace.ticks);

        // Concurrent workload has higher P95 and max unserviced interval than either alone.
        assert!(both.p95_latency_us >= disp.p95_latency_us);
        assert!(both.p95_latency_us >= strip.p95_latency_us);
        assert!(both.max_unserviced_us >= disp.max_unserviced_us);
        assert!(both.max_unserviced_us >= strip.max_unserviced_us);

        // Default spike ticks overrun 16_666 us only under concurrent load.
        assert_eq!(disp.led_tx_errors, 0);
        assert_eq!(strip.led_tx_errors, 0);
        assert_eq!(both.led_tx_errors, 4);
    }

    #[test]
    fn button_overlaps_are_counted_accurately() {
        let trace = WorkloadTrace {
            period_us: 10_000,
            ticks: 2,
            display_wait_us: vec![5_000, 2_000],
            led_prepare_us: vec![3_000, 4_000],
            led_tx_us: vec![1_000, 1_000],
            button_events_us: vec![1_500, 4_000, 13_000],
        };
        let report = evaluate_mode(&trace, WorkloadMode::Concurrent);
        assert_eq!(report.overlaps.led_prepare_and_display_wait, 2);
        // Tick 0: btn@1500 in both, btn@4000 in disp only.
        // Tick 1: btn@13000 in prep only (tick_start=10000, disp_end=12000, prep_end=14000).
        assert_eq!(report.overlaps.display_wait_and_button, 2);
        assert_eq!(report.overlaps.led_prepare_and_button, 2);
        assert_eq!(report.overlaps.all_three_overlap, 1);
        assert_eq!(report.led_tx_errors, 0);
    }
}
