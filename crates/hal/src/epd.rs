//! `#![no_std]`, zero-heap non-blocking e-paper (EPD) refresh and `BUSY` handshake state machine.
//!
//! Separates the three phases of an e-paper update so the main loop can keep polling input and
//! UI tasks while the panel physically settles:
//! 1. **RAM write** ([`EpdRefreshFsm::begin_ram_write`]): transfer framebuffer data to controller RAM.
//! 2. **Refresh trigger** ([`EpdRefreshFsm::trigger_refresh`]): issue the panel refresh command and
//!    increment [`EpdRefreshFsm::submitted_frames`]. At this point the frame is *submitted*, not
//!    yet *visibly complete*.
//! 3. **Panel completion** ([`EpdRefreshFsm::poll_busy`]): poll the board-configured `BUSY` pin
//!    (polarity and timeout supplied by [`EpdConfig`]). Only after `BUSY` asserts and then returns
//!    to idle does the state machine transition back to [`EpdState::Idle`] and increment
//!    [`EpdRefreshFsm::completed_frames`].

use core::convert::Infallible;

use embedded_hal::digital::InputPin;

/// Electrical polarity of the panel's `BUSY` handshake pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BusyPolarity {
    /// `BUSY` reads HIGH while the panel is refreshing.
    ActiveHigh,
    /// `BUSY` reads LOW while the panel is refreshing.
    ActiveLow,
}

impl BusyPolarity {
    /// Returns `true` when `pin_high` represents the panel's busy/refreshing state.
    #[inline]
    pub const fn is_busy_level(self, pin_high: bool) -> bool {
        match self {
            Self::ActiveHigh => pin_high,
            Self::ActiveLow => !pin_high,
        }
    }
}

/// Board-level configuration for [`EpdRefreshFsm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct EpdConfig {
    /// Active polarity of the hardware `BUSY` pin.
    pub busy_polarity: BusyPolarity,
    /// Maximum monotonic ticks allowed for a single refresh cycle before timing out.
    pub timeout_ticks: u64,
}

impl EpdConfig {
    /// Creates a new board-level EPD handshake configuration.
    #[inline]
    pub const fn new(busy_polarity: BusyPolarity, timeout_ticks: u64) -> Self {
        Self {
            busy_polarity,
            timeout_ticks,
        }
    }
}

/// Current state of the non-blocking EPD refresh state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum EpdState {
    /// Not initialized yet; must call [`EpdRefreshFsm::mark_initialized`] before use.
    Uninitialized,
    /// Ready to accept a framebuffer RAM write.
    Idle,
    /// Framebuffer RAM has been written and is ready to trigger a panel refresh.
    RamReady,
    /// Refresh command has been submitted and the panel is still settling.
    ///
    /// The frame is *submitted* but not yet *visibly complete*.
    Refreshing {
        /// Monotonic timestamp when [`EpdRefreshFsm::trigger_refresh`] was called.
        started_at: u64,
        /// Whether the `BUSY` pin has been observed active during this refresh cycle.
        saw_busy: bool,
    },
    /// Previous refresh timed out waiting for `BUSY` completion; re-initialize to recover.
    TimedOut,
}

/// Error returned by [`EpdRefreshFsm`] operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum EpdError<P = Infallible> {
    /// Panel is uninitialized or timed out and must be re-initialized.
    NotInitialized,
    /// A refresh is already in progress; re-entrant RAM writes or triggers are rejected.
    Busy,
    /// Tried to trigger a refresh before marking a framebuffer RAM write.
    NoRamUpdate,
    /// Reading the hardware `BUSY` pin failed.
    Pin(P),
}

/// Result of a single non-blocking [`EpdRefreshFsm::poll_busy`] step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum EpdPollStatus {
    /// No refresh is currently in flight.
    Idle,
    /// Refresh is still in progress; keep running input/UI work and poll again later.
    InProgress,
    /// `BUSY` asserted and returned to idle; the submitted frame is now visibly complete.
    Completed,
    /// Refresh exceeded `timeout_ticks` without completing; state moved to [`EpdState::TimedOut`].
    TimedOut,
}

/// Non-blocking e-paper refresh and `BUSY` handshake state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct EpdRefreshFsm {
    config: EpdConfig,
    state: EpdState,
    submitted_frames: u32,
    completed_frames: u32,
}

impl EpdRefreshFsm {
    /// Creates an uninitialized state machine using the given board-level `config`.
    #[inline]
    pub const fn new(config: EpdConfig) -> Self {
        Self {
            config,
            state: EpdState::Uninitialized,
            submitted_frames: 0,
            completed_frames: 0,
        }
    }

    /// Board-level `BUSY` polarity and timeout configuration.
    #[inline]
    pub const fn config(&self) -> EpdConfig {
        self.config
    }

    /// Current state of the refresh FSM.
    #[inline]
    pub const fn state(&self) -> EpdState {
        self.state
    }

    /// Returns `true` when a refresh command has been submitted and has not yet completed.
    #[inline]
    pub const fn is_refreshing(&self) -> bool {
        matches!(self.state, EpdState::Refreshing { .. })
    }

    /// Number of refresh commands submitted to the controller.
    #[inline]
    pub const fn submitted_frames(&self) -> u32 {
        self.submitted_frames
    }

    /// Number of refreshes confirmed visibly complete via the `BUSY` handshake.
    #[inline]
    pub const fn completed_frames(&self) -> u32 {
        self.completed_frames
    }

    /// Marks the controller as initialized and ready for RAM writes.
    ///
    /// Also used to recover after [`EpdState::TimedOut`].
    #[inline]
    pub fn mark_initialized(&mut self) {
        self.state = EpdState::Idle;
    }

    /// Transitions into [`EpdState::RamReady`] after a framebuffer RAM write completes.
    ///
    /// Rejects calls while uninitialized, timed out, or while a previous refresh is still active.
    pub fn begin_ram_write(&mut self) -> Result<(), EpdError> {
        match self.state {
            EpdState::Idle | EpdState::RamReady => {
                self.state = EpdState::RamReady;
                Ok(())
            }
            EpdState::Refreshing { .. } => Err(EpdError::Busy),
            EpdState::Uninitialized | EpdState::TimedOut => Err(EpdError::NotInitialized),
        }
    }

    /// Triggers a non-blocking panel refresh after a RAM write.
    ///
    /// Increments [`Self::submitted_frames`] immediately; [`Self::completed_frames`] is only
    /// incremented later when [`Self::poll_busy`] observes completion.
    pub fn trigger_refresh(&mut self, now: u64) -> Result<(), EpdError> {
        match self.state {
            EpdState::RamReady => {
                self.state = EpdState::Refreshing {
                    started_at: now,
                    saw_busy: false,
                };
                self.submitted_frames = self.submitted_frames.saturating_add(1);
                Ok(())
            }
            EpdState::Refreshing { .. } => Err(EpdError::Busy),
            EpdState::Idle => Err(EpdError::NoRamUpdate),
            EpdState::Uninitialized | EpdState::TimedOut => Err(EpdError::NotInitialized),
        }
    }

    /// Polls the `BUSY` pin once without blocking.
    ///
    /// Requires `BUSY` to be observed active at least once before returning
    /// [`EpdPollStatus::Completed`]; if `BUSY` never asserts (disconnected / no signal) or stays
    /// active past `timeout_ticks`, transitions to [`EpdState::TimedOut`].
    pub fn poll_busy<PIN>(
        &mut self,
        busy_pin: &mut PIN,
        now: u64,
    ) -> Result<EpdPollStatus, EpdError<PIN::Error>>
    where
        PIN: InputPin,
    {
        let (started_at, mut saw_busy) = match self.state {
            EpdState::Refreshing {
                started_at,
                saw_busy,
            } => (started_at, saw_busy),
            _ => return Ok(EpdPollStatus::Idle),
        };

        let pin_high = busy_pin.is_high().map_err(EpdError::Pin)?;
        let is_busy = self.config.busy_polarity.is_busy_level(pin_high);

        if is_busy {
            saw_busy = true;
            if now.saturating_sub(started_at) >= self.config.timeout_ticks {
                self.state = EpdState::TimedOut;
                return Ok(EpdPollStatus::TimedOut);
            }
            self.state = EpdState::Refreshing {
                started_at,
                saw_busy,
            };
            Ok(EpdPollStatus::InProgress)
        } else if saw_busy {
            self.state = EpdState::Idle;
            self.completed_frames = self.completed_frames.saturating_add(1);
            Ok(EpdPollStatus::Completed)
        } else if now.saturating_sub(started_at) >= self.config.timeout_ticks {
            self.state = EpdState::TimedOut;
            Ok(EpdPollStatus::TimedOut)
        } else {
            Ok(EpdPollStatus::InProgress)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_hal::digital::ErrorType;

    struct FakeBusyPin {
        high: bool,
    }

    impl ErrorType for FakeBusyPin {
        type Error = Infallible;
    }

    impl InputPin for FakeBusyPin {
        fn is_high(&mut self) -> Result<bool, Self::Error> {
            Ok(self.high)
        }

        fn is_low(&mut self) -> Result<bool, Self::Error> {
            Ok(!self.high)
        }
    }

    #[test]
    fn active_high_normal_handshake_separates_submit_and_visible_completion() {
        let mut fsm = EpdRefreshFsm::new(EpdConfig::new(BusyPolarity::ActiveHigh, 1_000));
        let mut pin = FakeBusyPin { high: false };

        assert_eq!(fsm.state(), EpdState::Uninitialized);
        assert_eq!(fsm.begin_ram_write(), Err(EpdError::NotInitialized));

        fsm.mark_initialized();
        assert_eq!(fsm.trigger_refresh(0), Err(EpdError::NoRamUpdate));

        fsm.begin_ram_write().unwrap();
        fsm.trigger_refresh(100).unwrap();
        assert_eq!(fsm.submitted_frames(), 1);
        assert_eq!(fsm.completed_frames(), 0);
        assert!(fsm.is_refreshing());

        // Re-entrant write/refresh rejected while refreshing.
        assert_eq!(fsm.begin_ram_write(), Err(EpdError::Busy));
        assert_eq!(fsm.trigger_refresh(110), Err(EpdError::Busy));

        // Panel asserts BUSY HIGH.
        pin.high = true;
        assert_eq!(fsm.poll_busy(&mut pin, 120).unwrap(), EpdPollStatus::InProgress);
        assert_eq!(fsm.completed_frames(), 0);

        // Panel returns LOW -> visibly complete.
        pin.high = false;
        assert_eq!(fsm.poll_busy(&mut pin, 250).unwrap(), EpdPollStatus::Completed);
        assert_eq!(fsm.state(), EpdState::Idle);
        assert_eq!(fsm.submitted_frames(), 1);
        assert_eq!(fsm.completed_frames(), 1);
    }

    #[test]
    fn active_low_inverted_polarity_handshake() {
        let mut fsm = EpdRefreshFsm::new(EpdConfig::new(BusyPolarity::ActiveLow, 500));
        let mut pin = FakeBusyPin { high: true };

        fsm.mark_initialized();
        fsm.begin_ram_write().unwrap();
        fsm.trigger_refresh(0).unwrap();

        // ActiveLow: LOW means busy, HIGH means idle.
        pin.high = false;
        assert_eq!(fsm.poll_busy(&mut pin, 50).unwrap(), EpdPollStatus::InProgress);
        pin.high = true;
        assert_eq!(fsm.poll_busy(&mut pin, 120).unwrap(), EpdPollStatus::Completed);
        assert_eq!(fsm.completed_frames(), 1);
    }

    #[test]
    fn no_signal_times_out_instead_of_false_completion_and_recovers_on_reinit() {
        let mut fsm = EpdRefreshFsm::new(EpdConfig::new(BusyPolarity::ActiveHigh, 300));
        let mut pin = FakeBusyPin { high: false };

        fsm.mark_initialized();
        fsm.begin_ram_write().unwrap();
        fsm.trigger_refresh(10).unwrap();

        // BUSY never asserts (disconnected line).
        assert_eq!(fsm.poll_busy(&mut pin, 100).unwrap(), EpdPollStatus::InProgress);
        assert_eq!(fsm.completed_frames(), 0);

        // Reaches timeout -> TimedOut, rejects further writes until re-initialized.
        assert_eq!(fsm.poll_busy(&mut pin, 310).unwrap(), EpdPollStatus::TimedOut);
        assert_eq!(fsm.state(), EpdState::TimedOut);
        assert_eq!(fsm.begin_ram_write(), Err(EpdError::NotInitialized));

        // Re-initialize recovers cleanly.
        fsm.mark_initialized();
        fsm.begin_ram_write().unwrap();
        fsm.trigger_refresh(400).unwrap();
        pin.high = true;
        assert_eq!(fsm.poll_busy(&mut pin, 420).unwrap(), EpdPollStatus::InProgress);
        pin.high = false;
        assert_eq!(fsm.poll_busy(&mut pin, 480).unwrap(), EpdPollStatus::Completed);
        assert_eq!(fsm.submitted_frames(), 2);
        assert_eq!(fsm.completed_frames(), 1);
    }

    #[test]
    fn stuck_busy_times_out_and_recovers() {
        let mut fsm = EpdRefreshFsm::new(EpdConfig::new(BusyPolarity::ActiveHigh, 200));
        let mut pin = FakeBusyPin { high: true };

        fsm.mark_initialized();
        fsm.begin_ram_write().unwrap();
        fsm.trigger_refresh(0).unwrap();

        assert_eq!(fsm.poll_busy(&mut pin, 199).unwrap(), EpdPollStatus::InProgress);
        assert_eq!(fsm.poll_busy(&mut pin, 200).unwrap(), EpdPollStatus::TimedOut);
        assert_eq!(fsm.state(), EpdState::TimedOut);
        assert_eq!(fsm.completed_frames(), 0);
    }
}
