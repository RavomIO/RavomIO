//! Optional ST7789 tearing-effect (TE) synchronization with bounded timeout fallback.
//!
//! Intended to be waited on **once per frame or window group** (never per strip) on boards
//! where the ST7789 `TE` pin is physically wired. When `TE` is disabled or unsupported,
//! [`TeSync::wait_frame`] returns [`TeWaitOutcome::Unsupported`] immediately with zero
//! polling and zero heap allocation.

use embedded_hal::digital::InputPin;

/// Active edge polarity of the panel `TE` signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum TePolarity {
    /// Rising edge (`low -> high`), matching ST7789 `TEON (0x35)` mode `0x00`.
    #[default]
    Rising,
    /// Falling edge (`high -> low`).
    Falling,
}

impl TePolarity {
    /// Returns `true` when the raw pin level matches the active state for this polarity.
    #[inline]
    pub const fn is_active(self, pin_high: bool) -> bool {
        match self {
            Self::Rising => pin_high,
            Self::Falling => !pin_high,
        }
    }
}

/// Board-level tearing-effect (TE) capability and timeout configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct TeConfig {
    /// Whether the board exposes a wired, functional `TE` pin.
    pub enabled: bool,
    /// Expected active edge polarity.
    pub polarity: TePolarity,
    /// Maximum wait duration (microseconds) before falling back to an unsynchronized flush.
    pub timeout_us: u32,
}

impl Default for TeConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

impl TeConfig {
    /// Disabled / unsupported configuration (default, preserves original non-TE behavior).
    #[inline]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            polarity: TePolarity::Rising,
            timeout_us: 0,
        }
    }

    /// Enabled TE sync with the given bounded timeout in microseconds.
    #[inline]
    pub const fn enabled(timeout_us: u32) -> Self {
        Self {
            enabled: true,
            polarity: TePolarity::Rising,
            timeout_us,
        }
    }

    /// Overrides the expected active edge polarity.
    #[inline]
    pub const fn with_polarity(mut self, polarity: TePolarity) -> Self {
        self.polarity = polarity;
        self
    }
}

/// Result of a per-frame / per-window-group TE wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum TeWaitOutcome {
    /// Observed a fresh active TE edge within `timeout_us`.
    Synced { waited_us: u32 },
    /// No edge arrived within `timeout_us`; caller proceeds without blocking indefinitely.
    TimedOut { waited_us: u32 },
    /// TE is disabled or not wired on this board; zero wait performed.
    Unsupported,
}

impl TeWaitOutcome {
    /// Returns `true` when the wait synchronized to a TE edge.
    #[inline]
    pub const fn is_synced(self) -> bool {
        matches!(self, Self::Synced { .. })
    }

    /// Returns `true` when the wait hit the timeout fallback.
    #[inline]
    pub const fn is_timed_out(self) -> bool {
        matches!(self, Self::TimedOut { .. })
    }

    /// Microseconds spent waiting (`0` for [`Self::Unsupported`]).
    #[inline]
    pub const fn waited_us(self) -> u32 {
        match self {
            Self::Synced { waited_us } | Self::TimedOut { waited_us } => waited_us,
            Self::Unsupported => 0,
        }
    }
}

/// Cumulative counters for measuring TE wait overhead and fallback rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct TeStats {
    pub synced: u32,
    pub timed_out: u32,
    pub unsupported: u32,
    pub total_waited_us: u64,
    pub last_waited_us: u32,
}

impl TeStats {
    /// Records one [`TeWaitOutcome`] into the counters.
    #[inline]
    pub fn record(&mut self, outcome: TeWaitOutcome) {
        match outcome {
            TeWaitOutcome::Synced { waited_us } => {
                self.synced = self.synced.saturating_add(1);
                self.total_waited_us = self.total_waited_us.saturating_add(waited_us as u64);
                self.last_waited_us = waited_us;
            }
            TeWaitOutcome::TimedOut { waited_us } => {
                self.timed_out = self.timed_out.saturating_add(1);
                self.total_waited_us = self.total_waited_us.saturating_add(waited_us as u64);
                self.last_waited_us = waited_us;
            }
            TeWaitOutcome::Unsupported => {
                self.unsupported = self.unsupported.saturating_add(1);
                self.last_waited_us = 0;
            }
        }
    }
}

/// Monotonic microsecond clock used to bound TE waiting.
pub trait TeClock {
    /// Returns the current monotonic timestamp in microseconds (wrapping arithmetic allowed).
    fn now_us(&mut self) -> u32;

    /// Elapsed microseconds since `start_us`.
    #[inline]
    fn elapsed_us(&mut self, start_us: u32) -> u32 {
        self.now_us().wrapping_sub(start_us)
    }
}

/// Source of the panel `TE` pin level (or simulated edge stream in tests).
pub trait TeSignal {
    /// Returns `true` if the `TE` pin is currently high.
    fn is_high(&mut self) -> bool;
}

/// Dummy `TE` signal for boards without a wired `TE` pin.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoTe;

impl TeSignal for NoTe {
    #[inline]
    fn is_high(&mut self) -> bool {
        false
    }
}

/// Adapts any [`embedded_hal::digital::InputPin`] into a [`TeSignal`].
///
/// Pin read errors conservatively report `false` (idle) so a faulty line hits the bounded
/// timeout fallback instead of panicking or stalling the UI loop.
pub struct PinTeSignal<P>(pub P);

impl<P: InputPin> TeSignal for PinTeSignal<P> {
    #[inline]
    fn is_high(&mut self) -> bool {
        self.0.is_high().unwrap_or(false)
    }
}

/// Stateful per-frame / per-window-group TE synchronizer with bounded timeout fallback.
#[derive(Debug, Clone, Copy)]
pub struct TeSync {
    config: TeConfig,
    stats: TeStats,
}

impl TeSync {
    /// Creates a new synchronizer with the given board capability configuration.
    #[inline]
    pub const fn new(config: TeConfig) -> Self {
        Self {
            config,
            stats: TeStats {
                synced: 0,
                timed_out: 0,
                unsupported: 0,
                total_waited_us: 0,
                last_waited_us: 0,
            },
        }
    }

    /// Creates a disabled synchronizer (zero overhead, always returns [`TeWaitOutcome::Unsupported`]).
    #[inline]
    pub const fn disabled() -> Self {
        Self::new(TeConfig::disabled())
    }

    /// Active TE configuration.
    #[inline]
    pub const fn config(&self) -> TeConfig {
        self.config
    }

    /// Accumulated wait statistics.
    #[inline]
    pub const fn stats(&self) -> TeStats {
        self.stats
    }

    /// Waits for a fresh active TE edge once per frame or window group, bounded by
    /// `config.timeout_us`.
    ///
    /// If the signal is already in its active state when waiting begins, it first waits for
    /// the line to return idle before triggering on the next active edge. If the timeout elapses
    /// before a fresh edge is observed (missing, stuck, or late edge), it returns
    /// [`TeWaitOutcome::TimedOut`] so input handling and rendering are never blocked indefinitely.
    pub fn wait_frame(
        &mut self,
        signal: &mut impl TeSignal,
        clock: &mut impl TeClock,
    ) -> TeWaitOutcome {
        if !self.config.enabled {
            let outcome = TeWaitOutcome::Unsupported;
            self.stats.record(outcome);
            return outcome;
        }

        let start = clock.now_us();
        let mut saw_idle = !self.config.polarity.is_active(signal.is_high());

        loop {
            let active = self.config.polarity.is_active(signal.is_high());
            let waited_us = clock.elapsed_us(start);

            if saw_idle && active {
                let outcome = TeWaitOutcome::Synced { waited_us };
                self.stats.record(outcome);
                return outcome;
            }
            if !active {
                saw_idle = true;
            }
            if waited_us >= self.config.timeout_us {
                let outcome = TeWaitOutcome::TimedOut { waited_us };
                self.stats.record(outcome);
                return outcome;
            }
        }
    }
}
