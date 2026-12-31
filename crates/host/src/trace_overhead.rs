//! Host-side performance-trace overhead evaluation harness (Issue #112).
//!
//! **Important**: All timings produced by this module are **host-side simulation
//! measurements** (`MeasurementSource::HostSimulation`), NOT physical MCU/board
//! measurements. On-board code-segment and static-RAM figures must be measured
//! separately with target ELF size tools (`cargo size` / `llvm-size`) on the
//! actual embedded firmware build.
//!
//! This module compares three tracing modes on a fixed workload:
//! - [`TraceMode::Disabled`]: no tracing.
//! - [`TraceMode::MemoryOnly`]: fixed-capacity ring-buffer recording in RAM.
//! - [`TraceMode::SerialExport`]: ring-buffer recording with deferred serial
//!   export whose blocking duration is tracked separately from draw time.

use std::time::{Duration, Instant};

/// Origin of a measurement record so host simulation and on-board numbers are
/// never conflated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeasurementSource {
    /// Measured on the desktop host CPU using `std::time::Instant`.
    HostSimulation,
    /// Placeholder variant representing measurements taken on physical hardware.
    OnBoard,
}

/// Tracing configuration under evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceMode {
    /// No tracing overhead.
    Disabled,
    /// Record frame samples into a fixed-capacity in-memory ring buffer.
    MemoryOnly,
    /// Record into memory and export after rendering finishes. Serial blocking
    /// is recorded separately in [`TraceOverheadReport::total_export_ns`] and
    /// excluded from draw-time distributions.
    SerialExport,
}

/// Fixed-size trace sample stored in the in-memory ring buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceSample {
    /// Monotonic frame index.
    pub frame_index: u32,
    /// Draw duration in nanoseconds (excludes deferred export).
    pub draw_ns: u64,
}

/// Static memory / code-size estimate for a given [`TraceMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FootprintEstimate {
    /// Where this estimate comes from.
    pub source: MeasurementSource,
    /// Tracing mode.
    pub mode: TraceMode,
    /// Estimated static RAM bytes reserved by the trace buffer and state.
    pub static_ram_bytes: usize,
    /// Relative code-segment delta estimate in bytes (0 for `Disabled`).
    pub code_size_delta_bytes: usize,
}

/// Summary distribution for frame durations (in nanoseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DurationStats {
    pub count: usize,
    pub min_ns: u64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
    pub mean_ns: u64,
}

impl DurationStats {
    /// Computes percentile statistics from a slice of nanosecond durations.
    pub fn from_samples(samples: &mut [u64]) -> Self {
        if samples.is_empty() {
            return Self {
                count: 0,
                min_ns: 0,
                p50_ns: 0,
                p95_ns: 0,
                p99_ns: 0,
                max_ns: 0,
                mean_ns: 0,
            };
        }
        samples.sort_unstable();
        let len = samples.len();
        let sum: u128 = samples.iter().map(|&v| v as u128).sum();
        let idx = |pct: usize| -> usize { ((len - 1) * pct) / 100 };
        Self {
            count: len,
            min_ns: samples[0],
            p50_ns: samples[idx(50)],
            p95_ns: samples[idx(95)],
            p99_ns: samples[idx(99)],
            max_ns: samples[len - 1],
            mean_ns: (sum / len as u128) as u64,
        }
    }
}

/// Result of running a fixed workload under a single [`TraceMode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceOverheadReport {
    /// Always [`MeasurementSource::HostSimulation`] for [`run_workload`].
    pub source: MeasurementSource,
    /// Tracing mode evaluated.
    pub mode: TraceMode,
    /// Number of frames executed.
    pub frames_executed: u32,
    /// Number of trace records retained (not overwritten/dropped).
    pub records_retained: u32,
    /// Number of trace records dropped due to ring-buffer capacity.
    pub records_dropped: u32,
    /// Record completeness rate in basis points (0..=10_000, i.e. 100.00%).
    pub completeness_bps: u32,
    /// Draw-time distribution in nanoseconds (never includes serial export).
    pub draw_stats: DurationStats,
    /// Total deferred serial export blocking time in nanoseconds.
    pub total_export_ns: u64,
    /// Footprint estimate (static RAM and code-size delta).
    pub footprint: FootprintEstimate,
}

/// Minimal fixed-capacity ring buffer for host-side trace evaluation.
struct RingTraceBuffer {
    buf: Vec<Option<TraceSample>>,
    write_idx: usize,
    retained: u32,
    dropped: u32,
}

impl RingTraceBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            buf: vec![None; capacity],
            write_idx: 0,
            retained: 0,
            dropped: 0,
        }
    }

    fn record(&mut self, sample: TraceSample) {
        if self.buf.is_empty() {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        if self.buf[self.write_idx].is_some() {
            self.dropped = self.dropped.saturating_add(1);
        } else {
            self.retained = self.retained.saturating_add(1);
        }
        self.buf[self.write_idx] = Some(sample);
        self.write_idx = (self.write_idx + 1) % self.buf.len();
    }

    fn drain_for_export(&mut self) -> usize {
        let mut exported = 0usize;
        for slot in &mut self.buf {
            if slot.take().is_some() {
                exported += 1;
            }
        }
        self.write_idx = 0;
        exported
    }
}

/// Estimates static RAM and code-size delta for a tracing mode on the host.
pub fn estimate_footprint(mode: TraceMode, ring_capacity: usize) -> FootprintEstimate {
    let sample_size = std::mem::size_of::<TraceSample>();
    let (static_ram_bytes, code_size_delta_bytes) = match mode {
        TraceMode::Disabled => (0, 0),
        TraceMode::MemoryOnly => (ring_capacity * sample_size + 16, 256),
        TraceMode::SerialExport => (ring_capacity * sample_size + 32, 640),
    };
    FootprintEstimate {
        source: MeasurementSource::HostSimulation,
        mode,
        static_ram_bytes,
        code_size_delta_bytes,
    }
}

/// Runs a deterministic host-side workload for `frames` iterations under `mode`.
///
/// `draw_fn` represents the frame rendering body; `export_latency` is simulated
/// only in [`TraceMode::SerialExport`] **after** draw timing has ended so
/// serial blocking is strictly separated from `draw_stats`.
pub fn run_workload<F>(
    mode: TraceMode,
    frames: u32,
    ring_capacity: usize,
    export_every_n_frames: u32,
    export_latency: Duration,
    mut draw_fn: F,
) -> TraceOverheadReport
where
    F: FnMut(u32),
{
    let mut draw_samples = Vec::with_capacity(frames as usize);
    let mut ring = match mode {
        TraceMode::Disabled => None,
        TraceMode::MemoryOnly | TraceMode::SerialExport => {
            Some(RingTraceBuffer::new(ring_capacity))
        }
    };
    let mut total_export_ns: u64 = 0;

    for frame in 0..frames {
        let t0 = Instant::now();
        draw_fn(frame);
        let draw_ns = t0.elapsed().as_nanos() as u64;
        draw_samples.push(draw_ns);

        if let Some(buf) = ring.as_mut() {
            buf.record(TraceSample {
                frame_index: frame,
                draw_ns,
            });
        }

        if mode == TraceMode::SerialExport
            && export_every_n_frames > 0
            && (frame + 1) % export_every_n_frames == 0
            && let Some(buf) = ring.as_mut()
        {
            let e0 = Instant::now();
            let _exported = buf.drain_for_export();
            if !export_latency.is_zero() {
                std::thread::sleep(export_latency);
            }
            total_export_ns = total_export_ns.saturating_add(e0.elapsed().as_nanos() as u64);
        }
    }

    let (records_retained, records_dropped) = match &ring {
        Some(buf) => (buf.retained, buf.dropped),
        None => (0, 0),
    };
    let completeness_bps = if mode == TraceMode::Disabled || frames == 0 {
        0
    } else {
        ((records_retained as u64 * 10_000) / frames as u64) as u32
    };

    TraceOverheadReport {
        source: MeasurementSource::HostSimulation,
        mode,
        frames_executed: frames,
        records_retained,
        records_dropped,
        completeness_bps,
        draw_stats: DurationStats::from_samples(&mut draw_samples),
        total_export_ns,
        footprint: estimate_footprint(mode, ring_capacity),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_draw(frame: u32) {
        let mut acc = frame as u64;
        for i in 0..500u64 {
            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(i);
        }
        std::hint::black_box(acc);
    }

    #[test]
    fn disabled_mode_has_zero_footprint_and_no_records() {
        let report = run_workload(
            TraceMode::Disabled,
            32,
            16,
            0,
            Duration::ZERO,
            synthetic_draw,
        );
        assert_eq!(report.source, MeasurementSource::HostSimulation);
        assert_eq!(report.frames_executed, 32);
        assert_eq!(report.records_retained, 0);
        assert_eq!(report.records_dropped, 0);
        assert_eq!(report.completeness_bps, 0);
        assert_eq!(report.total_export_ns, 0);
        assert_eq!(report.footprint.static_ram_bytes, 0);
        assert_eq!(report.footprint.code_size_delta_bytes, 0);
        assert_eq!(report.draw_stats.count, 32);
    }

    #[test]
    fn memory_only_tracks_drops_when_ring_overflows() {
        let report = run_workload(
            TraceMode::MemoryOnly,
            20,
            8,
            0,
            Duration::ZERO,
            synthetic_draw,
        );
        assert_eq!(report.source, MeasurementSource::HostSimulation);
        assert_eq!(report.records_retained, 8);
        assert_eq!(report.records_dropped, 12);
        assert_eq!(report.completeness_bps, 4_000);
        assert_eq!(report.total_export_ns, 0);
        assert!(report.footprint.static_ram_bytes > 0);
    }

    #[test]
    fn serial_export_separates_blocking_time_from_draw_time() {
        let report = run_workload(
            TraceMode::SerialExport,
            10,
            16,
            5,
            Duration::from_millis(5),
            synthetic_draw,
        );
        assert_eq!(report.source, MeasurementSource::HostSimulation);
        assert_eq!(report.records_retained, 10);
        assert_eq!(report.records_dropped, 0);
        assert_eq!(report.completeness_bps, 10_000);
        // Two exports * 5ms = >= 10ms total export time.
        assert!(report.total_export_ns >= 8_000_000);
        // Draw time must not include the 5ms serial export blocking sleep.
        assert!(report.draw_stats.max_ns < 5_000_000);
    }
}
