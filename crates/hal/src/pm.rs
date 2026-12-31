//! Bounded, `#![no_std]` runtime power-management reference counting.
//!
//! Inspired by Zephyr's `device_runtime` model, [`PowerManager`] coordinates
//! active consumer counts across peripherals (e.g., display and touch) and
//! their shared parent bus without requiring an RTOS or heap allocation.
//!
//! - The first consumer acquiring a device resumes its parent dependency first,
//!   then the device itself.
//! - Releasing a device while another consumer still holds the shared parent
//!   keeps the parent powered on.
//! - Duplicate releases return [`PmError::NotActive`] without underflowing.
//! - Power-on failures roll back any parent acquisitions so reference counts
//!   never leak.

/// Error returned by [`PowerManager`] operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PmError<E> {
    /// Device or parent index is out of bounds (`>= N`).
    InvalidDevice,
    /// Active user count would overflow `u16::MAX`.
    Overflow,
    /// Release was called on a device with zero active users.
    NotActive,
    /// A parent chain cycle or depth exceeding `N` was encountered.
    CycleDetected,
    /// The underlying [`PowerOps`] backend returned an error.
    Backend(E),
}

/// Hardware power-state callback implemented by a board or mock test harness.
pub trait PowerOps {
    /// Error type returned on resume or suspend failure.
    type Error;

    /// Transition device `id` from suspended to active.
    fn resume(&mut self, id: usize) -> Result<(), Self::Error>;

    /// Transition device `id` from active to suspended.
    fn suspend(&mut self, id: usize) -> Result<(), Self::Error>;
}

/// Per-device runtime power state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PowerNode {
    parent: Option<usize>,
    users: u16,
    active: bool,
}

impl PowerNode {
    const fn new(parent: Option<usize>) -> Self {
        Self {
            parent,
            users: 0,
            active: false,
        }
    }
}

/// Bounded device runtime power manager for `N` devices.
#[derive(Debug)]
pub struct PowerManager<const N: usize, O> {
    nodes: [PowerNode; N],
    ops: O,
}

impl<const N: usize, O: PowerOps> PowerManager<N, O> {
    /// Create a power manager with explicit parent links per device index.
    pub fn new(parents: [Option<usize>; N], ops: O) -> Self {
        let mut nodes = [PowerNode::new(None); N];
        let mut i = 0;
        while i < N {
            nodes[i] = PowerNode::new(parents[i]);
            i += 1;
        }
        Self { nodes, ops }
    }

    /// Borrow the underlying [`PowerOps`] implementation.
    pub fn ops(&self) -> &O {
        &self.ops
    }

    /// Mutably borrow the underlying [`PowerOps`] implementation.
    pub fn ops_mut(&mut self) -> &mut O {
        &mut self.ops
    }

    /// Active consumer count for device `id`, or `None` if out of bounds.
    pub fn users(&self, id: usize) -> Option<u16> {
        self.nodes.get(id).map(|n| n.users)
    }

    /// Whether device `id` is currently powered on, or `None` if out of bounds.
    pub fn is_active(&self, id: usize) -> Option<bool> {
        self.nodes.get(id).map(|n| n.active)
    }

    /// Acquire one runtime usage reference on device `id`.
    ///
    /// Resumes the parent dependency chain before resuming `id` on the `0 -> 1`
    /// transition. On any error, parent references acquired during this call are
    /// rolled back so no count is leaked.
    pub fn acquire(&mut self, id: usize) -> Result<(), PmError<O::Error>> {
        let chain = self.collect_chain(id)?;
        let len = chain.1;

        // Pre-check overflow across the whole chain before touching hardware.
        let mut i = 0;
        while i < len {
            let idx = chain.0[i];
            if self.nodes[idx].users == u16::MAX {
                return Err(PmError::Overflow);
            }
            i += 1;
        }

        // Acquire from root parent down to leaf device.
        let mut acquired = 0;
        while acquired < len {
            let idx = chain.0[len - 1 - acquired];
            if self.nodes[idx].users == 0 {
                if let Err(err) = self.ops.resume(idx) {
                    // Roll back previously acquired ancestors in reverse order.
                    while acquired > 0 {
                        acquired -= 1;
                        let rb = chain.0[len - 1 - acquired];
                        let prev = self.nodes[rb].users.saturating_sub(1);
                        self.nodes[rb].users = prev;
                        if prev == 0 && self.ops.suspend(rb).is_ok() {
                            self.nodes[rb].active = false;
                        }
                    }
                    return Err(PmError::Backend(err));
                }
                self.nodes[idx].active = true;
            }
            self.nodes[idx].users += 1;
            acquired += 1;
        }
        Ok(())
    }

    /// Release one runtime usage reference on device `id`.
    ///
    /// Suspends `id` on the `1 -> 0` transition and then releases its parent
    /// chain. Returns [`PmError::NotActive`] on duplicate release without
    /// modifying any counts.
    pub fn release(&mut self, id: usize) -> Result<(), PmError<O::Error>> {
        let chain = self.collect_chain(id)?;
        let len = chain.1;

        if self.nodes[id].users == 0 {
            return Err(PmError::NotActive);
        }

        // Release from leaf device up to root parent.
        let mut i = 0;
        while i < len {
            let idx = chain.0[i];
            if self.nodes[idx].users == 0 {
                return Err(PmError::NotActive);
            }
            if self.nodes[idx].users == 1 {
                if let Err(err) = self.ops.suspend(idx) {
                    return Err(PmError::Backend(err));
                }
                self.nodes[idx].active = false;
            }
            self.nodes[idx].users -= 1;
            i += 1;
        }
        Ok(())
    }

    /// Collect `[id, parent, grandparent, ...]` bounded by `N`.
    fn collect_chain(&self, id: usize) -> Result<([usize; N], usize), PmError<O::Error>> {
        if id >= N {
            return Err(PmError::InvalidDevice);
        }
        let mut chain = [0usize; N];
        let mut len = 0;
        let mut cur = Some(id);
        while let Some(idx) = cur {
            if idx >= N {
                return Err(PmError::InvalidDevice);
            }
            if len >= N {
                return Err(PmError::CycleDetected);
            }
            chain[len] = idx;
            len += 1;
            cur = self.nodes[idx].parent;
        }
        Ok((chain, len))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUS: usize = 0;
    const DISPLAY: usize = 1;
    const TOUCH: usize = 2;

    #[derive(Debug, Default)]
    struct MockOps {
        fail_resume: Option<usize>,
        events: [(usize, bool); 16],
        event_len: usize,
    }

    impl MockOps {
        fn record(&mut self, id: usize, on: bool) {
            self.events[self.event_len] = (id, on);
            self.event_len += 1;
        }

        fn events(&self) -> &[(usize, bool)] {
            &self.events[..self.event_len]
        }
    }

    impl PowerOps for MockOps {
        type Error = &'static str;

        fn resume(&mut self, id: usize) -> Result<(), Self::Error> {
            if self.fail_resume == Some(id) {
                return Err("resume failed");
            }
            self.record(id, true);
            Ok(())
        }

        fn suspend(&mut self, id: usize) -> Result<(), Self::Error> {
            self.record(id, false);
            Ok(())
        }
    }

    fn new_pm(ops: MockOps) -> PowerManager<3, MockOps> {
        PowerManager::new([None, Some(BUS), Some(BUS)], ops)
    }

    #[test]
    fn shared_bus_stays_on_while_display_dma_active() {
        let mut pm = new_pm(MockOps::default());

        // Display starts DMA, then touch wakes up on the same bus.
        pm.acquire(DISPLAY).unwrap();
        pm.acquire(TOUCH).unwrap();
        assert_eq!(pm.users(BUS), Some(2));
        assert_eq!(pm.is_active(BUS), Some(true));

        // Touch finishes while display DMA is still running.
        pm.release(TOUCH).unwrap();
        assert_eq!(pm.is_active(TOUCH), Some(false));
        assert_eq!(pm.users(BUS), Some(1));
        assert_eq!(pm.is_active(BUS), Some(true));

        // Display DMA completes: display suspends first, then shared bus.
        pm.release(DISPLAY).unwrap();
        assert_eq!(pm.users(BUS), Some(0));
        assert_eq!(pm.is_active(BUS), Some(false));
        assert_eq!(
            pm.ops().events(),
            &[
                (BUS, true),
                (DISPLAY, true),
                (TOUCH, true),
                (TOUCH, false),
                (DISPLAY, false),
                (BUS, false),
            ]
        );
    }

    #[test]
    fn duplicate_release_is_rejected_without_underflow() {
        let mut pm = new_pm(MockOps::default());

        assert_eq!(pm.release(DISPLAY), Err(PmError::NotActive));
        pm.acquire(DISPLAY).unwrap();
        pm.acquire(TOUCH).unwrap();
        pm.release(TOUCH).unwrap();
        assert_eq!(pm.release(TOUCH), Err(PmError::NotActive));

        // Display and shared bus remain untouched.
        assert_eq!(pm.users(DISPLAY), Some(1));
        assert_eq!(pm.users(BUS), Some(1));
        assert_eq!(pm.is_active(BUS), Some(true));
    }

    #[test]
    fn child_resume_failure_rolls_back_parent_count() {
        let ops = MockOps {
            fail_resume: Some(DISPLAY),
            ..Default::default()
        };
        let mut pm = new_pm(ops);

        assert_eq!(pm.acquire(DISPLAY), Err(PmError::Backend("resume failed")));
        assert_eq!(pm.users(DISPLAY), Some(0));
        assert_eq!(pm.is_active(DISPLAY), Some(false));
        assert_eq!(pm.users(BUS), Some(0));
        assert_eq!(pm.is_active(BUS), Some(false));
        assert_eq!(pm.ops().events(), &[(BUS, true), (BUS, false)]);
    }

    #[test]
    fn parent_resume_failure_does_not_leak_or_resume_child() {
        let ops = MockOps {
            fail_resume: Some(BUS),
            ..Default::default()
        };
        let mut pm = new_pm(ops);

        assert_eq!(pm.acquire(TOUCH), Err(PmError::Backend("resume failed")));
        assert_eq!(pm.users(BUS), Some(0));
        assert_eq!(pm.is_active(BUS), Some(false));
        assert_eq!(pm.users(TOUCH), Some(0));
        assert_eq!(pm.is_active(TOUCH), Some(false));
        assert!(pm.ops().events().is_empty());
    }
}
