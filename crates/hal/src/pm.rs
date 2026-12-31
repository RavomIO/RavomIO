//! `#![no_std]`, zero-heap multi-peripheral suspend/resume coordinator with reverse-order rollback.
//!
//! Inspired by Zephyr's device power management coordination: when entering sleep, peripherals are
//! suspended in explicit dependency order (`Panel -> Backlight -> Touch -> Bus`). If any step
//! fails, only the devices that have already been suspended are resumed in exact reverse order
//! (`Bus -> Touch -> Backlight -> Panel`), recording both the original failure and every rollback
//! outcome. If rollback is incomplete, the coordinator enters [`PmCoordinatorState::RecoveryIncomplete`]
//! and refuses to report ready until a subsequent [`PmCoordinator::resume_all`] succeeds.

/// Managed peripheral participating in coordinated sleep/wake transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PmDevice {
    Panel,
    Backlight,
    Touch,
    Bus,
}

impl PmDevice {
    /// Explicit dependency order for entering sleep.
    pub const SUSPEND_ORDER: [Self; 4] = [Self::Panel, Self::Backlight, Self::Touch, Self::Bus];

    /// Exact reverse order for resuming or rolling back a partial suspend.
    pub const RESUME_ORDER: [Self; 4] = [Self::Bus, Self::Touch, Self::Backlight, Self::Panel];

    /// Stable array index (`0..4`) corresponding to [`Self::SUSPEND_ORDER`].
    #[inline]
    pub const fn index(self) -> usize {
        match self {
            Self::Panel => 0,
            Self::Backlight => 1,
            Self::Touch => 2,
            Self::Bus => 3,
        }
    }
}

/// Power state tracked for an individual [`PmDevice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DevicePmState {
    Active,
    Suspended,
    ResumeFailed,
}

/// Aggregate state of [`PmCoordinator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PmCoordinatorState {
    /// All devices are active and ready.
    Active,
    /// All devices have been suspended cleanly.
    Suspended,
    /// At least one device failed to resume during rollback or wake; not ready.
    RecoveryIncomplete,
}

/// Per-device resume/rollback outcomes indexed by [`PmDevice::index`].
pub type ResumeResults<E> = [Option<Result<(), E>>; 4];

/// Failure report returned when [`PmCoordinator::suspend_all`] aborts and rolls back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SuspendFailure<E> {
    /// Device whose `suspend` call failed.
    pub failed_device: PmDevice,
    /// Original error returned by `suspend`.
    pub cause: E,
    /// Per-device rollback outcome indexed by [`PmDevice::index`].
    ///
    /// `None` means the device was not suspended when the failure occurred and was therefore not
    /// resumed during rollback.
    pub resume_results: ResumeResults<E>,
    /// `true` when at least one already-suspended device failed to resume during rollback.
    pub incomplete: bool,
}

impl<E> SuspendFailure<E> {
    /// Returns the rollback result for `device`, or `None` if it was not resumed.
    #[inline]
    pub const fn resume_result(&self, device: PmDevice) -> Option<&Result<(), E>> {
        self.resume_results[device.index()].as_ref()
    }

    /// Returns `true` when every already-suspended device was resumed cleanly.
    #[inline]
    pub const fn all_resumed(&self) -> bool {
        !self.incomplete
    }
}

/// Failure report returned when [`PmCoordinator::resume_all`] cannot restore every device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ResumeFailure<E> {
    /// Per-device resume outcome indexed by [`PmDevice::index`].
    ///
    /// `None` means the device was already [`DevicePmState::Active`] and skipped.
    pub resume_results: ResumeResults<E>,
}

impl<E> ResumeFailure<E> {
    /// Returns the resume result for `device`, or `None` if it was already active.
    #[inline]
    pub const fn resume_result(&self, device: PmDevice) -> Option<&Result<(), E>> {
        self.resume_results[device.index()].as_ref()
    }
}

/// Hardware operations invoked by [`PmCoordinator`].
pub trait PmDeviceOps {
    type Error: Copy;

    fn suspend(&mut self, device: PmDevice) -> Result<(), Self::Error>;
    fn resume(&mut self, device: PmDevice) -> Result<(), Self::Error>;
}

/// Deterministic coordinator for multi-peripheral suspend and reverse-order rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PmCoordinator {
    states: [DevicePmState; 4],
    state: PmCoordinatorState,
    pending_input: bool,
}

impl Default for PmCoordinator {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl PmCoordinator {
    /// Creates a coordinator with all devices in [`DevicePmState::Active`].
    #[inline]
    pub const fn new() -> Self {
        Self {
            states: [DevicePmState::Active; 4],
            state: PmCoordinatorState::Active,
            pending_input: false,
        }
    }

    /// Current aggregate coordinator state.
    #[inline]
    pub const fn state(&self) -> PmCoordinatorState {
        self.state
    }

    /// Current tracked state of `device`.
    #[inline]
    pub const fn device_state(&self, device: PmDevice) -> DevicePmState {
        self.states[device.index()]
    }

    /// Returns `true` only when every device is active and recovery is complete.
    #[inline]
    pub const fn is_ready(&self) -> bool {
        matches!(self.state, PmCoordinatorState::Active)
    }

    /// Returns `true` when all devices are suspended.
    #[inline]
    pub const fn is_suspended(&self) -> bool {
        matches!(self.state, PmCoordinatorState::Suspended)
    }

    /// Returns `true` if input arrived while sleeping or rolling back.
    #[inline]
    pub const fn has_pending_input(&self) -> bool {
        self.pending_input
    }

    /// Records that input is pending handling after wake/recovery.
    #[inline]
    pub fn mark_pending_input(&mut self) {
        self.pending_input = true;
    }

    /// Clears the pending-input flag once the caller has drained input events.
    #[inline]
    pub fn clear_pending_input(&mut self) {
        self.pending_input = false;
    }

    /// Suspends all non-suspended devices in [`PmDevice::SUSPEND_ORDER`].
    ///
    /// - If already [`PmCoordinatorState::Suspended`], returns `Ok(())` without calling `ops`.
    /// - If any step fails, resumes only the devices already in [`DevicePmState::Suspended`] in
    ///   [`PmDevice::RESUME_ORDER`], recording both the original failure and every rollback result.
    /// - If any rollback resume fails, sets [`PmCoordinatorState::RecoveryIncomplete`] so
    ///   [`Self::is_ready`] returns `false`.
    pub fn suspend_all<Ops: PmDeviceOps>(
        &mut self,
        ops: &mut Ops,
    ) -> Result<(), SuspendFailure<Ops::Error>> {
        if self.state == PmCoordinatorState::Suspended {
            return Ok(());
        }

        for device in PmDevice::SUSPEND_ORDER {
            if self.states[device.index()] == DevicePmState::Suspended {
                continue;
            }
            match ops.suspend(device) {
                Ok(()) => {
                    self.states[device.index()] = DevicePmState::Suspended;
                }
                Err(cause) => {
                    let (resume_results, incomplete) = self.rollback_suspended(ops);
                    self.state = if incomplete {
                        PmCoordinatorState::RecoveryIncomplete
                    } else {
                        PmCoordinatorState::Active
                    };
                    return Err(SuspendFailure {
                        failed_device: device,
                        cause,
                        resume_results,
                        incomplete,
                    });
                }
            }
        }

        self.state = PmCoordinatorState::Suspended;
        Ok(())
    }

    /// Resumes every non-[`DevicePmState::Active`] device in [`PmDevice::RESUME_ORDER`].
    ///
    /// - If already [`PmCoordinatorState::Active`], returns `Ok(())` without calling `ops`.
    /// - If any resume fails, retains [`PmCoordinatorState::RecoveryIncomplete`] and leaves the
    ///   failing device in [`DevicePmState::ResumeFailed`] so the next call has a deterministic
    ///   starting point.
    pub fn resume_all<Ops: PmDeviceOps>(
        &mut self,
        ops: &mut Ops,
    ) -> Result<(), ResumeFailure<Ops::Error>> {
        if self.state == PmCoordinatorState::Active {
            return Ok(());
        }

        let mut resume_results = [None; 4];
        let mut incomplete = false;
        for device in PmDevice::RESUME_ORDER {
            if self.states[device.index()] == DevicePmState::Active {
                continue;
            }
            match ops.resume(device) {
                Ok(()) => {
                    self.states[device.index()] = DevicePmState::Active;
                    resume_results[device.index()] = Some(Ok(()));
                }
                Err(err) => {
                    self.states[device.index()] = DevicePmState::ResumeFailed;
                    resume_results[device.index()] = Some(Err(err));
                    incomplete = true;
                }
            }
        }

        if incomplete {
            self.state = PmCoordinatorState::RecoveryIncomplete;
            Err(ResumeFailure { resume_results })
        } else {
            self.state = PmCoordinatorState::Active;
            Ok(())
        }
    }

    fn rollback_suspended<Ops: PmDeviceOps>(
        &mut self,
        ops: &mut Ops,
    ) -> (ResumeResults<Ops::Error>, bool) {
        let mut resume_results = [None; 4];
        let mut incomplete = false;
        for device in PmDevice::RESUME_ORDER {
            if self.states[device.index()] != DevicePmState::Suspended {
                continue;
            }
            match ops.resume(device) {
                Ok(()) => {
                    self.states[device.index()] = DevicePmState::Active;
                    resume_results[device.index()] = Some(Ok(()));
                }
                Err(err) => {
                    self.states[device.index()] = DevicePmState::ResumeFailed;
                    resume_results[device.index()] = Some(Err(err));
                    incomplete = true;
                }
            }
        }
        (resume_results, incomplete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern crate std;
    use std::vec;
    use std::vec::Vec;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Op {
        Suspend(PmDevice),
        Resume(PmDevice),
    }

    #[derive(Default)]
    struct MockOps {
        log: Vec<Op>,
        fail_suspend: Option<PmDevice>,
        fail_resume: Option<PmDevice>,
    }

    impl PmDeviceOps for MockOps {
        type Error = u8;

        fn suspend(&mut self, device: PmDevice) -> Result<(), Self::Error> {
            self.log.push(Op::Suspend(device));
            if self.fail_suspend == Some(device) {
                Err(10 + device.index() as u8)
            } else {
                Ok(())
            }
        }

        fn resume(&mut self, device: PmDevice) -> Result<(), Self::Error> {
            self.log.push(Op::Resume(device));
            if self.fail_resume == Some(device) {
                Err(20 + device.index() as u8)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn suspend_and_resume_follow_dependency_order_and_are_idempotent() {
        let mut pm = PmCoordinator::new();
        let mut ops = MockOps::default();

        assert!(pm.is_ready());
        assert_eq!(pm.suspend_all(&mut ops), Ok(()));
        assert!(pm.is_suspended());
        assert!(!pm.is_ready());
        assert_eq!(
            ops.log,
            vec![
                Op::Suspend(PmDevice::Panel),
                Op::Suspend(PmDevice::Backlight),
                Op::Suspend(PmDevice::Touch),
                Op::Suspend(PmDevice::Bus),
            ]
        );

        // Idempotent suspend performs no extra ops.
        ops.log.clear();
        assert_eq!(pm.suspend_all(&mut ops), Ok(()));
        assert!(ops.log.is_empty());

        // Resume runs in exact reverse order.
        assert_eq!(pm.resume_all(&mut ops), Ok(()));
        assert!(pm.is_ready());
        assert_eq!(
            ops.log,
            vec![
                Op::Resume(PmDevice::Bus),
                Op::Resume(PmDevice::Touch),
                Op::Resume(PmDevice::Backlight),
                Op::Resume(PmDevice::Panel),
            ]
        );

        // Idempotent resume performs no extra ops.
        ops.log.clear();
        assert_eq!(pm.resume_all(&mut ops), Ok(()));
        assert!(ops.log.is_empty());
    }

    #[test]
    fn inject_suspend_failure_at_each_step_rolls_back_only_suspended_devices() {
        for (fail_idx, &fail_dev) in PmDevice::SUSPEND_ORDER.iter().enumerate() {
            let mut pm = PmCoordinator::new();
            let mut ops = MockOps {
                fail_suspend: Some(fail_dev),
                ..MockOps::default()
            };

            let err = pm.suspend_all(&mut ops).expect_err("suspend must fail");
            assert_eq!(err.failed_device, fail_dev);
            assert_eq!(err.cause, 10 + fail_dev.index() as u8);
            assert!(err.all_resumed());
            assert!(pm.is_ready());

            let mut expected = Vec::new();
            for &d in &PmDevice::SUSPEND_ORDER[..=fail_idx] {
                expected.push(Op::Suspend(d));
            }
            for &d in PmDevice::SUSPEND_ORDER[..fail_idx].iter().rev() {
                expected.push(Op::Resume(d));
            }
            assert_eq!(ops.log, expected);

            for &d in &PmDevice::SUSPEND_ORDER[..fail_idx] {
                assert_eq!(err.resume_result(d), Some(&Ok(())));
                assert_eq!(pm.device_state(d), DevicePmState::Active);
            }
            for &d in &PmDevice::SUSPEND_ORDER[fail_idx..] {
                assert_eq!(err.resume_result(d), None);
                assert_eq!(pm.device_state(d), DevicePmState::Active);
            }
        }
    }

    #[test]
    fn incomplete_rollback_blocks_ready_and_retries_deterministically() {
        let mut pm = PmCoordinator::new();
        pm.mark_pending_input();
        assert!(pm.has_pending_input());

        // Bus suspend fails, and Touch fails to resume during rollback.
        let mut ops = MockOps {
            fail_suspend: Some(PmDevice::Bus),
            fail_resume: Some(PmDevice::Touch),
            ..MockOps::default()
        };

        let err = pm.suspend_all(&mut ops).expect_err("suspend must fail");
        assert_eq!(err.failed_device, PmDevice::Bus);
        assert!(err.incomplete);
        assert!(!err.all_resumed());
        assert_eq!(pm.state(), PmCoordinatorState::RecoveryIncomplete);
        assert!(!pm.is_ready());
        assert_eq!(pm.device_state(PmDevice::Touch), DevicePmState::ResumeFailed);
        assert_eq!(pm.device_state(PmDevice::Backlight), DevicePmState::Active);
        assert_eq!(pm.device_state(PmDevice::Panel), DevicePmState::Active);
        assert_eq!(pm.device_state(PmDevice::Bus), DevicePmState::Active);
        assert!(pm.has_pending_input());

        // Next recovery attempt retries only the non-active device (Touch).
        ops.log.clear();
        ops.fail_resume = None;
        assert_eq!(pm.resume_all(&mut ops), Ok(()));
        assert_eq!(ops.log, vec![Op::Resume(PmDevice::Touch)]);
        assert!(pm.is_ready());
        assert!(pm.has_pending_input());
        pm.clear_pending_input();
        assert!(!pm.has_pending_input());
    }
}
