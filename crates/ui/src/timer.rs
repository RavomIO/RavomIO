//! Fixed-slot, allocation-free page timer pool inspired by Slint's `Timer`.
//!
//! All timer lifecycle operations (`start`, `stop`, `restart`, `set_interval`,
//! and `exit_page`) are managed through a bounded pool with deterministic
//! diagnostics when slots are exhausted.

/// Timer repetition mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum TimerMode {
    /// Fires once after `interval_ms` and automatically deactivates.
    SingleShot,
    /// Fires repeatedly every `interval_ms` until stopped or the page exits.
    Repeated,
}

/// Errors returned by [`PageTimerPool`] operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum TimerError {
    /// All fixed timer slots are currently occupied.
    SlotsFull { capacity: usize },
    /// A zero millisecond interval is not allowed.
    ZeroInterval,
    /// Handle refers to an inactive or superseded slot.
    InvalidHandle,
}

/// Opaque handle referencing a slot and generation inside a [`PageTimerPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct TimerHandle {
    slot: u16,
    generation: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallbackAction {
    None,
    Stop,
    Restart,
    SetInterval(u32),
}

/// Control handle passed into timer callbacks to safely mutate the firing timer
/// without double-firing or borrowing the pool mutably.
pub struct TimerControl {
    action: CallbackAction,
}

impl TimerControl {
    const fn new() -> Self {
        Self {
            action: CallbackAction::None,
        }
    }

    /// Stops this timer after the callback returns.
    #[inline]
    pub fn stop(&mut self) {
        self.action = CallbackAction::Stop;
    }

    /// Restarts this timer's countdown from the current tick timestamp.
    ///
    /// For a [`TimerMode::SingleShot`] timer, this re-arms it for another shot.
    #[inline]
    pub fn restart(&mut self) {
        self.action = CallbackAction::Restart;
    }

    /// Changes this timer's interval and restarts its countdown from the
    /// current tick timestamp.
    #[inline]
    pub fn set_interval(&mut self, interval_ms: u32) -> Result<(), TimerError> {
        if interval_ms == 0 {
            return Err(TimerError::ZeroInterval);
        }
        self.action = CallbackAction::SetInterval(interval_ms);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct TimerSlot {
    active: bool,
    generation: u16,
    page_id: u16,
    key: u32,
    mode: TimerMode,
    interval_ms: u32,
    next_fire_ms: u32,
}

impl TimerSlot {
    const EMPTY: Self = Self {
        active: false,
        generation: 0,
        page_id: 0,
        key: 0,
        mode: TimerMode::SingleShot,
        interval_ms: 0,
        next_fire_ms: 0,
    };

    fn deactivate(&mut self) {
        self.active = false;
        self.generation = self.generation.wrapping_add(1);
    }
}

/// Returns `true` when `now_ms >= target_ms` in wrapping 32-bit millisecond space.
#[inline]
fn is_due(now_ms: u32, target_ms: u32) -> bool {
    (now_ms.wrapping_sub(target_ms) as i32) >= 0
}

/// Fixed-capacity timer pool scoped by page ID.
pub struct PageTimerPool<const N: usize> {
    slots: [TimerSlot; N],
    dropped_full_count: u32,
}

impl<const N: usize> Default for PageTimerPool<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> PageTimerPool<N> {
    /// Creates an empty timer pool with `N` fixed slots.
    pub const fn new() -> Self {
        Self {
            slots: [TimerSlot::EMPTY; N],
            dropped_full_count: 0,
        }
    }

    /// Maximum number of concurrent timers supported by this pool.
    #[inline]
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Number of currently active timers.
    pub fn active_count(&self) -> usize {
        self.slots.iter().filter(|s| s.active).count()
    }

    /// Number of `start` requests rejected because all slots were occupied.
    #[inline]
    pub const fn dropped_full_count(&self) -> u32 {
        self.dropped_full_count
    }

    /// Starts a timer for `(page_id, key)`.
    ///
    /// If an active timer with the same `(page_id, key)` already exists, it is
    /// updated and restarted in place without allocating a second slot.
    pub fn start(
        &mut self,
        page_id: u16,
        key: u32,
        mode: TimerMode,
        interval_ms: u32,
        now_ms: u32,
    ) -> Result<TimerHandle, TimerError> {
        if interval_ms == 0 {
            return Err(TimerError::ZeroInterval);
        }

        // Reuse existing slot for the same (page_id, key).
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.active && slot.page_id == page_id && slot.key == key {
                slot.mode = mode;
                slot.interval_ms = interval_ms;
                slot.next_fire_ms = now_ms.wrapping_add(interval_ms);
                return Ok(TimerHandle {
                    slot: idx as u16,
                    generation: slot.generation,
                });
            }
        }

        // Allocate a free slot.
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if !slot.active {
                slot.active = true;
                slot.page_id = page_id;
                slot.key = key;
                slot.mode = mode;
                slot.interval_ms = interval_ms;
                slot.next_fire_ms = now_ms.wrapping_add(interval_ms);
                return Ok(TimerHandle {
                    slot: idx as u16,
                    generation: slot.generation,
                });
            }
        }

        self.dropped_full_count = self.dropped_full_count.saturating_add(1);
        Err(TimerError::SlotsFull { capacity: N })
    }

    fn slot_mut(&mut self, handle: TimerHandle) -> Option<&mut TimerSlot> {
        let slot = self.slots.get_mut(handle.slot as usize)?;
        if slot.active && slot.generation == handle.generation {
            Some(slot)
        } else {
            None
        }
    }

    /// Stops a timer by handle. Returns `true` if the timer was active.
    pub fn stop(&mut self, handle: TimerHandle) -> bool {
        if let Some(slot) = self.slot_mut(handle) {
            slot.deactivate();
            true
        } else {
            false
        }
    }

    /// Restarts an active timer from `now_ms`.
    pub fn restart(&mut self, handle: TimerHandle, now_ms: u32) -> Result<(), TimerError> {
        let slot = self.slot_mut(handle).ok_or(TimerError::InvalidHandle)?;
        slot.next_fire_ms = now_ms.wrapping_add(slot.interval_ms);
        Ok(())
    }

    /// Updates the interval of an active timer and restarts it from `now_ms`.
    pub fn set_interval(
        &mut self,
        handle: TimerHandle,
        interval_ms: u32,
        now_ms: u32,
    ) -> Result<(), TimerError> {
        if interval_ms == 0 {
            return Err(TimerError::ZeroInterval);
        }
        let slot = self.slot_mut(handle).ok_or(TimerError::InvalidHandle)?;
        slot.interval_ms = interval_ms;
        slot.next_fire_ms = now_ms.wrapping_add(interval_ms);
        Ok(())
    }

    /// Deactivates all timers bound to `page_id` and returns how many were removed.
    pub fn exit_page(&mut self, page_id: u16) -> usize {
        let mut removed = 0;
        for slot in &mut self.slots {
            if slot.active && slot.page_id == page_id {
                slot.deactivate();
                removed += 1;
            }
        }
        removed
    }

    /// Advances the timer pool to `now_ms`, invoking `on_fire` at most once per
    /// active due slot.
    pub fn tick<F>(&mut self, now_ms: u32, mut on_fire: F) -> usize
    where
        F: FnMut(TimerHandle, u16, u32, &mut TimerControl),
    {
        let mut fired = 0;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            let (active, generation, page_id, key, mode, interval_ms, next_fire_ms) = (
                slot.active,
                slot.generation,
                slot.page_id,
                slot.key,
                slot.mode,
                slot.interval_ms,
                slot.next_fire_ms,
            );

            if !active || !is_due(now_ms, next_fire_ms) {
                continue;
            }

            let handle = TimerHandle {
                slot: idx as u16,
                generation,
            };
            let mut ctrl = TimerControl::new();
            on_fire(handle, page_id, key, &mut ctrl);
            fired += 1;

            match ctrl.action {
                CallbackAction::Stop => slot.deactivate(),
                CallbackAction::Restart => {
                    slot.next_fire_ms = now_ms.wrapping_add(interval_ms);
                }
                CallbackAction::SetInterval(new_interval) => {
                    slot.interval_ms = new_interval;
                    slot.next_fire_ms = now_ms.wrapping_add(new_interval);
                }
                CallbackAction::None => match mode {
                    TimerMode::SingleShot => slot.deactivate(),
                    TimerMode::Repeated => {
                        slot.next_fire_ms = now_ms.wrapping_add(interval_ms);
                    }
                },
            }
        }
        fired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_start_reuses_slot_without_creating_second_timer() {
        let mut pool: PageTimerPool<2> = PageTimerPool::new();
        let h1 = pool.start(1, 10, TimerMode::Repeated, 100, 0).unwrap();
        let h2 = pool.start(1, 10, TimerMode::Repeated, 250, 50).unwrap();

        assert_eq!(h1, h2);
        assert_eq!(pool.active_count(), 1);
        assert_eq!(pool.dropped_full_count(), 0);

        let mut fires = 0;
        // Old deadline (100) must not fire after restart at 50 with interval 250.
        assert_eq!(pool.tick(100, |_, _, _, _| fires += 1), 0);
        assert_eq!(fires, 0);

        assert_eq!(pool.tick(300, |_, _, _, _| fires += 1), 1);
        assert_eq!(fires, 1);
    }

    #[test]
    fn page_exit_unbinds_all_timers_for_that_page() {
        let mut pool: PageTimerPool<4> = PageTimerPool::new();
        pool.start(1, 1, TimerMode::Repeated, 10, 0).unwrap();
        pool.start(1, 2, TimerMode::SingleShot, 20, 0).unwrap();
        pool.start(2, 1, TimerMode::Repeated, 10, 0).unwrap();

        assert_eq!(pool.exit_page(1), 2);
        assert_eq!(pool.active_count(), 1);

        let mut pages = [0u16; 4];
        let mut count = 0;
        pool.tick(100, |_, page_id, _, _| {
            pages[count] = page_id;
            count += 1;
        });
        assert_eq!(count, 1);
        assert_eq!(pages[0], 2);
    }

    #[test]
    fn callback_restart_and_set_interval_do_not_double_fire() {
        let mut pool: PageTimerPool<2> = PageTimerPool::new();
        pool.start(1, 1, TimerMode::Repeated, 50, 0).unwrap();
        pool.start(1, 2, TimerMode::SingleShot, 50, 0).unwrap();

        let mut key1_fires = 0;
        let mut key2_fires = 0;
        let fired = pool.tick(50, |_, _, key, ctrl| match key {
            1 => {
                key1_fires += 1;
                ctrl.set_interval(200).unwrap();
            }
            2 => {
                key2_fires += 1;
                ctrl.restart();
            }
            _ => {}
        });
        assert_eq!(fired, 2);
        assert_eq!(key1_fires, 1);
        assert_eq!(key2_fires, 1);

        // Next tick at t=100 fires only key 2 (re-armed at 50+50=100), not key 1 (50+200=250).
        let fired = pool.tick(100, |_, _, key, _| match key {
            1 => key1_fires += 1,
            2 => key2_fires += 1,
            _ => {}
        });
        assert_eq!(fired, 1);
        assert_eq!(key1_fires, 1);
        assert_eq!(key2_fires, 2);

        // Key 2 was SingleShot and did not restart again, so it is now inactive.
        assert_eq!(pool.active_count(), 1);
        let fired = pool.tick(250, |_, _, key, _| {
            if key == 1 {
                key1_fires += 1;
            }
        });
        assert_eq!(fired, 1);
        assert_eq!(key1_fires, 2);
    }

    #[test]
    fn callback_stop_and_slot_exhaustion_diagnostics() {
        let mut pool: PageTimerPool<1> = PageTimerPool::new();
        let h = pool.start(1, 1, TimerMode::Repeated, 10, 0).unwrap();

        assert_eq!(
            pool.start(1, 2, TimerMode::Repeated, 10, 0),
            Err(TimerError::SlotsFull { capacity: 1 })
        );
        assert_eq!(pool.dropped_full_count(), 1);
        assert_eq!(
            pool.start(1, 1, TimerMode::Repeated, 0, 0),
            Err(TimerError::ZeroInterval)
        );

        let mut fires = 0;
        pool.tick(10, |_, _, _, ctrl| {
            fires += 1;
            ctrl.stop();
        });
        assert_eq!(fires, 1);
        assert_eq!(pool.active_count(), 0);
        assert_eq!(pool.restart(h, 20), Err(TimerError::InvalidHandle));
    }
}
