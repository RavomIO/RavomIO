//! Bounded `#![no_std]` event queue with overflow diagnostics and key-bitmap recovery.
//!
//! When a key edge (`KeyPress` / `KeyRelease`) is dropped due to queue overflow,
//! [`OverflowFlags::needs_key_resync`] is latched and cannot be cleared by
//! [`BoundedEventQueue::clear_overflow`] until a valid [`KeySnapshot`] is applied
//! through [`EventRecoveryState::apply_snapshot`]. Continuous samples
//! (`AnalogSample`) record drop counts without forcing a key resync.

/// Event delivered from an ISR / input producer into the UI task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    KeyPress {
        bit: u8,
        timestamp_ms: u32,
    },
    KeyRelease {
        bit: u8,
        timestamp_ms: u32,
    },
    AnalogSample {
        channel: u8,
        value: i16,
        timestamp_ms: u32,
    },
}

/// Queryable overflow diagnostics for [`BoundedEventQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OverflowFlags {
    pub dropped_press: u32,
    pub dropped_release: u32,
    pub dropped_continuous: u32,
    pub needs_key_resync: bool,
}

impl OverflowFlags {
    /// Returns `true` if any event has been dropped or a key resync is pending.
    #[inline]
    pub const fn is_overloaded(&self) -> bool {
        self.needs_key_resync
            || self.dropped_press > 0
            || self.dropped_release > 0
            || self.dropped_continuous > 0
    }

    /// Total number of dropped events across all categories.
    #[inline]
    pub const fn total_dropped(&self) -> u32 {
        self.dropped_press
            .saturating_add(self.dropped_release)
            .saturating_add(self.dropped_continuous)
    }
}

/// Authoritative key-state bitmap snapshot used to recover after dropped key edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySnapshot {
    pub bitmap: u32,
    pub seq: u32,
}

/// Fixed-capacity FIFO event queue with overflow tracking.
pub struct BoundedEventQueue<const N: usize> {
    buf: [Option<InputEvent>; N],
    head: usize,
    len: usize,
    high_water: usize,
    overflow: OverflowFlags,
}

impl<const N: usize> Default for BoundedEventQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> BoundedEventQueue<N> {
    /// Creates an empty bounded event queue.
    pub const fn new() -> Self {
        Self {
            buf: [None; N],
            head: 0,
            len: 0,
            high_water: 0,
            overflow: OverflowFlags {
                dropped_press: 0,
                dropped_release: 0,
                dropped_continuous: 0,
                needs_key_resync: false,
            },
        }
    }

    /// Enqueues an event. Returns `false` and updates overflow flags if the queue is full.
    pub fn push(&mut self, event: InputEvent) -> bool {
        if N == 0 || self.len == N {
            match event {
                InputEvent::KeyPress { .. } => {
                    self.overflow.dropped_press = self.overflow.dropped_press.saturating_add(1);
                    self.overflow.needs_key_resync = true;
                }
                InputEvent::KeyRelease { .. } => {
                    self.overflow.dropped_release = self.overflow.dropped_release.saturating_add(1);
                    self.overflow.needs_key_resync = true;
                }
                InputEvent::AnalogSample { .. } => {
                    self.overflow.dropped_continuous =
                        self.overflow.dropped_continuous.saturating_add(1);
                }
            }
            return false;
        }

        let tail = (self.head + self.len) % N;
        self.buf[tail] = Some(event);
        self.len += 1;
        if self.len > self.high_water {
            self.high_water = self.len;
        }
        true
    }

    /// Pops the oldest event in FIFO order.
    pub fn pop(&mut self) -> Option<InputEvent> {
        if self.len == 0 || N == 0 {
            return None;
        }
        let event = self.buf[self.head].take();
        self.head = (self.head + 1) % N;
        self.len -= 1;
        event
    }

    /// Current number of queued events.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the queue contains no events.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` when the queue is at capacity.
    #[inline]
    pub const fn is_full(&self) -> bool {
        self.len == N
    }

    /// Peak occupancy observed since creation.
    #[inline]
    pub const fn high_water(&self) -> usize {
        self.high_water
    }

    /// Returns a copy of the current overflow diagnostic flags.
    #[inline]
    pub const fn overflow_flags(&self) -> OverflowFlags {
        self.overflow
    }

    /// Returns `true` when a key-bitmap resync snapshot is required before trusting key edges.
    #[inline]
    pub const fn needs_key_resync(&self) -> bool {
        self.overflow.needs_key_resync
    }

    /// Returns `true` when the producer should supply a [`KeySnapshot`].
    #[inline]
    pub const fn request_key_resync(&self) -> bool {
        self.overflow.needs_key_resync
    }

    /// Clears only the continuous-sample drop counter. Key resync flags are preserved.
    pub fn clear_continuous_overflow(&mut self) {
        self.overflow.dropped_continuous = 0;
    }

    /// Attempts to clear overflow flags.
    ///
    /// Returns `false` without clearing flags if `needs_key_resync` is still latched,
    /// ensuring diagnostic flags cannot be cleared before snapshot recovery completes.
    pub fn clear_overflow(&mut self) -> bool {
        if self.overflow.needs_key_resync {
            return false;
        }
        self.overflow = OverflowFlags::default();
        true
    }

    fn reset_overflow_after_snapshot(&mut self) {
        self.overflow = OverflowFlags::default();
    }
}

/// Consumer-side key state tracker that suppresses edge inference until snapshot recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EventRecoveryState {
    keys: u32,
    awaiting_snapshot: bool,
    last_snapshot_seq: Option<u32>,
}

impl EventRecoveryState {
    /// Creates a recovery tracker with all keys released.
    pub const fn new() -> Self {
        Self {
            keys: 0,
            awaiting_snapshot: false,
            last_snapshot_seq: None,
        }
    }

    /// Current known key bitmap.
    #[inline]
    pub const fn keys(&self) -> u32 {
        self.keys
    }

    /// Returns whether key `bit` is currently considered pressed.
    #[inline]
    pub const fn is_pressed(&self, bit: u8) -> bool {
        bit < 32 && (self.keys & (1u32 << bit)) != 0
    }

    /// Returns `true` while waiting for a valid [`KeySnapshot`].
    #[inline]
    pub const fn is_awaiting_snapshot(&self) -> bool {
        self.awaiting_snapshot
    }

    /// Consumes the next event from `queue`.
    ///
    /// If the queue latched `needs_key_resync`, key edges are not applied to `keys`
    /// until [`Self::apply_snapshot`] succeeds.
    pub fn consume_next<const N: usize>(
        &mut self,
        queue: &mut BoundedEventQueue<N>,
    ) -> Option<InputEvent> {
        if queue.needs_key_resync() {
            self.awaiting_snapshot = true;
        }
        let event = queue.pop()?;
        if !self.awaiting_snapshot {
            match event {
                InputEvent::KeyPress { bit, .. } if bit < 32 => {
                    self.keys |= 1u32 << bit;
                }
                InputEvent::KeyRelease { bit, .. } if bit < 32 => {
                    self.keys &= !(1u32 << bit);
                }
                InputEvent::KeyPress { .. }
                | InputEvent::KeyRelease { .. }
                | InputEvent::AnalogSample { .. } => {}
            }
        }
        Some(event)
    }

    /// Applies an authoritative [`KeySnapshot`] to recover from dropped key edges.
    ///
    /// Duplicate or older snapshots (`snapshot.seq <= prev`) are idempotent no-ops
    /// and return `false`.
    pub fn apply_snapshot<const N: usize>(
        &mut self,
        queue: &mut BoundedEventQueue<N>,
        snapshot: KeySnapshot,
    ) -> bool {
        if let Some(prev) = self.last_snapshot_seq
            && snapshot.seq <= prev
        {
            return false;
        }
        self.keys = snapshot.bitmap;
        self.last_snapshot_seq = Some(snapshot.seq);
        self.awaiting_snapshot = false;
        queue.reset_overflow_after_snapshot();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_key_press_latches_resync_and_blocks_early_clear() {
        let mut q = BoundedEventQueue::<2>::new();
        let mut state = EventRecoveryState::new();

        assert!(q.push(InputEvent::KeyPress {
            bit: 0,
            timestamp_ms: 1,
        }));
        assert!(q.push(InputEvent::KeyRelease {
            bit: 0,
            timestamp_ms: 2,
        }));
        assert!(!q.push(InputEvent::KeyPress {
            bit: 1,
            timestamp_ms: 3,
        }));

        let flags = q.overflow_flags();
        assert_eq!(flags.dropped_press, 1);
        assert_eq!(flags.dropped_release, 0);
        assert_eq!(flags.dropped_continuous, 0);
        assert!(flags.needs_key_resync);
        assert!(q.request_key_resync());
        assert!(!q.clear_overflow());
        assert!(q.needs_key_resync());

        // Consumer must not infer key edges before receiving snapshot.
        while state.consume_next(&mut q).is_some() {}
        assert!(state.is_awaiting_snapshot());
        assert_eq!(state.keys(), 0);
        assert!(q.needs_key_resync());

        // Recovery snapshot restores authoritative bitmap and clears flags.
        assert!(state.apply_snapshot(
            &mut q,
            KeySnapshot {
                bitmap: 1 << 1,
                seq: 1,
            }
        ));
        assert!(!state.is_awaiting_snapshot());
        assert!(state.is_pressed(1));
        assert!(!state.is_pressed(0));
        assert!(!q.overflow_flags().is_overloaded());
    }

    #[test]
    fn dropped_key_release_prevents_stuck_key_after_snapshot() {
        let mut q = BoundedEventQueue::<1>::new();
        let mut state = EventRecoveryState::new();

        assert!(q.push(InputEvent::KeyPress {
            bit: 2,
            timestamp_ms: 10,
        }));
        assert_eq!(
            state.consume_next(&mut q),
            Some(InputEvent::KeyPress {
                bit: 2,
                timestamp_ms: 10,
            })
        );
        assert!(state.is_pressed(2));

        // Fill queue and drop a KeyRelease for bit 2.
        assert!(q.push(InputEvent::AnalogSample {
            channel: 0,
            value: 100,
            timestamp_ms: 11,
        }));
        assert!(!q.push(InputEvent::KeyRelease {
            bit: 2,
            timestamp_ms: 12,
        }));
        assert_eq!(q.overflow_flags().dropped_release, 1);
        assert!(q.needs_key_resync());

        // Snapshot reports key 2 is released; no stuck key remains.
        assert!(state.apply_snapshot(&mut q, KeySnapshot { bitmap: 0, seq: 1 }));
        assert!(!state.is_pressed(2));
        assert!(!q.needs_key_resync());
    }

    #[test]
    fn dropped_continuous_data_does_not_require_key_resync() {
        let mut q = BoundedEventQueue::<1>::new();
        assert!(q.push(InputEvent::AnalogSample {
            channel: 0,
            value: 10,
            timestamp_ms: 1,
        }));
        assert!(!q.push(InputEvent::AnalogSample {
            channel: 0,
            value: 20,
            timestamp_ms: 2,
        }));

        let flags = q.overflow_flags();
        assert_eq!(flags.dropped_continuous, 1);
        assert_eq!(flags.total_dropped(), 1);
        assert!(!flags.needs_key_resync);
        assert!(!q.request_key_resync());
        assert!(q.clear_overflow());
        assert!(!q.overflow_flags().is_overloaded());
    }

    #[test]
    fn duplicate_and_stale_snapshots_are_idempotent() {
        let mut q = BoundedEventQueue::<2>::new();
        let mut state = EventRecoveryState::new();

        assert!(state.apply_snapshot(
            &mut q,
            KeySnapshot {
                bitmap: 0b0101,
                seq: 5,
            }
        ));
        assert_eq!(state.keys(), 0b0101);

        // Duplicate seq.
        assert!(!state.apply_snapshot(
            &mut q,
            KeySnapshot {
                bitmap: 0b1111,
                seq: 5,
            }
        ));
        assert_eq!(state.keys(), 0b0101);

        // Stale seq.
        assert!(!state.apply_snapshot(
            &mut q,
            KeySnapshot {
                bitmap: 0,
                seq: 4,
            }
        ));
        assert_eq!(state.keys(), 0b0101);
    }
}
