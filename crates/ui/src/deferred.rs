//! Fixed-capacity, allocation-free deferred operation and cancellation queue.
//!
//! Designed for running destructive or follow-up actions (such as destroying the current page
//! or cancelling a pending timer) after event dispatch finishes, without mutating collections
//! during iteration.
//!
//! ## Ordering contract
//! 1. **Snapshot boundary**: [`DeferredQueue::drain_round`] snapshots the number of queued entries
//!    at the start of the round. Operations enqueued from inside a handler are appended to the
//!    tail and deferred to the next round.
//! 2. **Cancellation**: [`DeferredQueue::cancel`] marks a matching active slot as cancelled in
//!    O(1) time. Cancelled entries are skipped without invoking the handler.
//! 3. **Capacity exhaustion**: When all `N` slots are occupied, [`DeferredQueue::enqueue`] returns
//!    `Err(DeferredError::QueueFull)` without overwriting existing entries.
//! 4. **Per-round limit**: `drain_round` processes at most `max_ops` entries from the snapshot.

/// Opaque resource identifier paired with a generation counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ResourceHandle {
    pub id: u32,
    pub generation: u32,
}

impl ResourceHandle {
    /// Creates a new handle with the given resource ID and generation.
    #[inline]
    pub const fn new(id: u32, generation: u32) -> Self {
        Self { id, generation }
    }
}

/// Token identifying a specific queued operation for cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct OpToken {
    pub slot: u16,
    pub generation: u16,
}

/// Deferred operation payload carrying only resource handles and numeric tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DeferredAction {
    /// Destroy the page identified by the handle.
    DestroyPage(ResourceHandle),
    /// Cancel a timer associated with the handle.
    CancelTimer(ResourceHandle),
    /// Generic deferred action with an application-defined kind tag.
    Custom { kind: u16, target: ResourceHandle },
}

impl DeferredAction {
    /// Returns the target resource handle associated with this action.
    #[inline]
    pub const fn target(self) -> ResourceHandle {
        match self {
            Self::DestroyPage(h) | Self::CancelTimer(h) | Self::Custom { target: h, .. } => h,
        }
    }
}

/// Recoverable errors returned by [`DeferredQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DeferredError {
    /// Queue has reached its fixed capacity `N`.
    QueueFull,
    /// Token does not match any active queued operation.
    InvalidToken,
}

/// Summary returned by [`DeferredQueue::drain_round`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DrainReport {
    /// Number of active operations passed to the handler.
    pub executed: usize,
    /// Number of cancelled operations skipped during this round.
    pub cancelled: usize,
    /// Number of entries still remaining in the queue after this round.
    pub remaining: usize,
    /// `true` if `max_ops` was reached before draining the entire snapshot.
    pub limit_reached: bool,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    action: DeferredAction,
    generation: u16,
    cancelled: bool,
    occupied: bool,
}

impl Entry {
    const EMPTY: Self = Self {
        action: DeferredAction::Custom {
            kind: 0,
            target: ResourceHandle::new(0, 0),
        },
        generation: 0,
        cancelled: false,
        occupied: false,
    };
}

/// Fixed-capacity FIFO queue for deferred post-dispatch operations.
#[derive(Debug, Clone, Copy)]
pub struct DeferredQueue<const N: usize> {
    entries: [Entry; N],
    head: usize,
    tail: usize,
    len: usize,
    next_gen: u16,
}

impl<const N: usize> Default for DeferredQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> DeferredQueue<N> {
    /// Creates an empty deferred queue.
    pub const fn new() -> Self {
        Self {
            entries: [Entry::EMPTY; N],
            head: 0,
            tail: 0,
            len: 0,
            next_gen: 1,
        }
    }

    /// Returns the number of entries currently queued (including cancelled entries not yet drained).
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if no entries are currently queued.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` if the queue cannot accept another entry without draining.
    #[inline]
    pub const fn is_full(&self) -> bool {
        self.len == N
    }

    /// Returns the fixed capacity `N`.
    #[inline]
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Enqueues `action` at the tail and returns a cancellation token.
    ///
    /// Returns [`DeferredError::QueueFull`] if `self.len() == N`.
    pub fn enqueue(&mut self, action: DeferredAction) -> Result<OpToken, DeferredError> {
        if N == 0 || self.len == N {
            return Err(DeferredError::QueueFull);
        }
        let slot = self.tail;
        let generation = self.next_gen;
        self.next_gen = self.next_gen.wrapping_add(1);
        if self.next_gen == 0 {
            self.next_gen = 1;
        }
        self.entries[slot] = Entry {
            action,
            generation,
            cancelled: false,
            occupied: true,
        };
        self.tail = (self.tail + 1) % N;
        self.len += 1;
        Ok(OpToken {
            slot: slot as u16,
            generation,
        })
    }

    /// Cancels the queued operation identified by `token`.
    ///
    /// Returns [`DeferredError::InvalidToken`] if the token is stale, out of range,
    /// already cancelled, or already drained.
    pub fn cancel(&mut self, token: OpToken) -> Result<(), DeferredError> {
        let idx = token.slot as usize;
        if idx >= N {
            return Err(DeferredError::InvalidToken);
        }
        let entry = &mut self.entries[idx];
        if !entry.occupied || entry.cancelled || entry.generation != token.generation {
            return Err(DeferredError::InvalidToken);
        }
        entry.cancelled = true;
        Ok(())
    }

    /// Cancels all active queued operations targeting `target`.
    ///
    /// Returns the number of newly cancelled operations.
    pub fn cancel_for_target(&mut self, target: ResourceHandle) -> usize {
        let mut count = 0;
        for i in 0..self.len {
            let idx = (self.head + i) % N;
            let entry = &mut self.entries[idx];
            if entry.occupied && !entry.cancelled && entry.action.target() == target {
                entry.cancelled = true;
                count += 1;
            }
        }
        count
    }

    /// Drains up to `max_ops` entries from the snapshot present at the start of the call.
    ///
    /// Operations enqueued by `handler` during this call are deferred to a subsequent round.
    pub fn drain_round<F>(&mut self, max_ops: usize, mut handler: F) -> DrainReport
    where
        F: FnMut(&mut Self, DeferredAction),
    {
        let snapshot = self.len;
        let budget = snapshot.min(max_ops);
        let mut report = DrainReport::default();

        for _ in 0..budget {
            let idx = self.head;
            let entry = self.entries[idx];
            self.entries[idx].occupied = false;
            self.entries[idx].cancelled = false;
            self.head = (self.head + 1) % N;
            self.len -= 1;

            if entry.cancelled {
                report.cancelled += 1;
            } else {
                report.executed += 1;
                handler(self, entry.action);
            }
        }

        report.remaining = self.len;
        report.limit_reached = snapshot > max_ops;
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destroy_cancel_and_reenqueue_in_callback() {
        let mut queue: DeferredQueue<8> = DeferredQueue::new();
        let page_a = ResourceHandle::new(1, 10);
        let page_b = ResourceHandle::new(2, 20);
        let page_c = ResourceHandle::new(3, 30);

        let _t_destroy_a = queue.enqueue(DeferredAction::DestroyPage(page_a)).unwrap();
        let t_timer_b = queue.enqueue(DeferredAction::CancelTimer(page_b)).unwrap();
        let _t_stale_a = queue
            .enqueue(DeferredAction::Custom {
                kind: 7,
                target: page_a,
            })
            .unwrap();

        let mut seen = [ResourceHandle::default(); 8];
        let mut seen_len = 0;

        let report = queue.drain_round(8, |q, action| {
            seen[seen_len] = action.target();
            seen_len += 1;

            if let DeferredAction::DestroyPage(h) = action {
                // Cancel another pending operation during the callback.
                assert!(q.cancel(t_timer_b).is_ok());
                // Cancel any remaining stale operations targeting the destroyed page.
                assert_eq!(q.cancel_for_target(h), 1);
                // Re-enqueue a new operation; it must run in the NEXT round, not this one.
                q.enqueue(DeferredAction::DestroyPage(page_c)).unwrap();
            }
        });

        assert_eq!(report.executed, 1);
        assert_eq!(report.cancelled, 2);
        assert_eq!(report.remaining, 1);
        assert!(!report.limit_reached);
        assert_eq!(&seen[..seen_len], &[page_a]);

        // Second round executes only the newly enqueued page_c.
        let report2 = queue.drain_round(8, |_q, action| {
            seen[seen_len] = action.target();
            seen_len += 1;
        });
        assert_eq!(report2.executed, 1);
        assert_eq!(report2.cancelled, 0);
        assert_eq!(report2.remaining, 0);
        assert!(!report2.limit_reached);
        assert_eq!(&seen[..seen_len], &[page_a, page_c]);
    }

    #[test]
    fn queue_full_is_recoverable_and_round_limit_is_enforced() {
        let mut queue: DeferredQueue<2> = DeferredQueue::new();
        let h1 = ResourceHandle::new(1, 1);
        let h2 = ResourceHandle::new(2, 1);
        let h3 = ResourceHandle::new(3, 1);

        assert!(queue.enqueue(DeferredAction::DestroyPage(h1)).is_ok());
        assert!(queue.enqueue(DeferredAction::DestroyPage(h2)).is_ok());
        assert!(queue.is_full());
        assert_eq!(
            queue.enqueue(DeferredAction::DestroyPage(h3)),
            Err(DeferredError::QueueFull)
        );

        let report = queue.drain_round(1, |_q, action| {
            assert_eq!(action.target(), h1);
        });
        assert_eq!(report.executed, 1);
        assert_eq!(report.remaining, 1);
        assert!(report.limit_reached);

        // Capacity is recovered after draining one slot.
        assert!(queue.enqueue(DeferredAction::DestroyPage(h3)).is_ok());
    }

    #[test]
    fn invalid_and_double_cancel_return_error() {
        let mut queue: DeferredQueue<4> = DeferredQueue::new();
        let h = ResourceHandle::new(9, 2);
        let token = queue.enqueue(DeferredAction::CancelTimer(h)).unwrap();
        assert!(queue.cancel(token).is_ok());
        assert_eq!(queue.cancel(token), Err(DeferredError::InvalidToken));
        assert_eq!(
            queue.cancel(OpToken {
                slot: 99,
                generation: 1
            }),
            Err(DeferredError::InvalidToken)
        );
    }
}
