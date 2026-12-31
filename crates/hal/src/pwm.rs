//! `#![no_std]` PWM frequency and duty-resolution feasibility solver for backlight drivers.
//!
//! Models fractional-divider PWM timers such as the ESP32-C3 LEDC peripheral:
//! `actual_freq_hz = (clock_hz * 256) / (2^resolution_bits * divider_q8)`.

/// Input constraints for searching feasible backlight PWM configurations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PwmConfig {
    /// Timer source clock frequency in Hz.
    pub clock_hz: u64,
    /// Desired PWM output frequency in Hz.
    pub target_freq_hz: u64,
    /// Maximum allowed absolute frequency error in parts per million (ppm).
    pub max_error_ppm: u32,
    /// Minimum required duty-cycle resolution in bits (inclusive, `>= 1`).
    pub min_bits: u8,
    /// Maximum allowed duty-cycle resolution in bits (inclusive, `<= 30`).
    pub max_bits: u8,
    /// Minimum fractional divider in Q8 fixed-point (`256` = `1.0`).
    pub min_div_q8: u32,
    /// Maximum fractional divider in Q8 fixed-point (e.g. `0x3_FFFF` for 10.8-bit LEDC divider).
    pub max_div_q8: u32,
}

/// A feasible `(resolution_bits, divider_q8)` combination and its actual output frequency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PwmOption {
    /// Duty-cycle resolution in bits.
    pub resolution_bits: u8,
    /// Fractional divider in Q8 fixed-point (`divider_q8 / 256.0`).
    pub divider_q8: u32,
    /// Actual PWM output frequency in Hz (truncated integer division).
    pub actual_freq_hz: u64,
    /// Absolute frequency error relative to `target_freq_hz` in ppm.
    pub error_ppm: u32,
}

impl PwmOption {
    /// Maximum valid duty counter value (`2^resolution_bits - 1`).
    #[inline]
    pub const fn max_duty(self) -> u32 {
        max_duty_for_bits(self.resolution_bits)
    }
}

/// Returns the maximum valid duty counter value (`2^resolution_bits - 1`) for `1..=30` bits.
#[inline]
pub const fn max_duty_for_bits(resolution_bits: u8) -> u32 {
    if resolution_bits == 0 {
        0
    } else if resolution_bits >= 32 {
        u32::MAX
    } else {
        (1u32 << resolution_bits) - 1
    }
}

/// Maps a brightness `level` in `0..=max_level` to a duty count in `0..=max_duty_for_bits(resolution_bits)`.
///
/// Guarantees zero brightness maps to `0`, `level >= max_level` maps to `max_duty`,
/// and the returned value never overflows the timer's resolution counter (including after a clock switch).
#[inline]
pub fn duty_for_level(level: u32, max_level: u32, resolution_bits: u8) -> u32 {
    let max_duty = max_duty_for_bits(resolution_bits);
    if level == 0 || max_level == 0 || max_duty == 0 {
        return 0;
    }
    if level >= max_level {
        return max_duty;
    }
    let scaled = (u64::from(level) * u64::from(max_duty)) / u64::from(max_level);
    scaled.min(u64::from(max_duty)) as u32
}

/// Evaluates `actual_freq_hz` and `error_ppm` for a specific `(resolution_bits, divider_q8)`.
#[inline]
fn eval_candidate(clock_hz: u64, target_freq_hz: u64, resolution_bits: u8, divider_q8: u32) -> PwmOption {
    let period = 1u128 << resolution_bits;
    let denom = period * u128::from(divider_q8);
    let actual_freq_hz = (u128::from(clock_hz) * 256u128 / denom) as u64;
    let diff = actual_freq_hz.abs_diff(target_freq_hz);
    let error_ppm = ((u128::from(diff) * 1_000_000u128) / u128::from(target_freq_hz)).min(u128::from(u32::MAX)) as u32;
    PwmOption {
        resolution_bits,
        divider_q8,
        actual_freq_hz,
        error_ppm,
    }
}

/// Finds feasible PWM `(resolution_bits, divider_q8)` combinations matching `cfg`.
///
/// Writes up to `out.len()` feasible options (at most one best divider per resolution bit width)
/// and returns the number of options written.
pub fn find_pwm_options(cfg: PwmConfig, out: &mut [PwmOption]) -> usize {
    if out.is_empty()
        || cfg.clock_hz == 0
        || cfg.target_freq_hz == 0
        || cfg.min_bits == 0
        || cfg.min_bits > cfg.max_bits
        || cfg.max_bits > 30
        || cfg.min_div_q8 == 0
        || cfg.min_div_q8 > cfg.max_div_q8
    {
        return 0;
    }

    let mut written = 0usize;
    let min_div = u128::from(cfg.min_div_q8);
    let max_div = u128::from(cfg.max_div_q8);

    for bits in cfg.min_bits..=cfg.max_bits {
        if written >= out.len() {
            break;
        }
        let period = 1u128 << bits;
        let denom = u128::from(cfg.target_freq_hz) * period;
        let raw_div = (u128::from(cfg.clock_hz) * 256u128) / denom;

        let lo_div = raw_div.clamp(min_div, max_div) as u32;
        let hi_div = raw_div.saturating_add(1).clamp(min_div, max_div) as u32;

        let opt_lo = eval_candidate(cfg.clock_hz, cfg.target_freq_hz, bits, lo_div);
        let best = if hi_div != lo_div {
            let opt_hi = eval_candidate(cfg.clock_hz, cfg.target_freq_hz, bits, hi_div);
            if opt_hi.error_ppm < opt_lo.error_ppm {
                opt_hi
            } else {
                opt_lo
            }
        } else {
            opt_lo
        };

        if best.error_ppm <= cfg.max_error_ppm {
            out[written] = best;
            written += 1;
        }
    }

    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn esp32c3_apb_cfg(target_freq_hz: u64, max_error_ppm: u32, min_bits: u8, max_bits: u8) -> PwmConfig {
        PwmConfig {
            clock_hz: 80_000_000,
            target_freq_hz,
            max_error_ppm,
            min_bits,
            max_bits,
            min_div_q8: 256,      // 1.0
            max_div_q8: 0x3_FFFF, // 10.8-bit max (~1023.996)
        }
    }

    #[test]
    fn feasible_esp32c3_5khz_finds_valid_resolutions() {
        let cfg = esp32c3_apb_cfg(5_000, 1_000, 8, 14);
        let mut opts = [PwmOption {
            resolution_bits: 0,
            divider_q8: 0,
            actual_freq_hz: 0,
            error_ppm: 0,
        }; 8];
        let count = find_pwm_options(cfg, &mut opts);
        assert!(count > 0);
        for opt in &opts[..count] {
            assert!(opt.resolution_bits >= 8 && opt.resolution_bits <= 14);
            assert!(opt.divider_q8 >= cfg.min_div_q8 && opt.divider_q8 <= cfg.max_div_q8);
            assert!(opt.error_ppm <= cfg.max_error_ppm);
        }
    }

    #[test]
    fn exact_boundary_divider_matches_zero_error() {
        // 80_000_000 / (2^10 * 16) = 4882.8125; exact example: 1_024_000 / (2^8 * 4) = 1_000 Hz
        let cfg = PwmConfig {
            clock_hz: 1_024_000,
            target_freq_hz: 1_000,
            max_error_ppm: 0,
            min_bits: 8,
            max_bits: 8,
            min_div_q8: 256,
            max_div_q8: 4 * 256,
        };
        let mut opts = [PwmOption {
            resolution_bits: 0,
            divider_q8: 0,
            actual_freq_hz: 0,
            error_ppm: 0,
        }; 1];
        let count = find_pwm_options(cfg, &mut opts);
        assert_eq!(count, 1);
        assert_eq!(opts[0].resolution_bits, 8);
        assert_eq!(opts[0].divider_q8, 4 * 256);
        assert_eq!(opts[0].actual_freq_hz, 1_000);
        assert_eq!(opts[0].error_ppm, 0);
    }

    #[test]
    fn infeasible_high_freq_and_invalid_inputs_return_zero() {
        let mut opts = [PwmOption {
            resolution_bits: 0,
            divider_q8: 0,
            actual_freq_hz: 0,
            error_ppm: 0,
        }; 4];

        // 80 MHz with 14-bit (16384) max freq is ~4882 Hz, cannot hit 50 kHz.
        assert_eq!(find_pwm_options(esp32c3_apb_cfg(50_000, 5_000, 14, 14), &mut opts), 0);

        // Zero clock or target frequency.
        let mut bad = esp32c3_apb_cfg(5_000, 5_000, 8, 12);
        bad.clock_hz = 0;
        assert_eq!(find_pwm_options(bad, &mut opts), 0);

        let mut bad = esp32c3_apb_cfg(0, 5_000, 8, 12);
        bad.target_freq_hz = 0;
        assert_eq!(find_pwm_options(bad, &mut opts), 0);
    }

    #[test]
    fn duty_for_level_never_overflows_on_zero_max_or_clock_switch() {
        // Zero and max brightness boundaries across resolutions.
        for bits in [8u8, 10, 12, 13, 14] {
            let max_duty = max_duty_for_bits(bits);
            assert_eq!(duty_for_level(0, 100, bits), 0);
            assert_eq!(duty_for_level(100, 100, bits), max_duty);
            assert_eq!(duty_for_level(255, 100, bits), max_duty);
        }

        // Simulate switching from 80 MHz (13-bit) to 40 MHz RC (10-bit) without counter overflow.
        let opts_old = {
            let mut buf = [PwmOption {
                resolution_bits: 0,
                divider_q8: 0,
                actual_freq_hz: 0,
                error_ppm: 0,
            }; 1];
            assert_eq!(find_pwm_options(esp32c3_apb_cfg(5_000, 10_000, 13, 13), &mut buf), 1);
            buf[0]
        };
        let opts_new = {
            let cfg = PwmConfig {
                clock_hz: 17_500_000,
                target_freq_hz: 5_000,
                max_error_ppm: 10_000,
                min_bits: 10,
                max_bits: 10,
                min_div_q8: 256,
                max_div_q8: 0x3_FFFF,
            };
            let mut buf = [PwmOption {
                resolution_bits: 0,
                divider_q8: 0,
                actual_freq_hz: 0,
                error_ppm: 0,
            }; 1];
            assert_eq!(find_pwm_options(cfg, &mut buf), 1);
            buf[0]
        };
        assert!(duty_for_level(100, 100, opts_old.resolution_bits) <= opts_old.max_duty());
        assert!(duty_for_level(100, 100, opts_new.resolution_bits) <= opts_new.max_duty());
        assert!(duty_for_level(50, 100, opts_new.resolution_bits) <= opts_new.max_duty());
    }
}
