//! Interruptible display sleep/wake state machine for `#![no_std]` boards.
//!
//! Coordinates idle standby, backlight dimming, DMA drain, panel sleep entry,
//! config restoration, and optional first-frame redraw when GRAM is not retained.
//! Any wake input injected during sleep entry is latched so the first wake action
//! is never dropped.

/// Current phase of the display power state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepPhase {
    /// Display is active and backlight is at the configured level.
    Active,
    /// Backlight is fading down toward `0` before entering sleep.
    BacklightFading {
        /// Current backlight level (`0..=255`).
        level: u8,
    },
    /// Waiting for an in-flight DMA transfer to finish before sleeping the panel.
    WaitingDma,
    /// Panel controller is in sleep mode (`SLPIN` / display off).
    PanelSleeping,
    /// Restoring panel registers/init state after waking from `PanelSleeping`.
    RestoringConfig,
    /// Redrawing the first frame into GRAM before turning the backlight back on.
    RedrawingFirstFrame,
}

/// Configuration for [`PanelSleepFsm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelSleepConfig {
    /// Backlight level used in [`SleepPhase::Active`].
    pub active_backlight: u8,
    /// Decrement applied to backlight per fade step.
    pub fade_step: u8,
    /// Whether the panel retains GRAM contents across `PanelSleeping`.
    /// When `false`, the FSM always redraws the first frame before restoring backlight.
    pub gram_retained: bool,
}

impl Default for PanelSleepConfig {
    fn default() -> Self {
        Self {
            active_backlight: 255,
            fade_step: 64,
            gram_retained: false,
        }
    }
}

/// Board-level power hooks driven by [`PanelSleepFsm`].
pub trait PanelPowerOps {
    /// Set backlight brightness (`0` = off, `255` = full).
    fn set_backlight(&mut self, level: u8);
    /// Return `true` while a display DMA transfer is still in flight.
    fn is_dma_busy(&self) -> bool;
    /// Issue panel sleep command (`SLPIN` / display off).
    fn enter_panel_sleep(&mut self);
    /// Restore panel registers/orientation/gamma after waking.
    fn restore_panel_config(&mut self);
    /// Redraw a valid full first frame before lighting up the panel.
    fn redraw_first_frame(&mut self);
}

/// Interruptible display sleep/wake state machine.
///
/// The type parameter `I` represents a lightweight input event or wake action
/// (must be `Copy` for `#![no_std]` zero-allocation storage).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelSleepFsm<I: Copy> {
    config: PanelSleepConfig,
    phase: SleepPhase,
    wake_pending: bool,
    first_wake_input: Option<I>,
    wake_start_us: Option<u64>,
    last_recovery_us: Option<u64>,
}

impl<I: Copy> PanelSleepFsm<I> {
    /// Create a new state machine starting in [`SleepPhase::Active`].
    pub const fn new(config: PanelSleepConfig) -> Self {
        Self {
            config,
            phase: SleepPhase::Active,
            wake_pending: false,
            first_wake_input: None,
            wake_start_us: None,
            last_recovery_us: None,
        }
    }

    /// Return the current [`SleepPhase`].
    pub const fn phase(&self) -> SleepPhase {
        self.phase
    }

    /// Return the elapsed recovery time in microseconds for the most recent wake.
    pub const fn last_recovery_us(&self) -> Option<u64> {
        self.last_recovery_us
    }

    /// Take the latched first wake input, if any.
    pub fn take_wake_input(&mut self) -> Option<I> {
        self.first_wake_input.take()
    }

    /// Request transitioning from [`SleepPhase::Active`] into sleep.
    ///
    /// Returns `true` if sleep entry began.
    pub fn begin_sleep(&mut self) -> bool {
        if self.phase != SleepPhase::Active {
            return false;
        }
        self.wake_pending = false;
        self.phase = SleepPhase::BacklightFading {
            level: self.config.active_backlight,
        };
        true
    }

    /// Inject an input event at `now_us`.
    ///
    /// During any sleep-entry or sleeping phase, the first input is latched and
    /// `wake_pending` is set so the state machine aborts sleep and recovers
    /// without dropping the wake action.
    pub fn on_input(&mut self, input: I, now_us: u64) {
        if self.phase == SleepPhase::Active {
            return;
        }
        if self.first_wake_input.is_none() {
            self.first_wake_input = Some(input);
        }
        if !self.wake_pending {
            self.wake_pending = true;
            self.wake_start_us = Some(now_us);
        }
    }

    /// Advance the state machine by one step at `now_us`.
    pub fn step<O: PanelPowerOps>(&mut self, ops: &mut O, now_us: u64) -> SleepPhase {
        match self.phase {
            SleepPhase::Active => {}
            SleepPhase::BacklightFading { level } => {
                if self.wake_pending {
                    ops.set_backlight(self.config.active_backlight);
                    self.finish_wake(now_us);
                } else {
                    let next = level.saturating_sub(self.config.fade_step);
                    ops.set_backlight(next);
                    if next == 0 {
                        self.phase = SleepPhase::WaitingDma;
                    } else {
                        self.phase = SleepPhase::BacklightFading { level: next };
                    }
                }
            }
            SleepPhase::WaitingDma => {
                if !ops.is_dma_busy() {
                    if self.wake_pending {
                        ops.set_backlight(self.config.active_backlight);
                        self.finish_wake(now_us);
                    } else {
                        ops.enter_panel_sleep();
                        self.phase = SleepPhase::PanelSleeping;
                    }
                }
            }
            SleepPhase::PanelSleeping => {
                if self.wake_pending {
                    ops.restore_panel_config();
                    self.phase = SleepPhase::RestoringConfig;
                }
            }
            SleepPhase::RestoringConfig => {
                if self.config.gram_retained {
                    ops.set_backlight(self.config.active_backlight);
                    self.finish_wake(now_us);
                } else {
                    self.phase = SleepPhase::RedrawingFirstFrame;
                }
            }
            SleepPhase::RedrawingFirstFrame => {
                ops.redraw_first_frame();
                ops.set_backlight(self.config.active_backlight);
                self.finish_wake(now_us);
            }
        }
        self.phase
    }

    fn finish_wake(&mut self, now_us: u64) {
        if let Some(start) = self.wake_start_us.take() {
            self.last_recovery_us = Some(now_us.saturating_sub(start));
        }
        self.wake_pending = false;
        self.phase = SleepPhase::Active;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum OpLog {
        Backlight(u8),
        EnterSleep,
        RestoreConfig,
        RedrawFirstFrame,
    }

    struct MockOps {
        dma_busy: bool,
        log: Vec<OpLog>,
    }

    impl MockOps {
        fn new() -> Self {
            Self {
                dma_busy: false,
                log: Vec::new(),
            }
        }
    }

    impl PanelPowerOps for MockOps {
        fn set_backlight(&mut self, level: u8) {
            self.log.push(OpLog::Backlight(level));
        }

        fn is_dma_busy(&self) -> bool {
            self.dma_busy
        }

        fn enter_panel_sleep(&mut self) {
            self.log.push(OpLog::EnterSleep);
        }

        fn restore_panel_config(&mut self) {
            self.log.push(OpLog::RestoreConfig);
        }

        fn redraw_first_frame(&mut self) {
            self.log.push(OpLog::RedrawFirstFrame);
        }
    }

    #[test]
    fn enters_sleep_when_idle() {
        let mut fsm: PanelSleepFsm<u8> = PanelSleepFsm::new(PanelSleepConfig {
            active_backlight: 200,
            fade_step: 100,
            gram_retained: false,
        });
        let mut ops = MockOps::new();

        assert!(fsm.begin_sleep());
        assert_eq!(fsm.step(&mut ops, 10), SleepPhase::BacklightFading { level: 100 });
        assert_eq!(fsm.step(&mut ops, 20), SleepPhase::WaitingDma);
        assert_eq!(fsm.step(&mut ops, 30), SleepPhase::PanelSleeping);
        assert_eq!(
            ops.log,
            std::vec![OpLog::Backlight(100), OpLog::Backlight(0), OpLog::EnterSleep]
        );
    }

    #[test]
    fn wake_during_backlight_fade_preserves_first_input() {
        let mut fsm = PanelSleepFsm::new(PanelSleepConfig::default());
        let mut ops = MockOps::new();

        fsm.begin_sleep();
        fsm.on_input(1u8, 100);
        fsm.on_input(2u8, 110);
        assert_eq!(fsm.step(&mut ops, 150), SleepPhase::Active);
        assert_eq!(fsm.take_wake_input(), Some(1u8));
        assert_eq!(fsm.last_recovery_us(), Some(50));
        assert_eq!(ops.log, std::vec![OpLog::Backlight(255)]);
    }

    #[test]
    fn wake_during_dma_waits_for_dma_then_recovers() {
        let mut fsm = PanelSleepFsm::new(PanelSleepConfig {
            active_backlight: 128,
            fade_step: 128,
            gram_retained: false,
        });
        let mut ops = MockOps::new();
        ops.dma_busy = true;

        fsm.begin_sleep();
        assert_eq!(fsm.step(&mut ops, 10), SleepPhase::WaitingDma);
        fsm.on_input(7u8, 20);
        assert_eq!(fsm.step(&mut ops, 30), SleepPhase::WaitingDma);

        ops.dma_busy = false;
        assert_eq!(fsm.step(&mut ops, 55), SleepPhase::Active);
        assert_eq!(fsm.take_wake_input(), Some(7u8));
        assert_eq!(fsm.last_recovery_us(), Some(35));
        assert_eq!(
            ops.log,
            std::vec![OpLog::Backlight(0), OpLog::Backlight(128)]
        );
    }

    #[test]
    fn wake_from_sleep_without_gram_redraws_before_backlight() {
        let mut fsm = PanelSleepFsm::new(PanelSleepConfig {
            active_backlight: 255,
            fade_step: 255,
            gram_retained: false,
        });
        let mut ops = MockOps::new();

        fsm.begin_sleep();
        assert_eq!(fsm.step(&mut ops, 10), SleepPhase::WaitingDma);
        assert_eq!(fsm.step(&mut ops, 20), SleepPhase::PanelSleeping);
        ops.log.clear();

        fsm.on_input(9u8, 1_000);
        assert_eq!(fsm.step(&mut ops, 1_100), SleepPhase::RestoringConfig);
        assert_eq!(fsm.step(&mut ops, 1_200), SleepPhase::RedrawingFirstFrame);
        assert_eq!(fsm.step(&mut ops, 1_450), SleepPhase::Active);

        assert_eq!(fsm.take_wake_input(), Some(9u8));
        assert_eq!(fsm.last_recovery_us(), Some(450));
        assert_eq!(
            ops.log,
            std::vec![
                OpLog::RestoreConfig,
                OpLog::RedrawFirstFrame,
                OpLog::Backlight(255),
            ]
        );
    }

    #[test]
    fn wake_from_sleep_with_gram_skips_redraw() {
        let mut fsm = PanelSleepFsm::new(PanelSleepConfig {
            active_backlight: 200,
            fade_step: 200,
            gram_retained: true,
        });
        let mut ops = MockOps::new();

        fsm.begin_sleep();
        assert_eq!(fsm.step(&mut ops, 10), SleepPhase::WaitingDma);
        assert_eq!(fsm.step(&mut ops, 20), SleepPhase::PanelSleeping);
        ops.log.clear();

        fsm.on_input(3u8, 500);
        assert_eq!(fsm.step(&mut ops, 550), SleepPhase::RestoringConfig);
        assert_eq!(fsm.step(&mut ops, 620), SleepPhase::Active);

        assert_eq!(fsm.take_wake_input(), Some(3u8));
        assert_eq!(fsm.last_recovery_us(), Some(120));
        assert_eq!(
            ops.log,
            std::vec![OpLog::RestoreConfig, OpLog::Backlight(200)]
        );
    }
}
