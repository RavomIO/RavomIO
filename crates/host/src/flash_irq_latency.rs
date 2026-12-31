//! Host-side measurement model for I²C / touch / OLED IRQ deferral during Flash erase/write windows.
//!
//! Models ESP-IDF-style cache-disabled persistence windows so we can correlate I²C completion
//! latency, touch arrival jitter, and UI frame time without touching any user data flash sector.
//! All physical board measurements remain explicitly marked `hardware_verified = false` until
//! validated on target hardware (e.g. ESP32-C3).

/// Cause classification for an I²C transaction completion relative to a timeout budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionCause {
    /// Transaction completed within the configured bus timeout budget.
    OnTime,
    /// Transaction exceeded the timeout budget only because a controlled Flash
    /// erase/write window deferred the interrupt handler (false timeout / retry risk).
    DeferredByFlashWindow,
    /// Transaction exceeded the timeout budget outside any Flash window (real bus timeout).
    RealBusTimeout,
}

/// A controlled synthetic persistence window `[start_us, end_us)` representing a Flash erase/write
/// pause where instruction/data cache is disabled and IRQs may be deferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashWindow {
    pub start_us: u64,
    pub end_us: u64,
}

impl FlashWindow {
    /// Creates a safe synthetic Flash window (`end_us >= start_us`).
    pub const fn new(start_us: u64, end_us: u64) -> Self {
        let end = if end_us < start_us { start_us } else { end_us };
        Self {
            start_us,
            end_us: end,
        }
    }

    /// Returns `true` if `timestamp_us` falls inside `[start_us, end_us)`.
    #[inline]
    pub const fn contains(&self, timestamp_us: u64) -> bool {
        timestamp_us >= self.start_us && timestamp_us < self.end_us
    }

    /// Returns `true` if `[span_start_us, span_end_us]` overlaps `[start_us, end_us)`.
    #[inline]
    pub const fn overlaps(&self, span_start_us: u64, span_end_us: u64) -> bool {
        self.start_us < self.end_us
            && span_start_us < self.end_us
            && span_end_us >= self.start_us
    }
}

/// Single observed I²C / touch / OLED timing sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingSample {
    /// Start timestamp of the I²C transaction in microseconds.
    pub i2c_start_us: u64,
    /// Observed completion timestamp of the I²C transaction in microseconds.
    pub i2c_done_us: u64,
    /// Expected touch IRQ arrival delay/jitter in microseconds.
    pub touch_jitter_us: u64,
    /// Associated UI frame time in microseconds.
    pub frame_time_us: u64,
    /// Whether the caller triggered a retry on this transaction.
    pub retried: bool,
}

/// Summary report comparing normal operation vs. controlled Flash persistence windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatencyReport {
    /// Maximum I²C completion duration observed outside any Flash window (µs).
    pub baseline_max_delay_us: u64,
    /// Maximum I²C completion duration observed overlapping a Flash window (µs).
    pub flash_window_max_delay_us: u64,
    /// Maximum touch arrival jitter observed across all samples (µs).
    pub touch_max_jitter_us: u64,
    /// Maximum UI frame time observed across all samples (µs).
    pub frame_max_time_us: u64,
    /// Number of transactions delayed past timeout due to a Flash window.
    pub deferred_by_flash_count: usize,
    /// Number of real bus timeouts outside any Flash window.
    pub real_bus_timeout_count: usize,
    /// Number of retries triggered by Flash-window deferral (false retries).
    pub false_retry_count: usize,
    /// Explicitly false on host simulator; physical board verification is tracked separately.
    pub hardware_verified: bool,
}

/// Classifies a single I²C transaction against `timeout_budget_us` and active `windows`.
pub fn classify_completion(
    start_us: u64,
    done_us: u64,
    timeout_budget_us: u64,
    windows: &[FlashWindow],
) -> CompletionCause {
    let elapsed_us = done_us.saturating_sub(start_us);
    if elapsed_us <= timeout_budget_us {
        return CompletionCause::OnTime;
    }
    if windows.iter().any(|w| w.overlaps(start_us, done_us)) {
        CompletionCause::DeferredByFlashWindow
    } else {
        CompletionCause::RealBusTimeout
    }
}

/// Correlates timing samples against controlled Flash windows and produces a [`LatencyReport`].
pub fn analyze_samples(
    samples: &[TimingSample],
    timeout_budget_us: u64,
    windows: &[FlashWindow],
) -> LatencyReport {
    let mut baseline_max_delay_us = 0u64;
    let mut flash_window_max_delay_us = 0u64;
    let mut touch_max_jitter_us = 0u64;
    let mut frame_max_time_us = 0u64;
    let mut deferred_by_flash_count = 0usize;
    let mut real_bus_timeout_count = 0usize;
    let mut false_retry_count = 0usize;

    for sample in samples {
        let elapsed_us = sample.i2c_done_us.saturating_sub(sample.i2c_start_us);
        let in_window = windows
            .iter()
            .any(|w| w.overlaps(sample.i2c_start_us, sample.i2c_done_us));

        if in_window {
            flash_window_max_delay_us = flash_window_max_delay_us.max(elapsed_us);
        } else {
            baseline_max_delay_us = baseline_max_delay_us.max(elapsed_us);
        }

        touch_max_jitter_us = touch_max_jitter_us.max(sample.touch_jitter_us);
        frame_max_time_us = frame_max_time_us.max(sample.frame_time_us);

        match classify_completion(
            sample.i2c_start_us,
            sample.i2c_done_us,
            timeout_budget_us,
            windows,
        ) {
            CompletionCause::OnTime => {}
            CompletionCause::DeferredByFlashWindow => {
                deferred_by_flash_count += 1;
                if sample.retried {
                    false_retry_count += 1;
                }
            }
            CompletionCause::RealBusTimeout => {
                real_bus_timeout_count += 1;
            }
        }
    }

    LatencyReport {
        baseline_max_delay_us,
        flash_window_max_delay_us,
        touch_max_jitter_us,
        frame_max_time_us,
        deferred_by_flash_count,
        real_bus_timeout_count,
        false_retry_count,
        hardware_verified: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_flash_deferral_from_real_bus_timeout() {
        let windows = [FlashWindow::new(10_000, 18_000)];
        let timeout_us = 2_000;

        assert_eq!(
            classify_completion(1_000, 2_500, timeout_us, &windows),
            CompletionCause::OnTime
        );
        assert_eq!(
            classify_completion(11_000, 16_500, timeout_us, &windows),
            CompletionCause::DeferredByFlashWindow
        );
        assert_eq!(
            classify_completion(25_000, 29_000, timeout_us, &windows),
            CompletionCause::RealBusTimeout
        );
    }

    #[test]
    fn reports_max_delays_false_retries_and_unverified_hardware_flag() {
        let windows = [FlashWindow::new(10_000, 20_000)];
        let samples = [
            TimingSample {
                i2c_start_us: 1_000,
                i2c_done_us: 1_800,
                touch_jitter_us: 120,
                frame_time_us: 16_000,
                retried: false,
            },
            TimingSample {
                i2c_start_us: 11_000,
                i2c_done_us: 17_500,
                touch_jitter_us: 6_200,
                frame_time_us: 23_500,
                retried: true,
            },
            TimingSample {
                i2c_start_us: 30_000,
                i2c_done_us: 33_200,
                touch_jitter_us: 200,
                frame_time_us: 16_500,
                retried: true,
            },
        ];

        let report = analyze_samples(&samples, 2_000, &windows);
        assert_eq!(report.baseline_max_delay_us, 3_200);
        assert_eq!(report.flash_window_max_delay_us, 6_500);
        assert_eq!(report.touch_max_jitter_us, 6_200);
        assert_eq!(report.frame_max_time_us, 23_500);
        assert_eq!(report.deferred_by_flash_count, 1);
        assert_eq!(report.real_bus_timeout_count, 1);
        assert_eq!(report.false_retry_count, 1);
        assert!(!report.hardware_verified);
    }
}
