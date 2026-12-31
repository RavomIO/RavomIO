//! Offline per-interaction energy integration and baseline subtraction.
//!
//! All data produced by the unit tests and examples in this module are
//! **offline analysis / synthetic data** (no physical board power-meter
//! measurement is performed). Host-simulated and board-measured runs are
//! explicitly tagged via [`EnergySource`].

/// Provenance of a power trace so host simulation and board measurements stay separated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnergySource {
    /// Synthetic data used for offline analysis and unit verification.
    OfflineSynthetic,
    /// Host simulator estimate (not a physical power measurement).
    HostSimulated,
    /// Physical board power-meter measurement.
    BoardMeasured,
}

/// Fixed experimental conditions required for apples-to-apples energy comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestConditions {
    /// Display backlight brightness in percent (`0..=100`).
    pub brightness_pct: u8,
    /// Target interaction window duration in milliseconds.
    pub duration_ms: u64,
    /// Nominal supply rail voltage in millivolts.
    pub supply_mv: u32,
}

impl TestConditions {
    /// Returns `true` when brightness, duration, and supply voltage all match.
    #[inline]
    pub const fn matches(&self, other: &Self) -> bool {
        self.brightness_pct == other.brightness_pct
            && self.duration_ms == other.duration_ms
            && self.supply_mv == other.supply_mv
    }
}

/// A single timestamped current/voltage sample.
///
/// Timestamps are expected to be aligned/calibrated in microseconds (e.g. via #92 clock sync).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerSample {
    /// Calibrated timestamp in microseconds.
    pub timestamp_us: u64,
    /// Instantaneous current in microamperes (µA).
    pub current_ua: u64,
    /// Instantaneous voltage in millivolts (mV).
    pub voltage_mv: u32,
}

impl PowerSample {
    /// Instantaneous power in nanowatts (nW): `µA * mV = 10^-9 W`.
    #[inline]
    pub const fn power_nw(&self) -> u128 {
        (self.current_ua as u128) * (self.voltage_mv as u128)
    }
}

/// Errors returned when a power trace is invalid for integration or comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnergyIntegralError {
    /// Fewer than 2 samples were provided.
    InsufficientSamples,
    /// Consecutive timestamps are not strictly increasing.
    NonMonotonicTimestamp { prev_us: u64, cur_us: u64 },
    /// A sampling gap exceeded `max_gap_us`, marking the segment invalid.
    SamplingGap {
        prev_us: u64,
        cur_us: u64,
        max_gap_us: u64,
    },
    /// Compared runs did not share identical [`TestConditions`].
    ConditionMismatch,
}

/// Decomposed energy result in nanojoules (nJ) for a single interaction window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnergyBreakdown {
    pub source: EnergySource,
    pub conditions: TestConditions,
    /// Integrated window duration in microseconds.
    pub duration_us: u64,
    /// Total integrated energy in nanojoules (nJ).
    pub total_energy_nj: u128,
    /// Standby baseline energy over the same window in nanojoules (nJ).
    pub baseline_energy_nj: u128,
    /// Backlight energy over the same window in nanojoules (nJ).
    pub backlight_energy_nj: u128,
    /// Net interaction energy (`total - baseline - backlight`) in nanojoules (nJ).
    pub net_interaction_energy_nj: i128,
}

#[inline]
const fn nw_us_to_nj_rounded(power_nw: u128, duration_us: u64) -> u128 {
    // 1 nW * 1 µs = 10^-15 J = 1 fJ; 1 nJ = 10^6 fJ.
    let fj = power_nw * (duration_us as u128);
    (fj + 500_000) / 1_000_000
}

/// Integrates timestamped power samples using the trapezoidal rule.
///
/// Returns `(duration_us, total_energy_nj)`. Any gap larger than `max_gap_us`
/// invalidates the trace and returns [`EnergyIntegralError::SamplingGap`].
pub fn integrate_trapezoidal_nj(
    samples: &[PowerSample],
    max_gap_us: u64,
) -> Result<(u64, u128), EnergyIntegralError> {
    if samples.len() < 2 {
        return Err(EnergyIntegralError::InsufficientSamples);
    }

    let mut energy_fj_x2: u128 = 0;
    for pair in samples.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if b.timestamp_us <= a.timestamp_us {
            return Err(EnergyIntegralError::NonMonotonicTimestamp {
                prev_us: a.timestamp_us,
                cur_us: b.timestamp_us,
            });
        }
        let dt_us = b.timestamp_us - a.timestamp_us;
        if dt_us > max_gap_us {
            return Err(EnergyIntegralError::SamplingGap {
                prev_us: a.timestamp_us,
                cur_us: b.timestamp_us,
                max_gap_us,
            });
        }
        let sum_nw = a.power_nw() + b.power_nw();
        energy_fj_x2 = energy_fj_x2.saturating_add(sum_nw.saturating_mul(dt_us as u128));
    }

    let duration_us = samples[samples.len() - 1].timestamp_us - samples[0].timestamp_us;
    // Divide by 2 for trapezoidal average and by 10^6 to convert fJ -> nJ.
    let total_energy_nj = (energy_fj_x2 + 1_000_000) / 2_000_000;
    Ok((duration_us, total_energy_nj))
}

/// Computes total, standby baseline, backlight, and net interaction energy.
pub fn compute_interaction_energy(
    source: EnergySource,
    conditions: TestConditions,
    total_samples: &[PowerSample],
    baseline_power_nw: u128,
    backlight_power_nw: u128,
    max_gap_us: u64,
) -> Result<EnergyBreakdown, EnergyIntegralError> {
    let (duration_us, total_energy_nj) = integrate_trapezoidal_nj(total_samples, max_gap_us)?;
    let baseline_energy_nj = nw_us_to_nj_rounded(baseline_power_nw, duration_us);
    let backlight_energy_nj = nw_us_to_nj_rounded(backlight_power_nw, duration_us);
    let net_interaction_energy_nj = (total_energy_nj as i128)
        - (baseline_energy_nj as i128)
        - (backlight_energy_nj as i128);

    Ok(EnergyBreakdown {
        source,
        conditions,
        duration_us,
        total_energy_nj,
        baseline_energy_nj,
        backlight_energy_nj,
        net_interaction_energy_nj,
    })
}

/// Returns `after.net_interaction_energy_nj - before.net_interaction_energy_nj`
/// after verifying both runs used identical [`TestConditions`].
pub fn compare_breakdowns(
    before: &EnergyBreakdown,
    after: &EnergyBreakdown,
) -> Result<i128, EnergyIntegralError> {
    if !before.conditions.matches(&after.conditions) {
        return Err(EnergyIntegralError::ConditionMismatch);
    }
    Ok(after.net_interaction_energy_nj - before.net_interaction_energy_nj)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_COND: TestConditions = TestConditions {
        brightness_pct: 50,
        duration_ms: 1_000,
        supply_mv: 3_300,
    };

    #[test]
    fn constant_power_integral_units() {
        // 10 mA (10_000 uA) * 3.3 V (3_300 mV) = 33 mW = 33_000_000 nW.
        // Over 1 second (1_000_000 us) => 33 mJ = 33_000_000 nJ.
        let samples = [
            PowerSample {
                timestamp_us: 0,
                current_ua: 10_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 500_000,
                current_ua: 10_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 1_000_000,
                current_ua: 10_000,
                voltage_mv: 3_300,
            },
        ];

        let (duration_us, total_nj) = integrate_trapezoidal_nj(&samples, 600_000).unwrap();
        assert_eq!(duration_us, 1_000_000);
        assert_eq!(total_nj, 33_000_000);
    }

    #[test]
    fn pulse_integral_and_baseline_subtraction() {
        // Synthetic 10 ms trace at 3.3 V sampled every 2 ms.
        // Baseline = 1 mA (3.3 mW), backlight = 2 mA (6.6 mW).
        // At t = 4 ms a single sample spikes to 10 mA (33 mW); trapezoidal area of
        // the triangle above 1 mA is 0.5 * (4 ms) * (9 mA * 3.3 V) = 59_400 nJ.
        let samples = [
            PowerSample {
                timestamp_us: 0,
                current_ua: 3_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 2_000,
                current_ua: 3_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 4_000,
                current_ua: 12_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 6_000,
                current_ua: 3_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 8_000,
                current_ua: 3_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 10_000,
                current_ua: 3_000,
                voltage_mv: 3_300,
            },
        ];

        let cond = TestConditions {
            brightness_pct: 50,
            duration_ms: 10,
            supply_mv: 3_300,
        };
        let baseline_nw = 1_000 * 3_300;
        let backlight_nw = 2_000 * 3_300;

        let breakdown = compute_interaction_energy(
            EnergySource::OfflineSynthetic,
            cond,
            &samples,
            baseline_nw,
            backlight_nw,
            3_000,
        )
        .unwrap();

        assert_eq!(breakdown.source, EnergySource::OfflineSynthetic);
        assert_eq!(breakdown.duration_us, 10_000);
        assert_eq!(breakdown.baseline_energy_nj, 33_000);
        assert_eq!(breakdown.backlight_energy_nj, 66_000);
        assert_eq!(breakdown.net_interaction_energy_nj, 59_400);
        assert_eq!(breakdown.total_energy_nj, 33_000 + 66_000 + 59_400);
    }

    #[test]
    fn missing_sampling_gap_is_rejected() {
        let samples = [
            PowerSample {
                timestamp_us: 0,
                current_ua: 5_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 1_000,
                current_ua: 5_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 10_000,
                current_ua: 5_000,
                voltage_mv: 3_300,
            },
        ];

        let err = integrate_trapezoidal_nj(&samples, 2_000).unwrap_err();
        assert_eq!(
            err,
            EnergyIntegralError::SamplingGap {
                prev_us: 1_000,
                cur_us: 10_000,
                max_gap_us: 2_000,
            }
        );
    }

    #[test]
    fn non_monotonic_timestamp_is_rejected() {
        let samples = [
            PowerSample {
                timestamp_us: 5_000,
                current_ua: 5_000,
                voltage_mv: 3_300,
            },
            PowerSample {
                timestamp_us: 5_000,
                current_ua: 5_000,
                voltage_mv: 3_300,
            },
        ];

        let err = integrate_trapezoidal_nj(&samples, 10_000).unwrap_err();
        assert_eq!(
            err,
            EnergyIntegralError::NonMonotonicTimestamp {
                prev_us: 5_000,
                cur_us: 5_000,
            }
        );
    }

    #[test]
    fn compare_requires_matching_conditions() {
        let before = EnergyBreakdown {
            source: EnergySource::OfflineSynthetic,
            conditions: BASE_COND,
            duration_us: 1_000_000,
            total_energy_nj: 100_000,
            baseline_energy_nj: 30_000,
            backlight_energy_nj: 20_000,
            net_interaction_energy_nj: 50_000,
        };
        let mut after = before;
        after.net_interaction_energy_nj = 40_000;
        assert_eq!(compare_breakdowns(&before, &after).unwrap(), -10_000);

        after.conditions.brightness_pct = 80;
        assert_eq!(
            compare_breakdowns(&before, &after).unwrap_err(),
            EnergyIntegralError::ConditionMismatch
        );
    }
}
