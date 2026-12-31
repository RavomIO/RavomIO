//! Two-layer GPIO input filtering model separating hardware glitch rejection from
//! software mechanical contact debounce.
//!
//! Hardware glitch filters (such as the ESP32-C3 GPIO glitch filter) reject very short
//! electrical spikes (nanoseconds to microseconds) when the pin and peripheral clock
//! support them. Mechanical button bounce typically lasts much longer (milliseconds) and
//! requires software debouncing to avoid duplicate press reports.
//!
//! Boards without hardware glitch-filter resources should use
//! [`GlitchFilterCapability::NONE`] so callers never assume unsupported hardware exists.

/// What software simulation cannot verify about physical GPIO glitch filtering.
pub const HARDWARE_SIMULATION_LIMITATIONS: &str =
    "Software simulation cannot verify silicon Schmitt-trigger voltage thresholds, \
analog RC rise/fall times, PVT (process/voltage/temperature) drift, or real \
peripheral clock gating during deep-sleep wakeup.";

/// Board-level hardware glitch filter capability descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlitchFilterCapability {
    /// Whether this board exposes a hardware GPIO glitch filter.
    pub supported: bool,
    /// Number of hardware glitch-filter channels available on the board.
    pub max_channels: u8,
    /// Minimum configurable glitch rejection window in nanoseconds.
    pub min_window_ns: u64,
    /// Maximum configurable glitch rejection window in nanoseconds.
    pub max_window_ns: u64,
    /// Whether the hardware filter requires an active peripheral/APB clock.
    pub requires_apb_clock: bool,
}

impl GlitchFilterCapability {
    /// Descriptor for boards with no hardware glitch filter.
    pub const NONE: Self = Self {
        supported: false,
        max_channels: 0,
        min_window_ns: 0,
        max_window_ns: 0,
        requires_apb_clock: false,
    };

    /// Validates whether a hardware glitch filter can be enabled under the given
    /// pin, clock, and window conditions.
    pub const fn validate(
        &self,
        pin_supported: bool,
        clock_active: bool,
        window_ns: u64,
    ) -> Result<(), FilterConfigError> {
        if !self.supported || self.max_channels == 0 {
            return Err(FilterConfigError::UnsupportedByBoard);
        }
        if !pin_supported {
            return Err(FilterConfigError::PinUnsupported);
        }
        if self.requires_apb_clock && !clock_active {
            return Err(FilterConfigError::ClockInactive);
        }
        if window_ns < self.min_window_ns || window_ns > self.max_window_ns {
            return Err(FilterConfigError::WindowOutOfRange {
                requested_ns: window_ns,
                min_ns: self.min_window_ns,
                max_ns: self.max_window_ns,
            });
        }
        Ok(())
    }
}

/// Errors returned when validating hardware glitch-filter configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterConfigError {
    /// The board has no hardware glitch filter resources.
    UnsupportedByBoard,
    /// The target GPIO pin does not support glitch filtering.
    PinUnsupported,
    /// The required peripheral/APB clock is inactive (e.g. during deep sleep).
    ClockInactive,
    /// Requested glitch window falls outside the hardware bounds.
    WindowOutOfRange {
        requested_ns: u64,
        min_ns: u64,
        max_ns: u64,
    },
}

/// Configuration for the two-layer input filter pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputFilterConfig {
    /// Layer 1: hardware glitch rejection window in nanoseconds (`0` disables).
    pub glitch_window_ns: u64,
    /// Layer 2: software mechanical debounce window in nanoseconds (`0` disables).
    pub debounce_ns: u64,
    /// Explicit bypass toggle for the hardware glitch filter layer.
    pub bypass_glitch: bool,
    /// Explicit bypass toggle for the software debounce layer.
    pub bypass_debounce: bool,
}

impl InputFilterConfig {
    /// Creates a pipeline config with both layers enabled.
    pub const fn new(glitch_window_ns: u64, debounce_ns: u64) -> Self {
        Self {
            glitch_window_ns,
            debounce_ns,
            bypass_glitch: false,
            bypass_debounce: false,
        }
    }

    /// Creates a pure bypass config for A/B comparison against filtered input.
    pub const fn bypass() -> Self {
        Self {
            glitch_window_ns: 0,
            debounce_ns: 0,
            bypass_glitch: true,
            bypass_debounce: true,
        }
    }
}

/// Classification of synthetic or recorded input waveforms for acceptance/latency comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSignalKind {
    /// Short electrical spike below the hardware glitch window.
    Glitch,
    /// Clean mechanical press exceeding both glitch and debounce windows.
    ValidShortPress,
    /// Repeated contact chatter within the debounce window.
    SustainedBounce,
    /// Rising edge occurring when peripheral clock may be inactive (e.g. wakeup).
    WakeEdge,
}

/// A timestamped logical button level sample (`pressed = true` after active-low/high normalization).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputSample {
    pub timestamp_ns: u64,
    pub pressed: bool,
}

/// Accepted press report emitted at most once per press cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEventReport {
    /// Timestamp when the press edge was accepted.
    pub timestamp_ns: u64,
    /// Delay from the first raw rising edge of the cycle to acceptance.
    pub latency_ns: u64,
    /// Timestamp of the raw rising edge that started this press cycle.
    pub source_edge_ns: u64,
}

/// Aggregate counters returned by [`compare_bypass_vs_filtered`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FilterSummary {
    /// Number of accepted press events emitted.
    pub accepted_count: u64,
    /// Number of short pulses rejected by Layer 1 (hardware glitch filter).
    pub rejected_glitch_count: u64,
    /// Latency in nanoseconds of the first accepted press event, if any.
    pub first_latency_ns: Option<u64>,
}

/// Stateful two-layer input filter separating hardware glitch rejection (Layer 1)
/// from software mechanical debounce (Layer 2).
#[derive(Debug, Clone, Copy)]
pub struct InputFilterPipeline {
    glitch_enabled: bool,
    glitch_window_ns: u64,
    debounce_enabled: bool,
    debounce_ns: u64,

    // Layer 1 state
    glitch_candidate_pressed: bool,
    glitch_candidate_since_ns: u64,
    glitch_stable_pressed: bool,

    // Layer 2 state
    debounce_candidate_pressed: bool,
    debounce_candidate_since_ns: u64,
    reported_pressed: bool,
    cycle_first_raw_edge_ns: Option<u64>,

    // Diagnostics
    accepted_count: u64,
    rejected_glitch_count: u64,
    first_latency_ns: Option<u64>,
}

impl InputFilterPipeline {
    /// Builds a pipeline from the requested config and board capability.
    ///
    /// If the hardware glitch filter cannot be validated (unsupported board/pin, inactive clock,
    /// or out-of-range window), Layer 1 is automatically bypassed rather than assuming hardware
    /// support exists.
    pub const fn new(
        config: InputFilterConfig,
        capability: GlitchFilterCapability,
        pin_supported: bool,
        clock_active: bool,
    ) -> Self {
        let glitch_enabled = !config.bypass_glitch
            && config.glitch_window_ns > 0
            && capability
                .validate(pin_supported, clock_active, config.glitch_window_ns)
                .is_ok();
        let debounce_enabled = !config.bypass_debounce && config.debounce_ns > 0;

        Self {
            glitch_enabled,
            glitch_window_ns: config.glitch_window_ns,
            debounce_enabled,
            debounce_ns: config.debounce_ns,
            glitch_candidate_pressed: false,
            glitch_candidate_since_ns: 0,
            glitch_stable_pressed: false,
            debounce_candidate_pressed: false,
            debounce_candidate_since_ns: 0,
            reported_pressed: false,
            cycle_first_raw_edge_ns: None,
            accepted_count: 0,
            rejected_glitch_count: 0,
            first_latency_ns: None,
        }
    }

    /// Returns whether Layer 1 (hardware glitch filter) is active.
    pub const fn is_glitch_filter_active(&self) -> bool {
        self.glitch_enabled
    }

    /// Returns whether Layer 2 (software debounce) is active.
    pub const fn is_debounce_active(&self) -> bool {
        self.debounce_enabled
    }

    /// Returns the accumulated diagnostic summary.
    pub const fn summary(&self) -> FilterSummary {
        FilterSummary {
            accepted_count: self.accepted_count,
            rejected_glitch_count: self.rejected_glitch_count,
            first_latency_ns: self.first_latency_ns,
        }
    }

    /// Feeds one timestamped logical level sample through Layer 1 and Layer 2.
    ///
    /// Emits `Some(InputEventReport)` at most once per rising press cycle.
    pub fn feed(&mut self, sample: InputSample) -> Option<InputEventReport> {
        let ts = sample.timestamp_ns;

        if sample.pressed && !self.reported_pressed && self.cycle_first_raw_edge_ns.is_none() {
            self.cycle_first_raw_edge_ns = Some(ts);
        }

        // Layer 1: hardware glitch filter
        let post_glitch = if !self.glitch_enabled {
            self.glitch_stable_pressed = sample.pressed;
            sample.pressed
        } else if sample.pressed != self.glitch_candidate_pressed {
            // If we were tracking a candidate pulse that did not last long enough, count rejection.
            if self.glitch_candidate_pressed && !self.glitch_stable_pressed {
                self.rejected_glitch_count = self.rejected_glitch_count.saturating_add(1);
            }
            self.glitch_candidate_pressed = sample.pressed;
            self.glitch_candidate_since_ns = ts;
            self.glitch_stable_pressed
        } else {
            if ts.saturating_sub(self.glitch_candidate_since_ns) >= self.glitch_window_ns {
                self.glitch_stable_pressed = self.glitch_candidate_pressed;
            }
            self.glitch_stable_pressed
        };

        // Layer 2: software mechanical debounce
        let debounced = if !self.debounce_enabled {
            post_glitch
        } else if post_glitch != self.debounce_candidate_pressed {
            self.debounce_candidate_pressed = post_glitch;
            self.debounce_candidate_since_ns = ts;
            self.reported_pressed
        } else if ts.saturating_sub(self.debounce_candidate_since_ns) >= self.debounce_ns {
            self.debounce_candidate_pressed
        } else {
            self.reported_pressed
        };

        if debounced && !self.reported_pressed {
            self.reported_pressed = true;
            let source_edge_ns = self.cycle_first_raw_edge_ns.unwrap_or(ts);
            let latency_ns = ts.saturating_sub(source_edge_ns);
            self.accepted_count = self.accepted_count.saturating_add(1);
            if self.first_latency_ns.is_none() {
                self.first_latency_ns = Some(latency_ns);
            }
            return Some(InputEventReport {
                timestamp_ns: ts,
                latency_ns,
                source_edge_ns,
            });
        }

        if !debounced && self.reported_pressed {
            self.reported_pressed = false;
            self.cycle_first_raw_edge_ns = None;
        }

        // If Layer 1 rejected a glitch while idle, clear the cycle edge timestamp.
        if !post_glitch && !sample.pressed && !self.reported_pressed {
            self.cycle_first_raw_edge_ns = None;
        }

        None
    }
}

/// Runs the same input trace through a pure bypass pipeline and a configured pipeline
/// to compare acceptance counts, glitch rejections, and latency side by side.
pub fn compare_bypass_vs_filtered(
    samples: &[InputSample],
    config: InputFilterConfig,
    capability: GlitchFilterCapability,
    pin_supported: bool,
    clock_active: bool,
) -> (FilterSummary, FilterSummary) {
    let mut bypass = InputFilterPipeline::new(
        InputFilterConfig::bypass(),
        capability,
        pin_supported,
        clock_active,
    );
    let mut filtered = InputFilterPipeline::new(config, capability, pin_supported, clock_active);

    for &sample in samples {
        let _ = bypass.feed(sample);
        let _ = filtered.feed(sample);
    }

    (bypass.summary(), filtered.summary())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ESP32C3_LIKE: GlitchFilterCapability = GlitchFilterCapability {
        supported: true,
        max_channels: 8,
        min_window_ns: 1_000,
        max_window_ns: 1_000_000,
        requires_apb_clock: true,
    };

    #[test]
    fn capability_validation_rejects_unsupported_board_pin_clock_and_window() {
        assert_eq!(
            GlitchFilterCapability::NONE.validate(true, true, 10_000),
            Err(FilterConfigError::UnsupportedByBoard)
        );
        assert_eq!(
            ESP32C3_LIKE.validate(false, true, 10_000),
            Err(FilterConfigError::PinUnsupported)
        );
        assert_eq!(
            ESP32C3_LIKE.validate(true, false, 10_000),
            Err(FilterConfigError::ClockInactive)
        );
        assert_eq!(
            ESP32C3_LIKE.validate(true, true, 500),
            Err(FilterConfigError::WindowOutOfRange {
                requested_ns: 500,
                min_ns: 1_000,
                max_ns: 1_000_000,
            })
        );
        assert_eq!(ESP32C3_LIKE.validate(true, true, 10_000), Ok(()));
    }

    #[test]
    fn glitch_rejected_by_hw_filter_but_accepted_in_bypass() {
        let samples = [
            InputSample { timestamp_ns: 0, pressed: false },
            InputSample { timestamp_ns: 1_000, pressed: true },
            InputSample { timestamp_ns: 2_000, pressed: true },
            InputSample { timestamp_ns: 5_000, pressed: false }, // 4 us pulse < 10 us window
        ];
        let cfg = InputFilterConfig::new(10_000, 5_000_000);
        let (bypass, filtered) =
            compare_bypass_vs_filtered(&samples, cfg, ESP32C3_LIKE, true, true);

        assert_eq!(bypass.accepted_count, 1);
        assert_eq!(bypass.first_latency_ns, Some(0));
        assert_eq!(filtered.accepted_count, 0);
        assert_eq!(filtered.rejected_glitch_count, 1);
        assert_eq!(filtered.first_latency_ns, None);
    }

    #[test]
    fn valid_short_press_accepted_once_with_expected_latency() {
        let samples = [
            InputSample { timestamp_ns: 0, pressed: false },
            InputSample { timestamp_ns: 1_000_000, pressed: true },
            InputSample { timestamp_ns: 1_010_000, pressed: true }, // passes 10 us glitch
            InputSample { timestamp_ns: 11_010_000, pressed: true }, // passes 10 ms debounce
            InputSample { timestamp_ns: 15_000_000, pressed: true }, // held: no duplicate
            InputSample { timestamp_ns: 20_000_000, pressed: false },
            InputSample { timestamp_ns: 35_000_000, pressed: false },
        ];
        let cfg = InputFilterConfig::new(10_000, 10_000_000);
        let (bypass, filtered) =
            compare_bypass_vs_filtered(&samples, cfg, ESP32C3_LIKE, true, true);

        assert_eq!(bypass.accepted_count, 1);
        assert_eq!(bypass.first_latency_ns, Some(0));
        assert_eq!(filtered.accepted_count, 1);
        assert_eq!(filtered.first_latency_ns, Some(10_010_000));
    }

    #[test]
    fn sustained_bounce_reports_once_with_debounce_enabled() {
        let samples = [
            InputSample { timestamp_ns: 0, pressed: false },
            InputSample { timestamp_ns: 1_000_000, pressed: true },
            InputSample { timestamp_ns: 1_500_000, pressed: false },
            InputSample { timestamp_ns: 2_000_000, pressed: true },
            InputSample { timestamp_ns: 2_500_000, pressed: false },
            InputSample { timestamp_ns: 3_000_000, pressed: true },
            InputSample { timestamp_ns: 3_010_000, pressed: true },
            InputSample { timestamp_ns: 14_000_000, pressed: true },
            InputSample { timestamp_ns: 15_000_000, pressed: true },
        ];
        let cfg = InputFilterConfig::new(10_000, 10_000_000);
        let (bypass, filtered) =
            compare_bypass_vs_filtered(&samples, cfg, ESP32C3_LIKE, true, true);

        // Bypass sees every bounce rising edge.
        assert_eq!(bypass.accepted_count, 3);
        // Two-layer pipeline collapses chatter into one press event.
        assert_eq!(filtered.accepted_count, 1);
    }

    #[test]
    fn wake_edge_bypasses_hw_glitch_when_clock_inactive() {
        let cfg = InputFilterConfig::new(10_000, 10_000_000);
        let pipeline = InputFilterPipeline::new(cfg, ESP32C3_LIKE, true, false);
        assert!(!pipeline.is_glitch_filter_active());
        assert!(pipeline.is_debounce_active());
        assert!(!HARDWARE_SIMULATION_LIMITATIONS.is_empty());
    }
}
