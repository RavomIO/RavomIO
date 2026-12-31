//! Per-task stack high-watermark (HWM) and headroom reporting.
//!
//! Designed for `#![no_std]` targets without heap allocation. Distinguishes
//! measured RTOS thread stacks, bare-metal main stacks, and interrupt stacks,
//! and represents unmeasurable stacks explicitly rather than filling zeroes.

/// Logical task role tracked in a stack high-watermark report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum StackRole {
    /// UI rendering / flush task.
    Render,
    /// Input polling / event dispatch task.
    Input,
    /// Communication / bus / telemetry task.
    Comms,
    /// Interrupt / exception stack.
    Isr,
}

impl StackRole {
    /// All standard roles tracked by default.
    pub const ALL: [Self; 4] = [Self::Render, Self::Input, Self::Comms, Self::Isr];

    /// Stable index in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Render => 0,
            Self::Input => 1,
            Self::Comms => 2,
            Self::Isr => 3,
        }
    }
}

/// Origin of a stack measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum StackSource {
    /// RTOS thread analyzer / thread stack watermark.
    RtosThread,
    /// Bare-metal main stack (e.g. painted pattern scan).
    BareMetalMain,
    /// Dedicated interrupt / exception stack.
    InterruptStack,
}

/// Measured stack usage or explicit unmeasurable marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum StackMeasurement {
    /// Peak bytes observed within the reserved stack size.
    Measured {
        /// Peak used bytes observed during the sampling window.
        peak_bytes: u32,
        /// Reserved stack size in bytes (from budget/link manifest).
        reserved_bytes: u32,
    },
    /// Stack cannot be observed on the current target or build.
    Unmeasurable,
}

/// Headroom alert thresholds in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct StackThreshold {
    /// Warn when remaining headroom is at or below this many bytes.
    pub warn_headroom_bytes: u32,
    /// Critical when remaining headroom is at or below this many bytes (or overflowed).
    pub critical_headroom_bytes: u32,
}

/// Alert level derived from a stack sample and [`StackThreshold`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum StackAlert {
    /// Headroom is above the warning threshold.
    Ok,
    /// Stack could not be measured (never treated as zero usage).
    Unknown,
    /// Headroom is at or below the warning threshold.
    Warn,
    /// Headroom is at or below the critical threshold, or peak exceeded reserved size.
    Critical,
}

/// A single role's stack sample inside a reporting window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct StackSample {
    /// Task or interrupt role.
    pub role: StackRole,
    /// Measurement source.
    pub source: StackSource,
    /// Measured peak/reserved pair or explicit [`StackMeasurement::Unmeasurable`].
    pub measurement: StackMeasurement,
}

impl StackSample {
    /// Peak used bytes, or `None` when unmeasurable.
    #[must_use]
    pub const fn peak_bytes(&self) -> Option<u32> {
        match self.measurement {
            StackMeasurement::Measured { peak_bytes, .. } => Some(peak_bytes),
            StackMeasurement::Unmeasurable => None,
        }
    }

    /// Remaining headroom bytes (`reserved - peak`), or `None` when unmeasurable.
    #[must_use]
    pub const fn headroom_bytes(&self) -> Option<u32> {
        match self.measurement {
            StackMeasurement::Measured {
                peak_bytes,
                reserved_bytes,
            } => Some(reserved_bytes.saturating_sub(peak_bytes)),
            StackMeasurement::Unmeasurable => None,
        }
    }

    /// Whether the observed peak exceeded the reserved budget.
    #[must_use]
    pub const fn is_overflowed(&self) -> bool {
        match self.measurement {
            StackMeasurement::Measured {
                peak_bytes,
                reserved_bytes,
            } => peak_bytes > reserved_bytes,
            StackMeasurement::Unmeasurable => false,
        }
    }

    /// Evaluate the alert level against `threshold`.
    #[must_use]
    pub const fn evaluate_alert(&self, threshold: StackThreshold) -> StackAlert {
        match self.measurement {
            StackMeasurement::Unmeasurable => StackAlert::Unknown,
            StackMeasurement::Measured {
                peak_bytes,
                reserved_bytes,
            } => {
                if peak_bytes > reserved_bytes {
                    StackAlert::Critical
                } else {
                    let headroom = reserved_bytes - peak_bytes;
                    if headroom <= threshold.critical_headroom_bytes {
                        StackAlert::Critical
                    } else if headroom <= threshold.warn_headroom_bytes {
                        StackAlert::Warn
                    } else {
                        StackAlert::Ok
                    }
                }
            }
        }
    }
}

/// Fixed-size sampling window report covering the 4 standard [`StackRole`] slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackWindowReport {
    /// Inclusive window start timestamp in milliseconds.
    pub window_start_ms: u64,
    /// Inclusive window end timestamp in milliseconds.
    pub window_end_ms: u64,
    /// Per-role samples indexed by [`StackRole::index`].
    pub samples: [Option<StackSample>; 4],
}

impl StackWindowReport {
    /// Create an empty report for the given sampling window.
    #[must_use]
    pub const fn new(window_start_ms: u64, window_end_ms: u64) -> Self {
        Self {
            window_start_ms,
            window_end_ms,
            samples: [None; 4],
        }
    }

    /// Duration of the sampling window in milliseconds.
    #[must_use]
    pub const fn window_duration_ms(&self) -> u64 {
        self.window_end_ms.saturating_sub(self.window_start_ms)
    }

    /// Record or merge a sample for its role.
    ///
    /// When both existing and incoming samples are measured, keeps the higher peak.
    pub fn record(&mut self, sample: StackSample) {
        let idx = sample.role.index();
        match (self.samples[idx], sample.measurement) {
            (
                Some(StackSample {
                    measurement:
                        StackMeasurement::Measured {
                            peak_bytes: prev_peak,
                            reserved_bytes: prev_reserved,
                        },
                    ..
                }),
                StackMeasurement::Measured {
                    peak_bytes,
                    reserved_bytes,
                },
            ) => {
                self.samples[idx] = Some(StackSample {
                    role: sample.role,
                    source: sample.source,
                    measurement: StackMeasurement::Measured {
                        peak_bytes: prev_peak.max(peak_bytes),
                        reserved_bytes: prev_reserved.max(reserved_bytes),
                    },
                });
            }
            _ => {
                self.samples[idx] = Some(sample);
            }
        }
    }

    /// Number of standard roles that are missing or marked [`StackMeasurement::Unmeasurable`].
    #[must_use]
    pub fn uncovered_count(&self) -> usize {
        self.samples
            .iter()
            .filter(|slot| {
                !matches!(
                    slot,
                    Some(StackSample {
                        measurement: StackMeasurement::Measured { .. },
                        ..
                    })
                )
            })
            .count()
    }

    /// Peak used bytes for a role, or `None` if missing/unmeasurable.
    #[must_use]
    pub fn peak_for(&self, role: StackRole) -> Option<u32> {
        self.samples[role.index()].and_then(|s| s.peak_bytes())
    }

    /// Remaining headroom bytes for a role, or `None` if missing/unmeasurable.
    #[must_use]
    pub fn headroom_for(&self, role: StackRole) -> Option<u32> {
        self.samples[role.index()].and_then(|s| s.headroom_bytes())
    }

    /// Highest severity alert across all roles in the report.
    #[must_use]
    pub fn worst_alert(&self, threshold: StackThreshold) -> StackAlert {
        let mut worst = StackAlert::Ok;
        for slot in self.samples {
            let alert = match slot {
                Some(sample) => sample.evaluate_alert(threshold),
                None => StackAlert::Unknown,
            };
            if alert > worst {
                worst = alert;
            }
        }
        worst
    }
}

/// Measure peak used bytes on a downward-growing stack painted with `paint`.
///
/// Scans from index `0` (lowest address / stack limit) upward to find the first
/// byte differing from `paint`, and returns the number of bytes from that point
/// to the end of the slice.
#[must_use]
pub fn measure_painted_stack(stack: &[u8], paint: u8) -> u32 {
    let unused = stack.iter().take_while(|&&b| b == paint).count();
    let used = stack.len().saturating_sub(unused);
    u32::try_from(used).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn painted_stack_scan() {
        let mut buf = [0xA5u8; 64];
        assert_eq!(measure_painted_stack(&buf, 0xA5), 0);

        buf[48] = 0x11;
        assert_eq!(measure_painted_stack(&buf, 0xA5), 16);

        buf[0] = 0xFF;
        assert_eq!(measure_painted_stack(&buf, 0xA5), 64);

        assert_eq!(measure_painted_stack(&[], 0xA5), 0);
    }

    #[test]
    fn unmeasurable_stack_is_never_zero() {
        let sample = StackSample {
            role: StackRole::Comms,
            source: StackSource::RtosThread,
            measurement: StackMeasurement::Unmeasurable,
        };
        assert_eq!(sample.peak_bytes(), None);
        assert_eq!(sample.headroom_bytes(), None);
        assert!(!sample.is_overflowed());

        let threshold = StackThreshold {
            warn_headroom_bytes: 512,
            critical_headroom_bytes: 128,
        };
        assert_eq!(sample.evaluate_alert(threshold), StackAlert::Unknown);
    }

    #[test]
    fn threshold_alerts_and_overflow() {
        let threshold = StackThreshold {
            warn_headroom_bytes: 512,
            critical_headroom_bytes: 128,
        };

        let ok = StackSample {
            role: StackRole::Render,
            source: StackSource::RtosThread,
            measurement: StackMeasurement::Measured {
                peak_bytes: 1024,
                reserved_bytes: 2048,
            },
        };
        assert_eq!(ok.headroom_bytes(), Some(1024));
        assert_eq!(ok.evaluate_alert(threshold), StackAlert::Ok);

        let warn = StackSample {
            role: StackRole::Input,
            source: StackSource::BareMetalMain,
            measurement: StackMeasurement::Measured {
                peak_bytes: 1600,
                reserved_bytes: 2048,
            },
        };
        assert_eq!(warn.headroom_bytes(), Some(448));
        assert_eq!(warn.evaluate_alert(threshold), StackAlert::Warn);

        let crit = StackSample {
            role: StackRole::Isr,
            source: StackSource::InterruptStack,
            measurement: StackMeasurement::Measured {
                peak_bytes: 960,
                reserved_bytes: 1024,
            },
        };
        assert_eq!(crit.evaluate_alert(threshold), StackAlert::Critical);

        let overflow = StackSample {
            role: StackRole::Render,
            source: StackSource::RtosThread,
            measurement: StackMeasurement::Measured {
                peak_bytes: 2100,
                reserved_bytes: 2048,
            },
        };
        assert!(overflow.is_overflowed());
        assert_eq!(overflow.headroom_bytes(), Some(0));
        assert_eq!(overflow.evaluate_alert(threshold), StackAlert::Critical);
    }

    #[test]
    fn window_report_tracks_peaks_and_uncovered_roles() {
        let mut report = StackWindowReport::new(100, 1100);
        assert_eq!(report.window_duration_ms(), 1000);
        assert_eq!(report.uncovered_count(), 4);

        report.record(StackSample {
            role: StackRole::Render,
            source: StackSource::RtosThread,
            measurement: StackMeasurement::Measured {
                peak_bytes: 900,
                reserved_bytes: 2048,
            },
        });
        report.record(StackSample {
            role: StackRole::Render,
            source: StackSource::RtosThread,
            measurement: StackMeasurement::Measured {
                peak_bytes: 1400,
                reserved_bytes: 2048,
            },
        });
        report.record(StackSample {
            role: StackRole::Comms,
            source: StackSource::RtosThread,
            measurement: StackMeasurement::Unmeasurable,
        });

        assert_eq!(report.peak_for(StackRole::Render), Some(1400));
        assert_eq!(report.headroom_for(StackRole::Render), Some(648));
        assert_eq!(report.peak_for(StackRole::Comms), None);
        assert_eq!(report.peak_for(StackRole::Input), None);
        assert_eq!(report.uncovered_count(), 3);

        let threshold = StackThreshold {
            warn_headroom_bytes: 512,
            critical_headroom_bytes: 128,
        };
        assert_eq!(report.worst_alert(threshold), StackAlert::Unknown);
    }
}
