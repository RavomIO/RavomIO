//! `#![no_std]` subscription identity manager for external data sources.
//!
//! Tracks active subscriptions by `(sensor, channel, params)` identity across frames so that:
//! - Repeatedly declaring the same subscription in consecutive frames does not restart the stream.
//! - Multiple views sharing a stream keep it alive until the last declaration is removed.
//! - Changing sampling parameters only rebuilds the affected stream.
//! - Failed starts are remembered and not retried on every frame until removed or explicitly reset.

/// Default fixed capacity for [`SubscriptionTable`].
pub const MAX_SUBSCRIPTIONS: usize = 16;

/// Stable identity for an external data subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SubscriptionKey {
    pub sensor: u16,
    pub channel: u16,
    pub params: u64,
}

impl SubscriptionKey {
    /// Creates a subscription identity from sensor id, channel id, and packed/hashed parameters.
    #[inline]
    pub const fn new(sensor: u16, channel: u16, params: u64) -> Self {
        Self {
            sensor,
            channel,
            params,
        }
    }
}

/// Platform backend that actually starts and stops hardware/host data streams.
pub trait SubscriptionBackend {
    type Error;

    fn start(&mut self, key: SubscriptionKey) -> Result<(), Self::Error>;
    fn stop(&mut self, key: SubscriptionKey);
}

/// Summary of actions taken by [`SubscriptionTable::sync`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SubscriptionDiff {
    pub started: usize,
    pub stopped: usize,
    pub failed: usize,
    pub skipped_failed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Active,
    Failed,
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    key: SubscriptionKey,
    state: SlotState,
}

/// Fixed-capacity table that reconciles desired subscriptions against the previous frame.
pub struct SubscriptionTable<const N: usize = MAX_SUBSCRIPTIONS> {
    slots: [Option<Slot>; N],
}

impl<const N: usize> Default for SubscriptionTable<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> SubscriptionTable<N> {
    /// Creates an empty subscription table.
    pub const fn new() -> Self {
        Self { slots: [None; N] }
    }

    /// Returns the number of currently active subscriptions.
    pub fn active_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| matches!(s, Some(slot) if slot.state == SlotState::Active))
            .count()
    }

    /// Returns `true` if `key` is currently active.
    pub fn is_active(&self, key: SubscriptionKey) -> bool {
        self.slots
            .iter()
            .any(|s| matches!(s, Some(slot) if slot.key == key && slot.state == SlotState::Active))
    }

    /// Returns `true` if `key` previously failed to start and is suppressed from per-frame retry.
    pub fn is_failed(&self, key: SubscriptionKey) -> bool {
        self.slots
            .iter()
            .any(|s| matches!(s, Some(slot) if slot.key == key && slot.state == SlotState::Failed))
    }

    /// Clears a failed entry so the next [`Self::sync`] can retry starting it.
    pub fn clear_failed(&mut self, key: SubscriptionKey) -> bool {
        for slot in &mut self.slots {
            if matches!(slot, Some(s) if s.key == key && s.state == SlotState::Failed) {
                *slot = None;
                return true;
            }
        }
        false
    }

    /// Reconciles the table with the `desired` subscriptions for the current frame.
    ///
    /// Duplicate keys in `desired` are treated as a single shared stream.
    pub fn sync<B: SubscriptionBackend>(
        &mut self,
        desired: &[SubscriptionKey],
        backend: &mut B,
    ) -> SubscriptionDiff {
        let mut diff = SubscriptionDiff::default();

        // Stop active streams no longer desired; drop failed entries no longer desired.
        for slot in &mut self.slots {
            if let Some(current) = *slot
                && !desired.contains(&current.key)
            {
                if current.state == SlotState::Active {
                    backend.stop(current.key);
                    diff.stopped += 1;
                }
                *slot = None;
            }
        }

        // Start newly desired unique keys; skip already-active and already-failed keys.
        for (idx, &key) in desired.iter().enumerate() {
            if desired[..idx].contains(&key) {
                continue;
            }
            if let Some(existing) = self.slots.iter().flatten().find(|s| s.key == key) {
                if existing.state == SlotState::Failed {
                    diff.skipped_failed += 1;
                }
                continue;
            }
            if let Some(free) = self.slots.iter_mut().find(|s| s.is_none()) {
                match backend.start(key) {
                    Ok(()) => {
                        *free = Some(Slot {
                            key,
                            state: SlotState::Active,
                        });
                        diff.started += 1;
                    }
                    Err(_) => {
                        *free = Some(Slot {
                            key,
                            state: SlotState::Failed,
                        });
                        diff.failed += 1;
                    }
                }
            }
        }

        diff
    }

    /// Stops all active subscriptions and clears the table.
    pub fn stop_all<B: SubscriptionBackend>(&mut self, backend: &mut B) -> usize {
        let mut stopped = 0;
        for slot in &mut self.slots {
            if let Some(current) = slot.take()
                && current.state == SlotState::Active
            {
                backend.stop(current.key);
                stopped += 1;
            }
        }
        stopped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockBackend {
        started: std::vec::Vec<SubscriptionKey>,
        stopped: std::vec::Vec<SubscriptionKey>,
        fail_key: Option<SubscriptionKey>,
    }

    impl SubscriptionBackend for MockBackend {
        type Error = &'static str;

        fn start(&mut self, key: SubscriptionKey) -> Result<(), Self::Error> {
            self.started.push(key);
            if self.fail_key == Some(key) {
                return Err("boom");
            }
            Ok(())
        }

        fn stop(&mut self, key: SubscriptionKey) {
            self.stopped.push(key);
        }
    }

    #[test]
    fn hundred_redraws_start_once() {
        let mut table = SubscriptionTable::<8>::new();
        let mut backend = MockBackend::default();
        let temp = SubscriptionKey::new(1, 0, 100);

        for frame in 0..100 {
            let diff = table.sync(&[temp], &mut backend);
            if frame == 0 {
                assert_eq!(diff.started, 1);
            } else {
                assert_eq!(diff.started, 0);
                assert_eq!(diff.stopped, 0);
            }
        }

        assert_eq!(backend.started.len(), 1);
        assert_eq!(backend.stopped.len(), 0);
        assert!(table.is_active(temp));
    }

    #[test]
    fn shared_channel_stops_only_when_last_view_exits() {
        let mut table = SubscriptionTable::<8>::new();
        let mut backend = MockBackend::default();
        let shared = SubscriptionKey::new(2, 1, 50);

        // Two views declare the same channel.
        let d1 = table.sync(&[shared, shared], &mut backend);
        assert_eq!(d1.started, 1);
        assert_eq!(table.active_count(), 1);

        // First view exits; second view still needs it.
        let d2 = table.sync(&[shared], &mut backend);
        assert_eq!(d2.stopped, 0);
        assert_eq!(d2.started, 0);
        assert!(table.is_active(shared));

        // Last view exits; stream stops.
        let d3 = table.sync(&[], &mut backend);
        assert_eq!(d3.stopped, 1);
        assert_eq!(table.active_count(), 0);
        assert_eq!(backend.stopped, std::vec![shared]);
    }

    #[test]
    fn changing_params_rebuilds_only_affected_stream() {
        let mut table = SubscriptionTable::<8>::new();
        let mut backend = MockBackend::default();
        let keep = SubscriptionKey::new(1, 0, 10);
        let old_param = SubscriptionKey::new(2, 0, 100);
        let new_param = SubscriptionKey::new(2, 0, 200);

        table.sync(&[keep, old_param], &mut backend);
        assert_eq!(backend.started, std::vec![keep, old_param]);

        let diff = table.sync(&[keep, new_param], &mut backend);
        assert_eq!(diff.stopped, 1);
        assert_eq!(diff.started, 1);
        assert_eq!(backend.stopped, std::vec![old_param]);
        assert_eq!(backend.started, std::vec![keep, old_param, new_param]);
        assert!(table.is_active(keep));
        assert!(!table.is_active(old_param));
        assert!(table.is_active(new_param));
    }

    #[test]
    fn failed_start_is_not_retried_every_frame() {
        let mut table = SubscriptionTable::<8>::new();
        let bad = SubscriptionKey::new(9, 0, 1);
        let mut backend = MockBackend {
            fail_key: Some(bad),
            ..Default::default()
        };

        let d1 = table.sync(&[bad], &mut backend);
        assert_eq!(d1.failed, 1);
        assert!(table.is_failed(bad));
        assert!(!table.is_active(bad));

        for _ in 0..10 {
            let d = table.sync(&[bad], &mut backend);
            assert_eq!(d.started, 0);
            assert_eq!(d.failed, 0);
            assert_eq!(d.skipped_failed, 1);
        }
        assert_eq!(backend.started.len(), 1);

        // Explicit reset allows retry once backend recovers.
        assert!(table.clear_failed(bad));
        backend.fail_key = None;
        let d_retry = table.sync(&[bad], &mut backend);
        assert_eq!(d_retry.started, 1);
        assert!(table.is_active(bad));
    }
}
