//! `#![no_std]`, zero-heap board time adapter for monotonic UI scheduling across counter wraparound,
//! pause/resume cycles, and heterogeneous hardware timebases.
//!
//! # Monotonic Clock Sources
//!
//! RavomIO separates host simulation time from board hardware time:
//! - **Host simulation**: `std::time::Instant` (or deterministic synthetic ticks in unit tests).
//! - **Board hardware (bare-metal / Embassy)**: a free-running hardware timer (typically 32-bit
//!   `u32` at 1 MHz, 32.768 kHz RTC, or timer-prescaled MHz bus clock) adapted through
//!   [`WrappingCounter`] and [`PausableClock`] into monotonic `u64` ticks for
//!   [`crate::runtime::DeferredPersist`], [`crate::runtime::PwmFadeState`], and
//!   [`crate::runtime::FramePacer`].
//!
//! Using wrapping unsigned subtraction (`raw.wrapping_sub(last)`) extends a wrapping hardware
//! counter into a continuous monotonic `u64` timeline as long as [`WrappingCounter::update`] is
//! called at least once per full counter period.

/// Converts microseconds to milliseconds using floor rounding (truncation toward zero).
#[inline]
pub const fn us_to_ms_floor(us: u64) -> u64 {
    us / 1_000
}

/// Converts microseconds to milliseconds using ceiling rounding.
#[inline]
pub const fn us_to_ms_ceil(us: u64) -> u64 {
    us.div_ceil(1_000)
}

/// Converts microseconds to milliseconds using round-to-nearest (half-up).
#[inline]
pub const fn us_to_ms_round(us: u64) -> u64 {
    us.saturating_add(500) / 1_000
}

/// Converts hardware timer `ticks` at `freq_hz` to microseconds using floor rounding.
///
/// Uses `u128` intermediate arithmetic to avoid overflow for long-running counters.
/// Returns `0` if `freq_hz == 0`.
#[inline]
pub const fn ticks_to_us(ticks: u64, freq_hz: u64) -> u64 {
    if freq_hz == 0 {
        return 0;
    }
    ((ticks as u128 * 1_000_000u128) / freq_hz as u128) as u64
}

/// Converts microseconds to hardware timer ticks at `freq_hz` using floor rounding.
///
/// Uses `u128` intermediate arithmetic to avoid overflow.
/// Returns `0` if `freq_hz == 0`.
#[inline]
pub const fn us_to_ticks(us: u64, freq_hz: u64) -> u64 {
    if freq_hz == 0 {
        return 0;
    }
    ((us as u128 * freq_hz as u128) / 1_000_000u128) as u64
}

/// Extends a wrapping 32-bit hardware counter (`u32`) into a monotonic `u64` tick counter.
///
/// As long as [`Self::update`] is polled at least once before the 32-bit counter wraps a full
/// `2^32` ticks, the accumulated `u64` timestamp advances monotonically with zero drift and
/// never triggers spurious long waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct WrappingCounter {
    last_raw: u32,
    total: u64,
}

impl WrappingCounter {
    /// Creates a counter anchored at `initial_raw` with monotonic total `0`.
    #[inline]
    pub const fn new(initial_raw: u32) -> Self {
        Self {
            last_raw: initial_raw,
            total: 0,
        }
    }

    /// Returns the last raw 32-bit hardware counter reading observed.
    #[inline]
    pub const fn last_raw(&self) -> u32 {
        self.last_raw
    }

    /// Returns the accumulated monotonic `u64` tick total.
    #[inline]
    pub const fn total(&self) -> u64 {
        self.total
    }

    /// Advances the monotonic counter using a new raw `u32` sample and returns the updated total.
    #[inline]
    pub fn update(&mut self, raw_now: u32) -> u64 {
        let delta = raw_now.wrapping_sub(self.last_raw) as u64;
        self.last_raw = raw_now;
        self.total = self.total.wrapping_add(delta);
        self.total
    }
}

/// Monotonic `u64` clock wrapper supporting pause and resume without time jumps.
///
/// While paused, calls to [`Self::now`] hold the frozen timestamp from [`Self::pause`].
/// On [`Self::resume`], the raw counter baseline is re-anchored so elapsed wall time during the
/// pause is excluded from the UI scheduling timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PausableClock {
    counter: WrappingCounter,
    paused: bool,
}

impl PausableClock {
    /// Creates a running clock anchored at `initial_raw`.
    #[inline]
    pub const fn new(initial_raw: u32) -> Self {
        Self {
            counter: WrappingCounter::new(initial_raw),
            paused: false,
        }
    }

    /// Returns `true` if the clock is currently paused.
    #[inline]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Advances the clock (if running) and returns the current monotonic `u64` timestamp.
    #[inline]
    pub fn now(&mut self, raw_now: u32) -> u64 {
        if self.paused {
            self.counter.total()
        } else {
            self.counter.update(raw_now)
        }
    }

    /// Freezes the monotonic clock at the current `raw_now` reading.
    #[inline]
    pub fn pause(&mut self, raw_now: u32) -> u64 {
        if !self.paused {
            self.counter.update(raw_now);
            self.paused = true;
        }
        self.counter.total()
    }

    /// Resumes the monotonic clock from `raw_now` without counting paused duration.
    #[inline]
    pub fn resume(&mut self, raw_now: u32) -> u64 {
        if self.paused {
            self.counter.last_raw = raw_now;
            self.paused = false;
        }
        self.counter.total()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{DeferredPersist, FrameMode, FramePacer, PwmFadeState};

    #[test]
    fn us_to_ms_rounding_modes() {
        assert_eq!(us_to_ms_floor(0), 0);
        assert_eq!(us_to_ms_floor(999), 0);
        assert_eq!(us_to_ms_floor(1_000), 1);
        assert_eq!(us_to_ms_floor(1_500), 1);

        assert_eq!(us_to_ms_ceil(0), 0);
        assert_eq!(us_to_ms_ceil(1), 1);
        assert_eq!(us_to_ms_ceil(1_000), 1);
        assert_eq!(us_to_ms_ceil(1_001), 2);

        assert_eq!(us_to_ms_round(0), 0);
        assert_eq!(us_to_ms_round(499), 0);
        assert_eq!(us_to_ms_round(500), 1);
        assert_eq!(us_to_ms_round(1_499), 1);
        assert_eq!(us_to_ms_round(1_500), 2);
    }

    #[test]
    fn timebase_conversions_across_frequencies() {
        // 1 MHz timer: 1 tick == 1 us
        assert_eq!(ticks_to_us(250_000, 1_000_000), 250_000);
        assert_eq!(us_to_ticks(250_000, 1_000_000), 250_000);

        // 32.768 kHz RTC: 32_768 ticks == 1_000_000 us
        assert_eq!(ticks_to_us(32_768, 32_768), 1_000_000);
        assert_eq!(us_to_ticks(1_000_000, 32_768), 32_768);
        assert_eq!(ticks_to_us(1, 32_768), 30);

        // 16 MHz timer: 16 ticks == 1 us
        assert_eq!(ticks_to_us(16_000, 16_000_000), 1_000);
        assert_eq!(us_to_ticks(1_000, 16_000_000), 16_000);

        // Zero frequency is safe and returns 0.
        assert_eq!(ticks_to_us(100, 0), 0);
        assert_eq!(us_to_ticks(100, 0), 0);
    }

    #[test]
    fn wrapping_counter_crosses_u32_max_monotonically() {
        let mut c = WrappingCounter::new(u32::MAX - 500);
        assert_eq!(c.total(), 0);
        assert_eq!(c.update(u32::MAX), 500);
        assert_eq!(c.update(0), 501);
        assert_eq!(c.update(1_000), 1_501);
    }

    #[test]
    fn pausable_clock_excludes_paused_duration() {
        let mut clk = PausableClock::new(100);
        assert_eq!(clk.now(300), 200);
        assert!(!clk.is_paused());

        // Pause at raw 400 -> elapsed 300.
        assert_eq!(clk.pause(400), 300);
        assert!(clk.is_paused());

        // Time passes and even wraps while paused; monotonic clock stays frozen at 300.
        assert_eq!(clk.now(u32::MAX), 300);
        assert_eq!(clk.now(50), 300);

        // Resume at raw 50 -> timestamp stays 300, subsequent ticks advance normally.
        assert_eq!(clk.resume(50), 300);
        assert!(!clk.is_paused());
        assert_eq!(clk.now(150), 400);
    }

    #[test]
    fn wraparound_matches_baseline_for_page_backlight_and_persist() {
        #[derive(Debug, PartialEq, Eq)]
        struct Step {
            duty: u16,
            fade_active: bool,
            page_active: bool,
            persist_flushed: bool,
            mode: FrameMode,
            wait_ticks: u64,
        }

        fn run_trajectory(start_raw: u32) -> ([Step; 6], [&'static str; 3]) {
            let mut clk = WrappingCounter::new(start_raw);
            let mut fade = PwmFadeState::new(0);
            let mut persist = DeferredPersist::new(1_500_000);
            let pacer = FramePacer::default_micros();

            let page_duration = 120_000u64;
            let t0 = clk.total();
            let _ = fade.retarget(t0, 100, 100_000);
            persist.mark_dirty(t0);

            let mut order = [""; 3];
            let mut order_len = 0;
            let mut fade_done = false;
            let mut page_done = false;
            let mut persist_done = false;

            let deltas: [u32; 6] = [
                0,
                50_000,
                100_000,
                120_000,
                1_490_000,
                1_500_000,
            ];

            let mut steps = [
                Step {
                    duty: 0,
                    fade_active: false,
                    page_active: false,
                    persist_flushed: false,
                    mode: FrameMode::Idle,
                    wait_ticks: 0,
                },
                Step {
                    duty: 0,
                    fade_active: false,
                    page_active: false,
                    persist_flushed: false,
                    mode: FrameMode::Idle,
                    wait_ticks: 0,
                },
                Step {
                    duty: 0,
                    fade_active: false,
                    page_active: false,
                    persist_flushed: false,
                    mode: FrameMode::Idle,
                    wait_ticks: 0,
                },
                Step {
                    duty: 0,
                    fade_active: false,
                    page_active: false,
                    persist_flushed: false,
                    mode: FrameMode::Idle,
                    wait_ticks: 0,
                },
                Step {
                    duty: 0,
                    fade_active: false,
                    page_active: false,
                    persist_flushed: false,
                    mode: FrameMode::Idle,
                    wait_ticks: 0,
                },
                Step {
                    duty: 0,
                    fade_active: false,
                    page_active: false,
                    persist_flushed: false,
                    mode: FrameMode::Idle,
                    wait_ticks: 0,
                },
            ];

            for (i, d) in deltas.into_iter().enumerate() {
                let raw = start_raw.wrapping_add(d);
                let now = clk.update(raw);
                let duty = fade.sample(now);
                let fade_active = fade.is_active(now);
                let page_active = now.saturating_sub(t0) < page_duration;
                let animating = fade_active || page_active;

                if !fade_done && !fade_active {
                    fade_done = true;
                    order[order_len] = "backlight";
                    order_len += 1;
                }
                if !page_done && !page_active {
                    page_done = true;
                    order[order_len] = "page";
                    order_len += 1;
                }

                let flushed = if !persist_done && persist.should_flush(now, animating, false) {
                    persist.mark_clean();
                    persist_done = true;
                    order[order_len] = "persist";
                    order_len += 1;
                    true
                } else {
                    false
                };

                let (mode, wait_ticks) = pacer.schedule(animating, persist.remaining_ticks(now));
                assert!(wait_ticks <= pacer.idle_sleep_ticks());

                steps[i] = Step {
                    duty,
                    fade_active,
                    page_active,
                    persist_flushed: flushed,
                    mode,
                    wait_ticks,
                };
            }

            (steps, order)
        }

        let (baseline_steps, baseline_order) = run_trajectory(10_000);
        let (wrapped_steps, wrapped_order) = run_trajectory(u32::MAX - 25_000);

        assert_eq!(wrapped_order, ["backlight", "page", "persist"]);
        assert_eq!(wrapped_order, baseline_order);
        assert_eq!(wrapped_steps, baseline_steps);
    }
}
