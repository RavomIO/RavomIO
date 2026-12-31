//! `#![no_std]`, zero-heap SPI baud-rate recovery across dynamic peripheral clock changes.
//!
//! When a board enables [`SpiClockPolicy::Dynamic`], [`SpiClockGuard`] ensures:
//! - Clock-change requests arriving during an active transfer are deferred until the transfer
//!   boundary ([`SpiClockGuard::end_transfer`]), preventing mid-packet baud-rate glitches.
//! - The integer divider is recomputed with ceiling rounding so the actual SPI frequency never
//!   exceeds `panel_max_hz`.
//! - If a clock switch fails, the previous valid peripheral clock and divider remain intact.
//! - Boards using [`SpiClockPolicy::Fixed`] (the default) reject runtime clock switches with
//!   [`SpiClockError::Unsupported`].

/// Errors returned when validating or applying a dynamic SPI peripheral clock change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SpiClockError {
    /// Dynamic runtime clock switching is disabled for this board/controller.
    Unsupported,
    /// Peripheral clock, panel limit, or divider bound was zero.
    ZeroFrequency,
    /// No legal integer divider keeps the SPI clock at or below `panel_max_hz`.
    NoValidDivider,
    /// The underlying hardware clock switch callback reported failure.
    SwitchFailed,
    /// Attempted to apply a clock change while an SPI transfer was still in flight.
    TransferInFlight,
}

/// Whether a board permits runtime peripheral clock scaling for SPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SpiClockPolicy {
    /// Fixed peripheral clock (default). Runtime switch requests return [`SpiClockError::Unsupported`].
    #[default]
    Fixed,
    /// Dynamic peripheral clock with inclusive integer divider bounds `[min_div, max_div]`.
    Dynamic {
        /// Minimum supported integer divider (must be >= 1).
        min_div: u32,
        /// Maximum supported integer divider (must be >= `min_div`).
        max_div: u32,
    },
}

/// Result of requesting a peripheral clock change via [`SpiClockGuard::request_clock_change`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ClockChangeStatus {
    /// Bus is idle; the caller may immediately apply the switch via [`SpiClockGuard::apply_pending`].
    Ready {
        /// Recomputed integer divider.
        divider: u32,
        /// Resulting SPI clock frequency in Hz (`<= panel_max_hz`).
        actual_hz: u32,
    },
    /// A transfer is currently in flight; the request was queued for the next transfer boundary.
    Deferred,
}

/// Computes the smallest integer divider in `[min_div, max_div]` such that
/// `periph_clk_hz / divider <= panel_max_hz`.
///
/// Returns `Ok((divider, actual_hz))` using integer ceiling division so non-divisible target
/// frequencies always round down in resulting SPI speed and never exceed `panel_max_hz`.
#[inline]
pub const fn compute_spi_divider(
    periph_clk_hz: u32,
    panel_max_hz: u32,
    min_div: u32,
    max_div: u32,
) -> Result<(u32, u32), SpiClockError> {
    if periph_clk_hz == 0 || panel_max_hz == 0 || min_div == 0 || max_div < min_div {
        return Err(SpiClockError::ZeroFrequency);
    }
    let raw_div = periph_clk_hz.div_ceil(panel_max_hz);
    let divider = if raw_div < min_div { min_div } else { raw_div };
    if divider > max_div {
        return Err(SpiClockError::NoValidDivider);
    }
    let actual_hz = periph_clk_hz / divider;
    Ok((divider, actual_hz))
}

/// State machine coordinating dynamic peripheral clock changes around SPI transfer boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SpiClockGuard {
    policy: SpiClockPolicy,
    periph_clk_hz: u32,
    panel_max_hz: u32,
    divider: u32,
    actual_hz: u32,
    in_flight: bool,
    pending_clk_hz: Option<u32>,
}

impl SpiClockGuard {
    /// Creates a new guard initialized with the current peripheral clock and panel rate ceiling.
    pub const fn new(
        policy: SpiClockPolicy,
        periph_clk_hz: u32,
        panel_max_hz: u32,
    ) -> Result<Self, SpiClockError> {
        let (min_div, max_div) = match policy {
            SpiClockPolicy::Fixed => (1, u32::MAX),
            SpiClockPolicy::Dynamic { min_div, max_div } => (min_div, max_div),
        };
        match compute_spi_divider(periph_clk_hz, panel_max_hz, min_div, max_div) {
            Ok((divider, actual_hz)) => Ok(Self {
                policy,
                periph_clk_hz,
                panel_max_hz,
                divider,
                actual_hz,
                in_flight: false,
                pending_clk_hz: None,
            }),
            Err(e) => Err(e),
        }
    }

    /// Active clock policy.
    #[inline]
    pub const fn policy(&self) -> SpiClockPolicy {
        self.policy
    }

    /// Current committed peripheral clock frequency in Hz.
    #[inline]
    pub const fn periph_clk_hz(&self) -> u32 {
        self.periph_clk_hz
    }

    /// Configured panel maximum SPI frequency in Hz.
    #[inline]
    pub const fn panel_max_hz(&self) -> u32 {
        self.panel_max_hz
    }

    /// Current committed integer divider.
    #[inline]
    pub const fn divider(&self) -> u32 {
        self.divider
    }

    /// Current committed SPI frequency in Hz (`<= panel_max_hz`).
    #[inline]
    pub const fn actual_hz(&self) -> u32 {
        self.actual_hz
    }

    /// Whether an SPI transfer is currently in progress.
    #[inline]
    pub const fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    /// Pending peripheral clock change queued during an in-flight transfer, if any.
    #[inline]
    pub const fn pending_clk_hz(&self) -> Option<u32> {
        self.pending_clk_hz
    }

    /// Marks the start of an SPI transfer.
    #[inline]
    pub fn begin_transfer(&mut self) {
        self.in_flight = true;
    }

    /// Marks the end of an SPI transfer (safe boundary for applying pending clock changes).
    #[inline]
    pub fn end_transfer(&mut self) {
        self.in_flight = false;
    }

    /// Requests a transition to `new_clk_hz`.
    ///
    /// - Returns [`SpiClockError::Unsupported`] when `policy` is [`SpiClockPolicy::Fixed`].
    /// - Eagerly validates that a legal integer divider exists.
    /// - If a transfer is in flight, queues the request and returns [`ClockChangeStatus::Deferred`].
    pub fn request_clock_change(
        &mut self,
        new_clk_hz: u32,
    ) -> Result<ClockChangeStatus, SpiClockError> {
        let (min_div, max_div) = match self.policy {
            SpiClockPolicy::Fixed => return Err(SpiClockError::Unsupported),
            SpiClockPolicy::Dynamic { min_div, max_div } => (min_div, max_div),
        };
        let (divider, actual_hz) =
            compute_spi_divider(new_clk_hz, self.panel_max_hz, min_div, max_div)?;
        self.pending_clk_hz = Some(new_clk_hz);
        if self.in_flight {
            Ok(ClockChangeStatus::Deferred)
        } else {
            Ok(ClockChangeStatus::Ready { divider, actual_hz })
        }
    }

    /// Applies any queued clock change once the bus is idle.
    ///
    /// The `apply_fn` callback receives `(new_clk_hz, divider)` and returns `true` on success.
    /// If it returns `false`, the previous clock and divider remain active and
    /// [`SpiClockError::SwitchFailed`] is returned.
    pub fn apply_pending(
        &mut self,
        apply_fn: impl FnOnce(u32, u32) -> bool,
    ) -> Result<Option<(u32, u32)>, SpiClockError> {
        let Some(target_clk_hz) = self.pending_clk_hz else {
            return Ok(None);
        };
        if self.in_flight {
            return Err(SpiClockError::TransferInFlight);
        }
        let (min_div, max_div) = match self.policy {
            SpiClockPolicy::Fixed => {
                self.pending_clk_hz = None;
                return Err(SpiClockError::Unsupported);
            }
            SpiClockPolicy::Dynamic { min_div, max_div } => (min_div, max_div),
        };
        let (divider, actual_hz) =
            compute_spi_divider(target_clk_hz, self.panel_max_hz, min_div, max_div)?;
        self.pending_clk_hz = None;
        if apply_fn(target_clk_hz, divider) {
            self.periph_clk_hz = target_clk_hz;
            self.divider = divider;
            self.actual_hz = actual_hz;
            Ok(Some((divider, actual_hz)))
        } else {
            Err(SpiClockError::SwitchFailed)
        }
    }
}
