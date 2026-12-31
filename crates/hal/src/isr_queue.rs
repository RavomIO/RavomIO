//! Bounded, `no_std`, zero-allocation ISR-to-UI event queue.
//!
//! Design goals:
//! - The interrupt side only records a compact event and microsecond timestamp;
//!   it never renders, blocks, or waits on peripherals.
//! - A single UI task owns all drawing objects and drains events from the queue.
//! - Overflow policies differ explicitly by event class:
//!   - Continuous data (`PointerMove`, `SensorSample`) is coalesced in-place
//!     so the newest sample wins without crowding out discrete events.
//!   - Button edges (`ButtonEdge`) are preserved whenever capacity allows.
//!     If the ring buffer is completely full of edges, the drop counter is
//!     incremented and `needs_button_resync` is latched alongside the latest
//!     authoritative button bitmask so the UI task always recovers the true
//!     button state after a consumer pause.

/// Compact event recorded on the interrupt side.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IsrEvent {
    pub timestamp_us: u64,
    pub kind: IsrEventKind,
}

/// Payload for an [`IsrEvent`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum IsrEventKind {
    /// Discrete button transition (must not be silently lost).
    ButtonEdge { button: u8, pressed: bool },
    /// Continuous pointer/encoder sample (safe to coalesce to latest value).
    PointerMove { x: i16, y: i16 },
    /// Continuous sensor reading (safe to coalesce to latest value).
    SensorSample { channel: u8, value: i32 },
}

/// Snapshot of queue pressure and overflow counters.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct QueueStats {
    /// Current number of buffered discrete events in the ring.
    pub current_len: usize,
    /// High-water mark of buffered discrete events.
    pub peak_len: usize,
    /// Number of discrete button edges dropped because the ring was full.
    pub dropped_edges: u32,
    /// Number of continuous samples superseded by a newer sample before drain.
    pub coalesced_continuous: u32,
    /// True if at least one button edge was dropped since the last resync.
    pub needs_button_resync: bool,
    /// Latest authoritative button state bitmask (bit `n` = button `n` pressed).
    pub button_state_mask: u32,
}

/// Fixed-capacity ring buffer for ISR-to-UI delivery.
///
/// Stores discrete [`IsrEventKind::ButtonEdge`] events in a bounded ring of
/// size `N` and keeps latest-value slots for continuous pointer and sensor
/// events so bursts of continuous data can never evict button edges.
pub struct BoundedIsrQueue<const N: usize> {
    ring: [Option<IsrEvent>; N],
    head: usize,
    tail: usize,
    len: usize,
    peak_len: usize,
    latest_pointer: Option<IsrEvent>,
    latest_sensor: Option<IsrEvent>,
    dropped_edges: u32,
    coalesced_continuous: u32,
    needs_button_resync: bool,
    button_state_mask: u32,
}

impl<const N: usize> Default for BoundedIsrQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> BoundedIsrQueue<N> {
    /// Creates an empty bounded queue.
    pub const fn new() -> Self {
        Self {
            ring: [None; N],
            head: 0,
            tail: 0,
            len: 0,
            peak_len: 0,
            latest_pointer: None,
            latest_sensor: None,
            dropped_edges: 0,
            coalesced_continuous: 0,
            needs_button_resync: false,
            button_state_mask: 0,
        }
    }

    /// Enqueues an event from the ISR side without blocking or allocating.
    ///
    /// Returns `true` if the event was accepted cleanly, or `false` if a
    /// button edge had to be dropped due to a full ring (in which case
    /// `button_state_mask` is still updated and `needs_button_resync` is set).
    pub fn push_from_isr(&mut self, event: IsrEvent) -> bool {
        match event.kind {
            IsrEventKind::PointerMove { .. } => {
                if self.latest_pointer.replace(event).is_some() {
                    self.coalesced_continuous = self.coalesced_continuous.saturating_add(1);
                }
                true
            }
            IsrEventKind::SensorSample { .. } => {
                if self.latest_sensor.replace(event).is_some() {
                    self.coalesced_continuous = self.coalesced_continuous.saturating_add(1);
                }
                true
            }
            IsrEventKind::ButtonEdge { button, pressed } => {
                if button < 32 {
                    let bit = 1u32 << button;
                    if pressed {
                        self.button_state_mask |= bit;
                    } else {
                        self.button_state_mask &= !bit;
                    }
                }
                if N == 0 || self.len == N {
                    self.dropped_edges = self.dropped_edges.saturating_add(1);
                    self.needs_button_resync = true;
                    return false;
                }
                self.ring[self.tail] = Some(event);
                self.tail = (self.tail + 1) % N;
                self.len += 1;
                if self.len > self.peak_len {
                    self.peak_len = self.len;
                }
                true
            }
        }
    }

    /// Pops the next queued discrete event in FIFO order.
    pub fn pop_edge(&mut self) -> Option<IsrEvent> {
        if self.len == 0 {
            return None;
        }
        let event = self.ring[self.head].take();
        self.head = (self.head + 1) % N;
        self.len -= 1;
        event
    }

    /// Takes the latest coalesced pointer event, if any.
    pub fn take_latest_pointer(&mut self) -> Option<IsrEvent> {
        self.latest_pointer.take()
    }

    /// Takes the latest coalesced sensor event, if any.
    pub fn take_latest_sensor(&mut self) -> Option<IsrEvent> {
        self.latest_sensor.take()
    }

    /// Returns a snapshot of current queue depth, peak depth, and drop counters.
    pub fn stats(&self) -> QueueStats {
        QueueStats {
            current_len: self.len,
            peak_len: self.peak_len,
            dropped_edges: self.dropped_edges,
            coalesced_continuous: self.coalesced_continuous,
            needs_button_resync: self.needs_button_resync,
            button_state_mask: self.button_state_mask,
        }
    }

    /// Clears the resync flag after the UI task has reconciled its local
    /// button state against `stats().button_state_mask`.
    pub fn ack_button_resync(&mut self) -> u32 {
        self.needs_button_resync = false;
        self.button_state_mask
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuous_burst_never_evicts_button_edges() {
        let mut q: BoundedIsrQueue<4> = BoundedIsrQueue::new();

        assert!(q.push_from_isr(IsrEvent {
            timestamp_us: 100,
            kind: IsrEventKind::ButtonEdge {
                button: 0,
                pressed: true,
            },
        }));

        // Simulate a burst of continuous pointer and sensor updates while UI is paused.
        for i in 0..50 {
            assert!(q.push_from_isr(IsrEvent {
                timestamp_us: 200 + i,
                kind: IsrEventKind::PointerMove {
                    x: i as i16,
                    y: (i * 2) as i16,
                },
            }));
            assert!(q.push_from_isr(IsrEvent {
                timestamp_us: 300 + i,
                kind: IsrEventKind::SensorSample {
                    channel: 1,
                    value: i as i32,
                },
            }));
        }

        let stats = q.stats();
        assert_eq!(stats.current_len, 1);
        assert_eq!(stats.peak_len, 1);
        assert_eq!(stats.dropped_edges, 0);
        assert_eq!(stats.coalesced_continuous, 98);
        assert!(!stats.needs_button_resync);

        assert_eq!(
            q.pop_edge(),
            Some(IsrEvent {
                timestamp_us: 100,
                kind: IsrEventKind::ButtonEdge {
                    button: 0,
                    pressed: true,
                },
            })
        );
        assert_eq!(
            q.take_latest_pointer(),
            Some(IsrEvent {
                timestamp_us: 249,
                kind: IsrEventKind::PointerMove { x: 49, y: 98 },
            })
        );
        assert_eq!(
            q.take_latest_sensor(),
            Some(IsrEvent {
                timestamp_us: 349,
                kind: IsrEventKind::SensorSample {
                    channel: 1,
                    value: 49,
                },
            })
        );
    }

    #[test]
    fn edge_overflow_tracks_drops_and_recovers_button_state() {
        let mut q: BoundedIsrQueue<2> = BoundedIsrQueue::new();

        // Consumer paused: push 4 edges into a capacity-2 ring.
        assert!(q.push_from_isr(IsrEvent {
            timestamp_us: 10,
            kind: IsrEventKind::ButtonEdge {
                button: 0,
                pressed: true,
            },
        }));
        assert!(q.push_from_isr(IsrEvent {
            timestamp_us: 20,
            kind: IsrEventKind::ButtonEdge {
                button: 1,
                pressed: true,
            },
        }));
        assert!(!q.push_from_isr(IsrEvent {
            timestamp_us: 30,
            kind: IsrEventKind::ButtonEdge {
                button: 0,
                pressed: false,
            },
        }));
        assert!(!q.push_from_isr(IsrEvent {
            timestamp_us: 40,
            kind: IsrEventKind::ButtonEdge {
                button: 2,
                pressed: true,
            },
        }));

        let stats = q.stats();
        assert_eq!(stats.current_len, 2);
        assert_eq!(stats.peak_len, 2);
        assert_eq!(stats.dropped_edges, 2);
        assert!(stats.needs_button_resync);
        // True state: button 0 released, button 1 pressed, button 2 pressed.
        assert_eq!(stats.button_state_mask, (1 << 1) | (1 << 2));

        // UI resumes, drains queued edges, then reconciles via resync mask.
        let mut ui_buttons = 0u32;
        while let Some(ev) = q.pop_edge() {
            if let IsrEventKind::ButtonEdge { button, pressed } = ev.kind {
                if pressed {
                    ui_buttons |= 1 << button;
                } else {
                    ui_buttons &= !(1 << button);
                }
            }
        }
        assert_eq!(ui_buttons, (1 << 0) | (1 << 1)); // stale before resync

        if q.stats().needs_button_resync {
            ui_buttons = q.ack_button_resync();
        }
        assert_eq!(ui_buttons, (1 << 1) | (1 << 2));
        assert!(!q.stats().needs_button_resync);
    }
}
