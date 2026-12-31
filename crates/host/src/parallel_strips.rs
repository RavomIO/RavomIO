//! Opt-in safe-Rust parallel row-strip dispatcher for multi-core desktop hosts.
//!
//! Only disjoint row slices (`chunks_mut`) are processed in parallel; layout,
//! application state, and presentation order remain serial. By default
//! [`StripConfig::default`] keeps parallelism disabled so small dirty regions
//! and single-window workloads never pay thread spawn/join overhead.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

/// Global guard used to fall back to serial execution when another window/task
/// is already inside a parallel strip pass.
static PARALLEL_BUSY: AtomicBool = AtomicBool::new(false);

struct BusyGuard;

impl BusyGuard {
    fn try_acquire() -> Option<Self> {
        PARALLEL_BUSY
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        PARALLEL_BUSY.store(false, Ordering::Release);
    }
}

/// Policy controlling when [`for_each_row_strip`] splits a pixel buffer across threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StripConfig {
    /// Master switch. Disabled by default until host benchmarks show a net win.
    pub enabled: bool,
    /// Minimum pixel count (`width * height`) required to consider parallel strips.
    pub min_pixels: usize,
    /// Minimum row count required to split into multiple strips.
    pub min_rows: usize,
    /// Maximum total participating threads (including the calling thread).
    pub max_workers: usize,
}

impl Default for StripConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_pixels: 64 * 1024,
            min_rows: 32,
            max_workers: 4,
        }
    }
}

/// Execution plan chosen for a row-strip pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StripPlan {
    /// Total participating threads (1 means serial on the calling thread).
    pub workers: usize,
    /// Number of rows per strip slice.
    pub rows_per_strip: usize,
    /// Human-readable reason for the chosen mode.
    pub reason: &'static str,
}

impl StripPlan {
    /// Returns `true` if the pass used more than one thread.
    #[inline]
    pub const fn is_parallel(&self) -> bool {
        self.workers > 1
    }
}

/// Computes the strip execution plan for a `width × height` surface without
/// acquiring the busy guard or spawning threads.
pub fn plan_strips(width: usize, height: usize, config: &StripConfig) -> StripPlan {
    if !config.enabled {
        return StripPlan {
            workers: 1,
            rows_per_strip: height,
            reason: "disabled",
        };
    }
    if width == 0 || height == 0 {
        return StripPlan {
            workers: 1,
            rows_per_strip: height,
            reason: "empty",
        };
    }
    let pixels = width.saturating_mul(height);
    if pixels < config.min_pixels || height < config.min_rows {
        return StripPlan {
            workers: 1,
            rows_per_strip: height,
            reason: "below-threshold",
        };
    }
    let cap = config.max_workers.max(1);
    if cap <= 1 {
        return StripPlan {
            workers: 1,
            rows_per_strip: height,
            reason: "single-worker",
        };
    }
    let workers = cap.min(height);
    let rows_per_strip = height.div_ceil(workers);
    StripPlan {
        workers,
        rows_per_strip,
        reason: "parallel",
    }
}

/// Runs `f(y_start, strip_pixels)` over disjoint horizontal strips of `buf`.
///
/// The calling thread always executes the first strip. When [`plan_strips`]
/// selects multiple workers and no other parallel strip pass is currently
/// active, up to `workers - 1` scoped helper threads process the remaining
/// strips concurrently.
pub fn for_each_row_strip<T, F>(
    buf: &mut [T],
    width: usize,
    height: usize,
    config: &StripConfig,
    f: F,
) -> StripPlan
where
    T: Send,
    F: Fn(usize, &mut [T]) + Sync,
{
    let expected = width.saturating_mul(height);
    if expected == 0 || buf.len() < expected {
        return StripPlan {
            workers: 1,
            rows_per_strip: 0,
            reason: "empty",
        };
    }
    let work_buf = &mut buf[..expected];
    let plan = plan_strips(width, height, config);

    if !plan.is_parallel() {
        f(0, work_buf);
        return plan;
    }

    let Some(_guard) = BusyGuard::try_acquire() else {
        f(0, work_buf);
        return StripPlan {
            workers: 1,
            rows_per_strip: height,
            reason: "busy-fallback",
        };
    };

    let strip_elems = plan.rows_per_strip.saturating_mul(width);
    if strip_elems == 0 || strip_elems >= expected {
        f(0, work_buf);
        return StripPlan {
            workers: 1,
            rows_per_strip: height,
            reason: "single-strip",
        };
    }

    let mut chunks = work_buf.chunks_mut(strip_elems);
    let Some(first) = chunks.next() else {
        return plan;
    };

    thread::scope(|s| {
        for (idx, chunk) in chunks.enumerate() {
            let y_start = (idx + 1) * plan.rows_per_strip;
            let f_ref = &f;
            s.spawn(move || {
                f_ref(y_start, chunk);
            });
        }
        // Caller thread participates on the first strip.
        f(0, first);
    });

    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_disabled_and_serial() {
        let cfg = StripConfig::default();
        assert!(!cfg.enabled);
        let plan = plan_strips(1280, 720, &cfg);
        assert!(!plan.is_parallel());
        assert_eq!(plan.workers, 1);
        assert_eq!(plan.reason, "disabled");
    }

    #[test]
    fn small_dirty_rect_stays_serial() {
        let cfg = StripConfig {
            enabled: true,
            min_pixels: 32 * 1024,
            min_rows: 32,
            max_workers: 4,
        };
        let plan = plan_strips(64, 16, &cfg);
        assert!(!plan.is_parallel());
        assert_eq!(plan.reason, "below-threshold");
    }

    #[test]
    fn parallel_matches_serial_pixel_for_pixel() {
        let width = 320usize;
        let height = 241usize; // non-divisible height
        let mut serial = vec![0u32; width * height];
        let mut parallel = vec![0u32; width * height];

        let paint = |y_start: usize, slice: &mut [u32]| {
            for (offset, px) in slice.iter_mut().enumerate() {
                let y = y_start + offset / width;
                let x = offset % width;
                *px = ((y as u32) << 16) ^ ((x as u32) << 8) ^ 0xA5;
            }
        };

        let serial_plan = for_each_row_strip(
            &mut serial,
            width,
            height,
            &StripConfig::default(),
            paint,
        );
        assert!(!serial_plan.is_parallel());

        let par_cfg = StripConfig {
            enabled: true,
            min_pixels: 16 * 1024,
            min_rows: 16,
            max_workers: 4,
        };
        let par_plan = for_each_row_strip(&mut parallel, width, height, &par_cfg, paint);
        assert!(par_plan.is_parallel());
        assert_eq!(par_plan.reason, "parallel");
        assert_eq!(serial, parallel);
    }

    #[test]
    fn busy_guard_triggers_serial_fallback() {
        let _held = BusyGuard::try_acquire().expect("guard should be free");
        let width = 256usize;
        let height = 256usize;
        let mut buf = vec![0u32; width * height];
        let cfg = StripConfig {
            enabled: true,
            min_pixels: 16 * 1024,
            min_rows: 16,
            max_workers: 4,
        };
        let plan = for_each_row_strip(&mut buf, width, height, &cfg, |_, slice| {
            slice.fill(0x0011_2233);
        });
        assert!(!plan.is_parallel());
        assert_eq!(plan.reason, "busy-fallback");
        assert!(buf.iter().all(|&p| p == 0x0011_2233));
    }
}
