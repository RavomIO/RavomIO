//! Event-driven virtual-time simulator for headless host replay.
//!
//! Advances virtual time directly to the next scheduled hardware event
//! instead of polling with host wall-clock delays. Events are ordered
//! deterministically by `(at_ms, kind, seq)` and guarded by a per-tick
//! dispatch limit to prevent infinite zero-delay feedback loops.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

/// Default maximum number of events dispatched at the same virtual timestamp.
pub const DEFAULT_SAME_TICK_LIMIT: usize = 1024;

/// Event category used as the second sort key after virtual timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SimEventKind {
    Timer = 0,
    Bus = 1,
    Display = 2,
    Input = 3,
    Custom = 4,
}

/// A scheduled simulation event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimEvent<T> {
    pub at_ms: u64,
    pub kind: SimEventKind,
    pub seq: u64,
    pub payload: T,
}

impl<T: Eq> Ord for SimEvent<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.at_ms, self.kind, self.seq).cmp(&(other.at_ms, other.kind, other.seq))
    }
}

impl<T: Eq> PartialOrd for SimEvent<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Error returned by [`EventSim`] execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimError {
    /// Too many events were dispatched at the same virtual timestamp.
    SameTickLimitExceeded { at_ms: u64, limit: usize },
}

/// Summary counters for a virtual-time simulation run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimStats {
    pub current_ms: u64,
    pub events_processed: u64,
    pub time_jumps: u64,
    pub idle_ms_skipped: u64,
    pub max_events_same_tick: usize,
}

/// Priority-queue virtual-time simulator.
pub struct EventSim<T: Eq> {
    now_ms: u64,
    next_seq: u64,
    same_tick_limit: usize,
    current_tick_count: usize,
    last_tick_ms: Option<u64>,
    stats: SimStats,
    queue: BinaryHeap<Reverse<SimEvent<T>>>,
}

impl<T: Eq> Default for EventSim<T> {
    fn default() -> Self {
        Self::new(DEFAULT_SAME_TICK_LIMIT)
    }
}

impl<T: Eq> EventSim<T> {
    /// Creates a new simulator with the given per-timestamp event limit.
    pub fn new(same_tick_limit: usize) -> Self {
        Self {
            now_ms: 0,
            next_seq: 0,
            same_tick_limit: same_tick_limit.max(1),
            current_tick_count: 0,
            last_tick_ms: None,
            stats: SimStats::default(),
            queue: BinaryHeap::new(),
        }
    }

    /// Current virtual timestamp in milliseconds.
    #[inline]
    pub const fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Current simulation statistics snapshot.
    #[inline]
    pub const fn stats(&self) -> SimStats {
        self.stats
    }

    /// Returns `true` if no future events are queued.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Number of queued events.
    #[inline]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Timestamp of the earliest queued event, if any.
    #[inline]
    pub fn next_event_time(&self) -> Option<u64> {
        self.queue.peek().map(|entry| entry.0.at_ms)
    }

    /// Schedules an event at `at_ms` (clamped to `>= now_ms`) and returns its sequence number.
    pub fn schedule(&mut self, at_ms: u64, kind: SimEventKind, payload: T) -> u64 {
        let clamped_ms = at_ms.max(self.now_ms);
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.queue.push(Reverse(SimEvent {
            at_ms: clamped_ms,
            kind,
            seq,
            payload,
        }));
        seq
    }

    /// Schedules an event `delay_ms` after [`now_ms`](Self::now_ms).
    pub fn schedule_after(&mut self, delay_ms: u64, kind: SimEventKind, payload: T) -> u64 {
        self.schedule(self.now_ms.saturating_add(delay_ms), kind, payload)
    }

    /// Advances virtual time to the next queued event and returns it.
    pub fn step_next(&mut self) -> Result<Option<SimEvent<T>>, SimError> {
        let Some(Reverse(event)) = self.queue.pop() else {
            return Ok(None);
        };

        if event.at_ms > self.now_ms {
            let skipped = event.at_ms - self.now_ms;
            self.now_ms = event.at_ms;
            self.stats.current_ms = self.now_ms;
            self.stats.time_jumps += 1;
            self.stats.idle_ms_skipped += skipped;
        }

        if self.last_tick_ms == Some(event.at_ms) {
            self.current_tick_count += 1;
        } else {
            self.last_tick_ms = Some(event.at_ms);
            self.current_tick_count = 1;
        }

        if self.current_tick_count > self.same_tick_limit {
            return Err(SimError::SameTickLimitExceeded {
                at_ms: event.at_ms,
                limit: self.same_tick_limit,
            });
        }

        if self.current_tick_count > self.stats.max_events_same_tick {
            self.stats.max_events_same_tick = self.current_tick_count;
        }
        self.stats.events_processed += 1;
        Ok(Some(event))
    }

    /// Dispatches all events with `at_ms <= end_ms`, then advances `now_ms` to `end_ms`.
    pub fn run_until<F>(&mut self, end_ms: u64, mut handler: F) -> Result<SimStats, SimError>
    where
        F: FnMut(&mut Self, SimEvent<T>),
    {
        while let Some(next_ms) = self.next_event_time() {
            if next_ms > end_ms {
                break;
            }
            if let Some(event) = self.step_next()? {
                handler(self, event);
            }
        }

        if end_ms > self.now_ms {
            let skipped = end_ms - self.now_ms;
            self.now_ms = end_ms;
            self.stats.current_ms = self.now_ms;
            self.stats.time_jumps += 1;
            self.stats.idle_ms_skipped += skipped;
        }

        Ok(self.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_by_time_kind_then_seq() {
        let mut sim = EventSim::default();
        sim.schedule(100, SimEventKind::Input, "input-1");
        sim.schedule(100, SimEventKind::Timer, "timer-1");
        sim.schedule(50, SimEventKind::Custom, "early");
        sim.schedule(100, SimEventKind::Timer, "timer-2");
        sim.schedule(100, SimEventKind::Display, "display-1");
        sim.schedule(100, SimEventKind::Bus, "bus-1");

        let mut order = Vec::new();
        while let Some(ev) = sim.step_next().unwrap() {
            order.push((ev.at_ms, ev.kind, ev.payload));
        }

        assert_eq!(
            order,
            vec![
                (50, SimEventKind::Custom, "early"),
                (100, SimEventKind::Timer, "timer-1"),
                (100, SimEventKind::Timer, "timer-2"),
                (100, SimEventKind::Bus, "bus-1"),
                (100, SimEventKind::Display, "display-1"),
                (100, SimEventKind::Input, "input-1"),
            ]
        );
    }

    #[test]
    fn same_tick_limit_prevents_infinite_loop() {
        let mut sim = EventSim::new(5);
        sim.schedule(10, SimEventKind::Timer, "loop");

        let err = sim
            .run_until(100, |s, _| {
                s.schedule_after(0, SimEventKind::Timer, "loop");
            })
            .unwrap_err();

        assert_eq!(
            err,
            SimError::SameTickLimitExceeded {
                at_ms: 10,
                limit: 5
            }
        );
    }

    #[test]
    fn replay_24h_matches_fixed_step() {
        const DAY_MS: u64 = 24 * 60 * 60 * 1000;
        const REFRESH_PERIOD_MS: u64 = 60_000;
        const FIXED_STEP_MS: u64 = 1_000;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Ev {
            Refresh,
            BusSync,
            UserWake,
        }

        let mut sim = EventSim::default();
        sim.schedule(0, SimEventKind::Timer, Ev::Refresh);
        sim.schedule(3_600_000, SimEventKind::Bus, Ev::BusSync);
        sim.schedule(43_200_000, SimEventKind::Input, Ev::UserWake);

        let mut event_trace = Vec::new();
        let mut event_refreshes = 0u64;
        let stats = sim
            .run_until(DAY_MS, |s, ev| {
                event_trace.push((ev.at_ms, ev.kind, ev.payload));
                if ev.payload == Ev::Refresh {
                    event_refreshes += 1;
                    let next = ev.at_ms + REFRESH_PERIOD_MS;
                    if next <= DAY_MS {
                        s.schedule(next, SimEventKind::Timer, Ev::Refresh);
                    }
                }
            })
            .unwrap();

        // Reference fixed-step (1s) simulation.
        let mut fixed_trace = Vec::new();
        let mut fixed_refreshes = 0u64;
        let mut t = 0u64;
        while t <= DAY_MS {
            if t.is_multiple_of(REFRESH_PERIOD_MS) {
                fixed_trace.push((t, SimEventKind::Timer, Ev::Refresh));
                fixed_refreshes += 1;
            }
            if t == 3_600_000 {
                fixed_trace.push((t, SimEventKind::Bus, Ev::BusSync));
            }
            if t == 43_200_000 {
                fixed_trace.push((t, SimEventKind::Input, Ev::UserWake));
            }
            t += FIXED_STEP_MS;
        }

        assert_eq!(event_refreshes, fixed_refreshes);
        assert_eq!(event_trace, fixed_trace);
        assert_eq!(stats.current_ms, DAY_MS);
        assert_eq!(stats.idle_ms_skipped, DAY_MS);
        assert!(stats.time_jumps < 1500);
    }
}
