//! Explicit rounding and remainder-preserving timebase conversion helpers.
//!
//! Inspired by Zephyr's clock conversion APIs, these `#![no_std]` helpers distinguish
//! [`Rounding::Floor`], [`Rounding::Ceil`], and [`Rounding::Nearest`] conversions between
//! microseconds, system ticks, and periodic frequencies, and provide [`PeriodicAccumulator`]
//! to preserve fractional tick remainders across periodic updates without long-term drift.

use core::fmt;

/// Microseconds per second.
pub const MICROS_PER_SEC: u64 = 1_000_000;

/// Error returned by timebase conversion and accumulator constructors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum TimebaseError {
    /// A divisor frequency (`tick_hz` or `target_hz`) was zero.
    ZeroFrequency,
    /// The converted value did not fit in `u64`.
    Overflow,
}

impl fmt::Display for TimebaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroFrequency => write!(f, "frequency must be non-zero"),
            Self::Overflow => write!(f, "timebase conversion overflow"),
        }
    }
}

impl core::error::Error for TimebaseError {}

/// Explicit rounding mode for cross-timebase integer conversions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Rounding {
    /// Round toward zero (truncate fractional part).
    Floor,
    /// Round away from zero (use for minimum delays so waits never fire early).
    Ceil,
    /// Round to the nearest integer (half rounds up).
    Nearest,
}

/// Compute `value * num / den` with explicit rounding and overflow checking.
pub fn scale_u64(value: u64, num: u64, den: u64, rounding: Rounding) -> Result<u64, TimebaseError> {
    if den == 0 {
        return Err(TimebaseError::ZeroFrequency);
    }

    let prod = u128::from(value)
        .checked_mul(u128::from(num))
        .ok_or(TimebaseError::Overflow)?;
    let den128 = u128::from(den);
    let q = prod / den128;
    let rem = prod % den128;

    let rounded = match rounding {
        Rounding::Floor => q,
        Rounding::Ceil => {
            if rem > 0 {
                q.checked_add(1).ok_or(TimebaseError::Overflow)?
            } else {
                q
            }
        }
        Rounding::Nearest => {
            let twice_rem = rem.checked_mul(2).ok_or(TimebaseError::Overflow)?;
            if twice_rem >= den128 {
                q.checked_add(1).ok_or(TimebaseError::Overflow)?
            } else {
                q
            }
        }
    };

    u64::try_from(rounded).map_err(|_| TimebaseError::Overflow)
}

/// Convert microseconds to system ticks using an explicit [`Rounding`] mode.
#[inline]
pub fn us_to_ticks(us: u64, tick_hz: u64, rounding: Rounding) -> Result<u64, TimebaseError> {
    if tick_hz == 0 {
        return Err(TimebaseError::ZeroFrequency);
    }
    scale_u64(us, tick_hz, MICROS_PER_SEC, rounding)
}

/// Convert microseconds to the minimum number of ticks that will not fire early (`Ceil`).
#[inline]
pub fn us_to_ticks_min_delay(us: u64, tick_hz: u64) -> Result<u64, TimebaseError> {
    us_to_ticks(us, tick_hz, Rounding::Ceil)
}

/// Convert system ticks to microseconds using an explicit [`Rounding`] mode.
#[inline]
pub fn ticks_to_us(ticks: u64, tick_hz: u64, rounding: Rounding) -> Result<u64, TimebaseError> {
    scale_u64(ticks, MICROS_PER_SEC, tick_hz, rounding)
}

/// Convert a periodic `target_hz` rate into ticks of a `tick_hz` clock with explicit rounding.
#[inline]
pub fn period_ticks(tick_hz: u64, target_hz: u64, rounding: Rounding) -> Result<u64, TimebaseError> {
    scale_u64(1, tick_hz, target_hz, rounding)
}

/// Remainder-preserving periodic tick scheduler for drift-free fixed-rate updates.
///
/// Tracks the exact fractional remainder of `tick_hz / target_hz` using integer
/// arithmetic so cumulative phase error stays strictly below 1 tick over arbitrarily
/// long runtimes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeriodicAccumulator {
    target_hz: u64,
    quotient: u64,
    step_rem: u64,
    acc: u64,
}

impl PeriodicAccumulator {
    /// Create a new accumulator for a `target_hz` cadence driven by a `tick_hz` clock.
    pub fn new(tick_hz: u64, target_hz: u64) -> Result<Self, TimebaseError> {
        if tick_hz == 0 || target_hz == 0 {
            return Err(TimebaseError::ZeroFrequency);
        }
        Ok(Self {
            target_hz,
            quotient: tick_hz / target_hz,
            step_rem: tick_hz % target_hz,
            acc: 0,
        })
    }

    /// Return the integer number of ticks until the next periodic event, preserving remainder.
    pub fn next_interval_ticks(&mut self) -> u64 {
        let sum = u128::from(self.acc) + u128::from(self.step_rem);
        let target = u128::from(self.target_hz);
        if sum >= target {
            self.acc = (sum - target) as u64;
            self.quotient + 1
        } else {
            self.acc = sum as u64;
            self.quotient
        }
    }

    /// Return the next wrapping deadline relative to `current_deadline`.
    #[inline]
    pub fn next_deadline(&mut self, current_deadline: u64) -> u64 {
        current_deadline.wrapping_add(self.next_interval_ticks())
    }

    /// Return the current unconsumed fractional remainder (always `< target_hz`).
    #[inline]
    pub fn remainder(&self) -> u64 {
        self.acc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_modes_are_explicit() {
        assert_eq!(us_to_ticks(1, 1000, Rounding::Floor).unwrap(), 0);
        assert_eq!(us_to_ticks(1, 1000, Rounding::Ceil).unwrap(), 1);
        assert_eq!(us_to_ticks(1, 1000, Rounding::Nearest).unwrap(), 0);

        assert_eq!(us_to_ticks(500, 1000, Rounding::Floor).unwrap(), 0);
        assert_eq!(us_to_ticks(500, 1000, Rounding::Ceil).unwrap(), 1);
        assert_eq!(us_to_ticks(500, 1000, Rounding::Nearest).unwrap(), 1);

        assert_eq!(us_to_ticks_min_delay(1, 100).unwrap(), 1);
        assert_eq!(us_to_ticks_min_delay(0, 100).unwrap(), 0);
        assert_eq!(ticks_to_us(1, 32768, Rounding::Floor).unwrap(), 30);
        assert_eq!(ticks_to_us(1, 32768, Rounding::Ceil).unwrap(), 31);
        assert_eq!(ticks_to_us(1, 32768, Rounding::Nearest).unwrap(), 31);
        assert_eq!(period_ticks(100, 60, Rounding::Floor).unwrap(), 1);
        assert_eq!(period_ticks(100, 60, Rounding::Ceil).unwrap(), 2);
        assert_eq!(period_ticks(100, 60, Rounding::Nearest).unwrap(), 2);
    }

    #[test]
    fn zero_frequency_and_overflow_are_explicit() {
        assert_eq!(
            us_to_ticks(100, 0, Rounding::Ceil),
            Err(TimebaseError::ZeroFrequency)
        );
        assert_eq!(
            ticks_to_us(100, 0, Rounding::Floor),
            Err(TimebaseError::ZeroFrequency)
        );
        assert_eq!(
            PeriodicAccumulator::new(0, 60),
            Err(TimebaseError::ZeroFrequency)
        );
        assert_eq!(
            PeriodicAccumulator::new(100, 0),
            Err(TimebaseError::ZeroFrequency)
        );
        assert_eq!(
            us_to_ticks(u64::MAX, 1_000_000_000, Rounding::Floor),
            Err(TimebaseError::Overflow)
        );
    }

    #[test]
    fn one_hour_60hz_phase_error_under_one_tick() {
        const TARGET_HZ: u64 = 60;
        const SECONDS: u64 = 3600;
        const TOTAL_EVENTS: u64 = TARGET_HZ * SECONDS;

        for &tick_hz in &[100_u64, 1024_u64, 32768_u64] {
            let mut acc = PeriodicAccumulator::new(tick_hz, TARGET_HZ).unwrap();
            let mut elapsed_ticks: u64 = 0;

            for i in 1..=TOTAL_EVENTS {
                elapsed_ticks += acc.next_interval_ticks();
                let ideal_num = u128::from(i) * u128::from(tick_hz);
                let ideal_floor = (ideal_num / u128::from(TARGET_HZ)) as u64;
                let diff = elapsed_ticks.abs_diff(ideal_floor);
                assert!(
                    diff < 1,
                    "tick_hz={tick_hz} step={i}: elapsed={elapsed_ticks}, ideal_floor={ideal_floor}"
                );
            }

            assert_eq!(elapsed_ticks, tick_hz * SECONDS);
            assert_eq!(acc.remainder(), 0);
        }
    }
}
