//! Deterministic long-running animation soak and high-water-mark harness.
//!
//! Runs a fixed-seed mixed workload (`Press`, `PageReverse`, `Sleep`, `Wake`, `Idle`)
//! against [`OsFramebuffer`], aggregates per-interval (bucket) flush and anomaly stats,
//! and keeps host simulation metrics strictly separated from hardware board metrics.
//!
//! Missing metrics (such as hardware reset count, stack headroom, or peak RAM on host)
//! are represented as `None` and formatted as `N/A` — never filled with `0`.

use std::fmt::Write as _;
use std::time::Instant;

use ravomio_ui::IRect;
use ravomio_ui::pixel::Xrgb8888;
use ravomio_ui::render::DisplaySink;

use crate::OsFramebuffer;

/// Explicitly distinguishes host simulation results from physical board measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeasurementSource {
    HostSimulation,
    HardwareBoard,
}

impl MeasurementSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::HostSimulation => "HOST-SIMULATION",
            Self::HardwareBoard => "HARDWARE-BOARD",
        }
    }
}

/// Mixed workload action emitted each soak cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoakAction {
    Press,
    PageReverse,
    Sleep,
    Wake,
    Idle,
}

/// Configuration for a deterministic soak run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoakConfig {
    pub seed: u64,
    pub cycles: u64,
    pub bucket_size: u64,
    pub width: i32,
    pub height: i32,
}

impl Default for SoakConfig {
    fn default() -> Self {
        Self {
            seed: 0x5041_4B5F_0000_0041, // "SOAK_..A"
            cycles: 10_000,
            bucket_size: 2_000,
            width: 240,
            height: 320,
        }
    }
}

/// Per-interval statistics collected during a soak run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoakBucket {
    pub start_cycle: u64,
    pub end_cycle: u64,
    pub anomalies: u64,
    pub flush_rects: u64,
    pub flush_pixels: u64,
    pub stack_headroom_bytes: Option<u64>,
    pub peak_ram_bytes: Option<u64>,
}

/// Details of the first anomaly observed during a soak run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoakFailure {
    pub cycle: u64,
    pub action: SoakAction,
    pub reason: String,
}

/// Summary report returned by a soak run (host or board).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoakReport {
    pub source: MeasurementSource,
    pub seed: u64,
    pub cycles_completed: u64,
    pub total_anomalies: u64,
    pub total_flush_rects: u64,
    pub total_flush_pixels: u64,
    pub duration_ms: Option<u64>,
    pub reset_count: Option<u64>,
    pub peak_ram_bytes: Option<u64>,
    pub min_stack_headroom_bytes: Option<u64>,
    pub first_failure: Option<SoakFailure>,
    pub buckets: Vec<SoakBucket>,
}

impl SoakReport {
    /// Formats a human-readable summary that labels the measurement source
    /// and prints missing (`None`) metrics as `N/A` instead of `0`.
    pub fn format_summary(&self) -> String {
        let mut out = String::new();
        let fmt_opt = |v: Option<u64>| match v {
            Some(n) => n.to_string(),
            None => "N/A".to_string(),
        };

        let _ = writeln!(
            out,
            "[{}] seed={:#x} cycles={} anomalies={} flushes={}px({} rects)",
            self.source.label(),
            self.seed,
            self.cycles_completed,
            self.total_anomalies,
            self.total_flush_pixels,
            self.total_flush_rects
        );
        let _ = writeln!(
            out,
            "  duration_ms={} reset_count={} peak_ram_bytes={} min_stack_headroom_bytes={}",
            fmt_opt(self.duration_ms),
            fmt_opt(self.reset_count),
            fmt_opt(self.peak_ram_bytes),
            fmt_opt(self.min_stack_headroom_bytes)
        );
        if let Some(fail) = &self.first_failure {
            let _ = writeln!(
                out,
                "  first_failure: cycle={} action={:?} reason={}",
                fail.cycle, fail.action, fail.reason
            );
        }
        for b in &self.buckets {
            let _ = writeln!(
                out,
                "  bucket [{}..{}): anomalies={} rects={} pixels={} stack_headroom={} peak_ram={}",
                b.start_cycle,
                b.end_cycle,
                b.anomalies,
                b.flush_rects,
                b.flush_pixels,
                fmt_opt(b.stack_headroom_bytes),
                fmt_opt(b.peak_ram_bytes)
            );
        }
        out
    }
}

/// Simple deterministic xorshift64 PRNG so any fixed seed replays identically.
#[derive(Debug, Clone, Copy)]
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn next_action(rng: &mut XorShift64, sleeping: &mut bool) -> SoakAction {
    if *sleeping {
        // When asleep, bias toward waking up after a short idle period.
        if rng.next_u64().is_multiple_of(4) {
            *sleeping = false;
            SoakAction::Wake
        } else {
            SoakAction::Idle
        }
    } else {
        match rng.next_u64() % 10 {
            0..=3 => SoakAction::Press,
            4..=6 => SoakAction::PageReverse,
            7 => {
                *sleeping = true;
                SoakAction::Sleep
            }
            _ => SoakAction::Idle,
        }
    }
}

/// Runs the default deterministic host soak simulation without a custom hook.
pub fn run_host_soak(config: &SoakConfig) -> SoakReport {
    run_host_soak_with_hook(config, |_, _| Ok(()))
}

/// Runs a deterministic host soak simulation and invokes `hook(cycle, action)`
/// on every cycle so callers can inject faults or verify invariants at exact rounds.
pub fn run_host_soak_with_hook<F>(config: &SoakConfig, mut hook: F) -> SoakReport
where
    F: FnMut(u64, SoakAction) -> Result<(), String>,
{
    let start = Instant::now();
    let bucket_size = config.bucket_size.max(1);
    let mut fb = OsFramebuffer::new(config.width, config.height);
    let bounds = fb.bounds();
    let expected_pixels = (fb.width() as usize) * (fb.height() as usize);
    let mut rng = XorShift64::new(config.seed);
    let mut sleeping = false;
    let mut page: u8 = 0;

    let mut total_anomalies = 0u64;
    let mut total_flush_rects = 0u64;
    let mut total_flush_pixels = 0u64;
    let mut first_failure: Option<SoakFailure> = None;
    let mut buckets: Vec<SoakBucket> = Vec::new();
    let mut line_buf: Vec<Xrgb8888> = Vec::with_capacity(expected_pixels);

    let mut cur_bucket_start = 0u64;
    let mut cur_anomalies = 0u64;
    let mut cur_flush_rects = 0u64;
    let mut cur_flush_pixels = 0u64;

    for cycle in 0..config.cycles {
        fb.clear_dirty_overlay();
        let action = next_action(&mut rng, &mut sleeping);

        if let Err(reason) = hook(cycle, action) {
            total_anomalies += 1;
            cur_anomalies += 1;
            if first_failure.is_none() {
                first_failure = Some(SoakFailure {
                    cycle,
                    action,
                    reason,
                });
            }
        }

        // Drive minimal dirty-rect rendering on active actions.
        let dirty: Option<(IRect, u32)> = match action {
            SoakAction::Press => {
                let w = (fb.width() / 4).max(1);
                let h = (fb.height() / 8).max(1);
                let x = ((cycle as i32) * 7) % (fb.width() - w + 1).max(1);
                let y = ((cycle as i32) * 11) % (fb.height() - h + 1).max(1);
                Some((IRect::new(x, y, x + w, y + h), 0x003B_82F6))
            }
            SoakAction::PageReverse => {
                page = page.wrapping_sub(1);
                let color = 0x0010_1010u32 + (u32::from(page) << 8);
                Some((bounds, color))
            }
            SoakAction::Wake => {
                let h = (fb.height() / 4).max(1);
                Some((IRect::new(0, 0, fb.width(), h), 0x0022_C55E))
            }
            SoakAction::Sleep | SoakAction::Idle => None,
        };

        if let Some((rect, color)) = dirty {
            let need = (rect.width().max(0) as usize) * (rect.height().max(0) as usize);
            line_buf.clear();
            line_buf.resize(need, Xrgb8888(color));
            let _ = DisplaySink::<Xrgb8888>::flush(&mut fb, rect, &line_buf[..need]);
        }

        // Validate basic framebuffer invariants each cycle.
        if fb.pixels().len() != expected_pixels {
            total_anomalies += 1;
            cur_anomalies += 1;
            if first_failure.is_none() {
                first_failure = Some(SoakFailure {
                    cycle,
                    action,
                    reason: format!(
                        "pixel buffer length drifted: {} != {}",
                        fb.pixels().len(),
                        expected_pixels
                    ),
                });
            }
        }

        for r in fb.flushed_rects() {
            if r.x0 < bounds.x0 || r.y0 < bounds.y0 || r.x1 > bounds.x1 || r.y1 > bounds.y1 {
                total_anomalies += 1;
                cur_anomalies += 1;
                if first_failure.is_none() {
                    first_failure = Some(SoakFailure {
                        cycle,
                        action,
                        reason: format!("flushed rect out of bounds: {r:?} vs {bounds:?}"),
                    });
                }
            }
            let px = (r.width().max(0) as u64) * (r.height().max(0) as u64);
            total_flush_rects += 1;
            total_flush_pixels += px;
            cur_flush_rects += 1;
            cur_flush_pixels += px;
        }

        let next_cycle = cycle + 1;
        if next_cycle % bucket_size == 0 || next_cycle == config.cycles {
            buckets.push(SoakBucket {
                start_cycle: cur_bucket_start,
                end_cycle: next_cycle,
                anomalies: cur_anomalies,
                flush_rects: cur_flush_rects,
                flush_pixels: cur_flush_pixels,
                // Host simulation does not measure board stack headroom or peak RAM.
                stack_headroom_bytes: None,
                peak_ram_bytes: None,
            });
            cur_bucket_start = next_cycle;
            cur_anomalies = 0;
            cur_flush_rects = 0;
            cur_flush_pixels = 0;
        }
    }

    SoakReport {
        source: MeasurementSource::HostSimulation,
        seed: config.seed,
        cycles_completed: config.cycles,
        total_anomalies,
        total_flush_rects,
        total_flush_pixels,
        duration_ms: Some(start.elapsed().as_millis() as u64),
        reset_count: None,
        peak_ram_bytes: None,
        min_stack_headroom_bytes: None,
        first_failure,
        buckets,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_soak_10000_cycles_is_deterministic() {
        let cfg = SoakConfig::default();
        let r1 = run_host_soak(&cfg);
        let r2 = run_host_soak(&cfg);

        assert_eq!(r1.source, MeasurementSource::HostSimulation);
        assert_eq!(r1.cycles_completed, 10_000);
        assert_eq!(r1.total_anomalies, 0);
        assert!(r1.first_failure.is_none());
        assert_eq!(r1.total_flush_rects, r2.total_flush_rects);
        assert_eq!(r1.total_flush_pixels, r2.total_flush_pixels);
        assert_eq!(r1.buckets, r2.buckets);
        assert_eq!(r1.buckets.len(), 5);

        // Missing board metrics must remain None (never zero-filled).
        assert_eq!(r1.reset_count, None);
        assert_eq!(r1.peak_ram_bytes, None);
        assert_eq!(r1.min_stack_headroom_bytes, None);
        let summary = r1.format_summary();
        assert!(summary.contains("[HOST-SIMULATION]"));
        assert!(summary.contains("reset_count=N/A"));
        assert!(summary.contains("peak_ram_bytes=N/A"));
        assert!(summary.contains("min_stack_headroom_bytes=N/A"));
    }

    #[test]
    fn host_soak_pinpoints_failing_cycle() {
        let cfg = SoakConfig {
            seed: 42,
            cycles: 500,
            bucket_size: 100,
            width: 128,
            height: 64,
        };
        let report = run_host_soak_with_hook(&cfg, |cycle, _| {
            if cycle == 237 {
                Err("injected fault".to_string())
            } else {
                Ok(())
            }
        });

        assert_eq!(report.total_anomalies, 1);
        let fail = report.first_failure.expect("expected first_failure");
        assert_eq!(fail.cycle, 237);
        assert_eq!(fail.reason, "injected fault");
        // Bucket [200..300) should record the anomaly.
        assert_eq!(report.buckets[2].anomalies, 1);
        assert_eq!(report.buckets[0].anomalies, 0);
    }
}
