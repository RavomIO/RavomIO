//! Fixed-capacity event-loop profiler modeled after ESP-IDF `esp_event` handler stats.
//!
//! Records queue latency (`start - arrival`) and inclusive/exclusive execution time
//! per `(handler_id, EventKind)` without allocating or printing inside callbacks.

/// Maximum number of distinct handler IDs tracked (`0..MAX_HANDLERS`).
pub const MAX_HANDLERS: usize = 32;

/// Maximum nesting depth tracked for exclusive-time accounting.
pub const MAX_NEST_DEPTH: usize = 16;

/// Event categories tracked separately for queue and execution latency.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EventKind {
    Pointer = 0,
    Key = 1,
    Timer = 2,
    Resize = 3,
    Redraw = 4,
    Custom = 5,
}

impl EventKind {
    /// Total number of event categories.
    pub const COUNT: usize = 6;

    /// All event categories in table order.
    pub const ALL: [Self; Self::COUNT] = [
        Self::Pointer,
        Self::Key,
        Self::Timer,
        Self::Resize,
        Self::Redraw,
        Self::Custom,
    ];

    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }
}

/// Accumulated latency and call statistics for a handler/event-kind pair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HandlerStats {
    pub calls: u64,
    pub total_queue_us: u64,
    pub max_queue_us: u64,
    pub total_inclusive_us: u64,
    pub total_exclusive_us: u64,
    pub max_exclusive_us: u64,
}

impl HandlerStats {
    #[inline]
    pub const fn merge(&mut self, other: Self) {
        self.calls = self.calls.saturating_add(other.calls);
        self.total_queue_us = self.total_queue_us.saturating_add(other.total_queue_us);
        if other.max_queue_us > self.max_queue_us {
            self.max_queue_us = other.max_queue_us;
        }
        self.total_inclusive_us = self
            .total_inclusive_us
            .saturating_add(other.total_inclusive_us);
        self.total_exclusive_us = self
            .total_exclusive_us
            .saturating_add(other.total_exclusive_us);
        if other.max_exclusive_us > self.max_exclusive_us {
            self.max_exclusive_us = other.max_exclusive_us;
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ActiveFrame {
    handler_id: usize,
    kind: u8,
    start_us: u64,
    child_us: u64,
}

/// Token returned by [`EventLoopProfiler::begin_event`] and consumed by [`EventLoopProfiler::end_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventToken {
    stack_index: usize,
}

/// Fixed-capacity event-loop profiler with exclusive-time nesting accounting.
pub struct EventLoopProfiler {
    enabled: bool,
    stats: [[HandlerStats; EventKind::COUNT]; MAX_HANDLERS],
    stack: [ActiveFrame; MAX_NEST_DEPTH],
    depth: usize,
    dropped_overflow: u64,
}

impl Default for EventLoopProfiler {
    fn default() -> Self {
        Self::new(false)
    }
}

impl EventLoopProfiler {
    /// Creates a new profiler. When `enabled` is `false`, dispatch is a zero-stat pass-through.
    pub const fn new(enabled: bool) -> Self {
        Self {
            enabled,
            stats: [[HandlerStats {
                calls: 0,
                total_queue_us: 0,
                max_queue_us: 0,
                total_inclusive_us: 0,
                total_exclusive_us: 0,
                max_exclusive_us: 0,
            }; EventKind::COUNT]; MAX_HANDLERS],
            stack: [ActiveFrame {
                handler_id: 0,
                kind: 0,
                start_us: 0,
                child_us: 0,
            }; MAX_NEST_DEPTH],
            depth: 0,
            dropped_overflow: 0,
        }
    }

    #[inline]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Clears all accumulated stats and overflow counters.
    pub fn reset(&mut self) {
        self.stats = [[HandlerStats::default(); EventKind::COUNT]; MAX_HANDLERS];
        self.depth = 0;
        self.dropped_overflow = 0;
    }

    #[inline]
    pub const fn dropped_overflow(&self) -> u64 {
        self.dropped_overflow
    }

    /// Begins timing an event handler invocation. Returns `None` if disabled or capacity is exceeded.
    pub fn begin_event(
        &mut self,
        handler_id: usize,
        kind: EventKind,
        arrival_us: u64,
        start_us: u64,
    ) -> Option<EventToken> {
        if !self.enabled {
            return None;
        }
        if handler_id >= MAX_HANDLERS || self.depth >= MAX_NEST_DEPTH {
            self.dropped_overflow = self.dropped_overflow.saturating_add(1);
            return None;
        }

        let queue_us = start_us.saturating_sub(arrival_us);
        let slot = &mut self.stats[handler_id][kind.index()];
        slot.total_queue_us = slot.total_queue_us.saturating_add(queue_us);
        if queue_us > slot.max_queue_us {
            slot.max_queue_us = queue_us;
        }

        let idx = self.depth;
        self.stack[idx] = ActiveFrame {
            handler_id,
            kind: kind as u8,
            start_us,
            child_us: 0,
        };
        self.depth += 1;
        Some(EventToken { stack_index: idx })
    }

    /// Finishes timing an event handler invocation begun with [`begin_event`](Self::begin_event).
    pub fn end_event(&mut self, token: EventToken, end_us: u64) {
        if token.stack_index + 1 != self.depth {
            // Defensive: avoid corrupting stack on out-of-order end.
            self.dropped_overflow = self.dropped_overflow.saturating_add(1);
            return;
        }
        self.depth -= 1;
        let frame = self.stack[self.depth];
        let inclusive_us = end_us.saturating_sub(frame.start_us);
        let exclusive_us = inclusive_us.saturating_sub(frame.child_us);

        let slot = &mut self.stats[frame.handler_id][frame.kind as usize];
        slot.calls = slot.calls.saturating_add(1);
        slot.total_inclusive_us = slot.total_inclusive_us.saturating_add(inclusive_us);
        slot.total_exclusive_us = slot.total_exclusive_us.saturating_add(exclusive_us);
        if exclusive_us > slot.max_exclusive_us {
            slot.max_exclusive_us = exclusive_us;
        }

        if self.depth > 0 {
            let parent = &mut self.stack[self.depth - 1];
            parent.child_us = parent.child_us.saturating_add(inclusive_us);
        }
    }

    /// Runs `f` while recording queue and execution timing using `now_us`.
    /// When disabled, invokes `f` directly without calling `now_us`.
    pub fn dispatch_with_clock<C, F, R>(
        &mut self,
        handler_id: usize,
        kind: EventKind,
        arrival_us: u64,
        now_us: &mut C,
        f: F,
    ) -> R
    where
        C: FnMut() -> u64,
        F: FnOnce() -> R,
    {
        if !self.enabled {
            return f();
        }
        let start_us = now_us();
        let token = self.begin_event(handler_id, kind, arrival_us, start_us);
        let out = f();
        if let Some(tok) = token {
            let end_us = now_us();
            self.end_event(tok, end_us);
        }
        out
    }

    /// Returns stats for a specific `(handler_id, kind)` pair.
    pub fn handler_stats(&self, handler_id: usize, kind: EventKind) -> Option<HandlerStats> {
        self.stats.get(handler_id).map(|row| row[kind.index()])
    }

    /// Returns aggregated stats across all handlers for the given `EventKind`.
    pub fn kind_totals(&self, kind: EventKind) -> HandlerStats {
        let mut total = HandlerStats::default();
        let k = kind.index();
        for row in &self.stats {
            total.merge(row[k]);
        }
        total
    }

    /// Returns the `(handler_id, kind, stats)` entry with the highest total exclusive time.
    pub fn top_by_exclusive(&self) -> Option<(usize, EventKind, HandlerStats)> {
        let mut best: Option<(usize, EventKind, HandlerStats)> = None;
        for (h, row) in self.stats.iter().enumerate() {
            for kind in EventKind::ALL {
                let s = row[kind.index()];
                if s.calls == 0 {
                    continue;
                }
                match best {
                    None => best = Some((h, kind, s)),
                    Some((_, _, bs)) if s.total_exclusive_us > bs.total_exclusive_us => {
                        best = Some((h, kind, s));
                    }
                    _ => {}
                }
            }
        }
        best
    }

    /// Returns the `(handler_id, kind, stats)` entry with the highest call count.
    pub fn top_by_calls(&self) -> Option<(usize, EventKind, HandlerStats)> {
        let mut best: Option<(usize, EventKind, HandlerStats)> = None;
        for (h, row) in self.stats.iter().enumerate() {
            for kind in EventKind::ALL {
                let s = row[kind.index()];
                if s.calls == 0 {
                    continue;
                }
                match best {
                    None => best = Some((h, kind, s)),
                    Some((_, _, bs)) if s.calls > bs.calls => {
                        best = Some((h, kind, s));
                    }
                    _ => {}
                }
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_freq_cheap_vs_low_freq_slow() {
        let mut prof = EventLoopProfiler::new(true);

        // 1000 high-frequency cheap pointer events on handler 0 (2us queue, 5us exec)
        for i in 0..1000u64 {
            let arrival = i * 10;
            let tok = prof
                .begin_event(0, EventKind::Pointer, arrival, arrival + 2)
                .unwrap();
            prof.end_event(tok, arrival + 7);
        }

        // 2 low-frequency slow custom handlers on handler 1 (50us queue, 10_000us exec)
        for i in 0..2u64 {
            let arrival = i * 20_000;
            let tok = prof
                .begin_event(1, EventKind::Custom, arrival, arrival + 50)
                .unwrap();
            prof.end_event(tok, arrival + 10_050);
        }

        let (calls_h, calls_k, calls_s) = prof.top_by_calls().unwrap();
        assert_eq!((calls_h, calls_k), (0, EventKind::Pointer));
        assert_eq!(calls_s.calls, 1000);
        assert_eq!(calls_s.total_queue_us, 2000);
        assert_eq!(calls_s.total_exclusive_us, 5000);

        let (slow_h, slow_k, slow_s) = prof.top_by_exclusive().unwrap();
        assert_eq!((slow_h, slow_k), (1, EventKind::Custom));
        assert_eq!(slow_s.calls, 2);
        assert_eq!(slow_s.total_queue_us, 100);
        assert_eq!(slow_s.total_exclusive_us, 20_000);

        let ptr_totals = prof.kind_totals(EventKind::Pointer);
        assert_eq!(ptr_totals.calls, 1000);
        assert_eq!(ptr_totals.total_queue_us, 2000);
        assert_eq!(ptr_totals.total_exclusive_us, 5000);

        let custom_totals = prof.kind_totals(EventKind::Custom);
        assert_eq!(custom_totals.calls, 2);
        assert_eq!(custom_totals.total_queue_us, 100);
        assert_eq!(custom_totals.total_exclusive_us, 20_000);
    }

    #[test]
    fn nested_dispatch_exclusive_time_no_double_count() {
        let mut prof = EventLoopProfiler::new(true);

        let outer = prof.begin_event(0, EventKind::Pointer, 80, 100).unwrap();
        let inner = prof.begin_event(1, EventKind::Custom, 190, 200).unwrap();
        prof.end_event(inner, 350);
        prof.end_event(outer, 500);

        let s0 = prof.handler_stats(0, EventKind::Pointer).unwrap();
        assert_eq!(s0.calls, 1);
        assert_eq!(s0.total_queue_us, 20);
        assert_eq!(s0.total_inclusive_us, 400);
        assert_eq!(s0.total_exclusive_us, 250);

        let s1 = prof.handler_stats(1, EventKind::Custom).unwrap();
        assert_eq!(s1.calls, 1);
        assert_eq!(s1.total_queue_us, 10);
        assert_eq!(s1.total_inclusive_us, 150);
        assert_eq!(s1.total_exclusive_us, 150);

        assert_eq!(s0.total_exclusive_us + s1.total_exclusive_us, 400);
    }

    #[test]
    fn disabled_profiler_identical_behavior_and_zero_stats() {
        let run = |enabled: bool| {
            let mut prof = EventLoopProfiler::new(enabled);
            let mut tick = 0u64;
            let mut now = || {
                tick += 10;
                tick
            };
            let mut acc = 0i32;
            let r1 = prof.dispatch_with_clock(0, EventKind::Pointer, 0, &mut now, || {
                acc += 5;
                acc
            });
            let r2 = prof.dispatch_with_clock(1, EventKind::Key, 5, &mut now, || {
                acc *= 3;
                acc
            });
            (r1, r2, acc, prof)
        };

        let (dr1, dr2, dacc, dprof) = run(false);
        let (er1, er2, eacc, eprof) = run(true);
        assert_eq!((dr1, dr2, dacc), (er1, er2, eacc));

        assert_eq!(dprof.top_by_calls(), None);
        assert_eq!(dprof.top_by_exclusive(), None);
        assert_eq!(dprof.kind_totals(EventKind::Pointer).calls, 0);

        assert_eq!(eprof.kind_totals(EventKind::Pointer).calls, 1);
        assert_eq!(eprof.kind_totals(EventKind::Key).calls, 1);
    }

    #[test]
    fn out_of_bounds_handler_and_reset() {
        let mut prof = EventLoopProfiler::new(true);
        assert!(prof.begin_event(MAX_HANDLERS, EventKind::Timer, 0, 1).is_none());
        assert_eq!(prof.dropped_overflow(), 1);

        let tok = prof.begin_event(2, EventKind::Timer, 0, 1).unwrap();
        prof.end_event(tok, 10);
        assert_eq!(prof.kind_totals(EventKind::Timer).calls, 1);

        prof.reset();
        assert_eq!(prof.dropped_overflow(), 0);
        assert_eq!(prof.kind_totals(EventKind::Timer).calls, 0);
        assert_eq!(prof.top_by_calls(), None);
    }
}
