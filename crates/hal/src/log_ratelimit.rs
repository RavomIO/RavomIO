//! Bounded, `no_std` firmware-side log rate limiter for repeated errors.
//!
//! Tracks active fault categories with zero heap allocation. The first
//! occurrence of an `(category, device_id)` error is emitted immediately;
//! subsequent repeats within `window_ms` are suppressed and counted; a
//! periodic summary is emitted when the window elapses; and recovery emits a
//! final summary and frees the slot.
//!
//! Distinct errors that cannot fit in the fixed-size table return
//! [`LogAction::EmitOverflow`] instead of being silently swallowed.

/// Composite key identifying an error category on a specific device/instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ErrorKey {
    /// Subsystem or error category identifier.
    pub category: u16,
    /// Device or peripheral instance identifier.
    pub device_id: u16,
}

impl ErrorKey {
    /// Creates a new error key.
    pub const fn new(category: u16, device_id: u16) -> Self {
        Self {
            category,
            device_id,
        }
    }
}

/// Decision returned by [`LogRateLimiter::record_error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum LogAction {
    /// First occurrence of this error key — emit immediately.
    EmitFirst { key: ErrorKey, timestamp_ms: u32 },
    /// Repeated error inside the suppression window — skip formatting and TX.
    Suppress,
    /// Suppression window elapsed while the error is still active — emit summary.
    EmitPeriodic {
        key: ErrorKey,
        suppressed: u32,
        first_ms: u32,
        last_ms: u32,
    },
    /// Table is full with other active errors — emit immediately so distinct
    /// critical errors are never swallowed.
    EmitOverflow { key: ErrorKey, timestamp_ms: u32 },
}

/// Summary emitted when an active error recovers via [`LogRateLimiter::record_recovery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct RecoverySummary {
    /// Error key that recovered.
    pub key: ErrorKey,
    /// Number of suppressed repeats since the last emitted report.
    pub suppressed: u32,
    /// Timestamp (ms) of the first occurrence in this fault episode.
    pub first_ms: u32,
    /// Timestamp (ms) of the most recent occurrence before recovery.
    pub last_ms: u32,
    /// Timestamp (ms) when recovery was recorded.
    pub recovered_ms: u32,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    key: ErrorKey,
    first_ms: u32,
    window_start_ms: u32,
    last_ms: u32,
    suppressed: u32,
}

/// Fixed-capacity rate limiter for repeated firmware error logs.
pub struct LogRateLimiter<const N: usize> {
    window_ms: u32,
    slots: [Option<Entry>; N],
    total_emitted: u32,
    total_suppressed: u32,
    total_overflow: u32,
}

impl<const N: usize> LogRateLimiter<N> {
    /// Creates a new limiter with the given suppression window in milliseconds.
    pub const fn new(window_ms: u32) -> Self {
        Self {
            window_ms,
            slots: [None; N],
            total_emitted: 0,
            total_suppressed: 0,
            total_overflow: 0,
        }
    }

    /// Records an error occurrence at `now_ms` (wrapping `u32` millisecond clock).
    pub fn record_error(&mut self, key: ErrorKey, now_ms: u32) -> LogAction {
        let mut free_idx = None;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            match slot {
                Some(entry) if entry.key == key => {
                    let elapsed = now_ms.wrapping_sub(entry.window_start_ms);
                    if elapsed >= self.window_ms {
                        let suppressed = entry.suppressed;
                        entry.suppressed = 0;
                        entry.window_start_ms = now_ms;
                        entry.last_ms = now_ms;
                        self.total_emitted = self.total_emitted.saturating_add(1);
                        return LogAction::EmitPeriodic {
                            key,
                            suppressed,
                            first_ms: entry.first_ms,
                            last_ms: now_ms,
                        };
                    }
                    entry.suppressed = entry.suppressed.saturating_add(1);
                    entry.last_ms = now_ms;
                    self.total_suppressed = self.total_suppressed.saturating_add(1);
                    return LogAction::Suppress;
                }
                None if free_idx.is_none() => free_idx = Some(idx),
                _ => {}
            }
        }

        if let Some(idx) = free_idx {
            self.slots[idx] = Some(Entry {
                key,
                first_ms: now_ms,
                window_start_ms: now_ms,
                last_ms: now_ms,
                suppressed: 0,
            });
            self.total_emitted = self.total_emitted.saturating_add(1);
            LogAction::EmitFirst {
                key,
                timestamp_ms: now_ms,
            }
        } else {
            self.total_overflow = self.total_overflow.saturating_add(1);
            self.total_emitted = self.total_emitted.saturating_add(1);
            LogAction::EmitOverflow {
                key,
                timestamp_ms: now_ms,
            }
        }
    }

    /// Marks `key` as recovered at `now_ms`, freeing its slot and returning its summary.
    pub fn record_recovery(&mut self, key: ErrorKey, now_ms: u32) -> Option<RecoverySummary> {
        for slot in &mut self.slots {
            if let Some(entry) = slot
                && entry.key == key
            {
                let e = slot.take()?;
                return Some(RecoverySummary {
                    key: e.key,
                    suppressed: e.suppressed,
                    first_ms: e.first_ms,
                    last_ms: e.last_ms,
                    recovered_ms: now_ms,
                });
            }
        }
        None
    }

    /// Returns the number of currently tracked active error keys.
    pub fn active_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// Total number of errors allowed to emit (first + periodic + overflow).
    pub fn total_emitted(&self) -> u32 {
        self.total_emitted
    }

    /// Total number of suppressed repeat occurrences.
    pub fn total_suppressed(&self) -> u32 {
        self.total_suppressed
    }

    /// Total number of distinct errors emitted via overflow because the table was full.
    pub fn total_overflow(&self) -> u32 {
        self.total_overflow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_fault_emits_first_suppresses_then_recovers() {
        let mut limiter = LogRateLimiter::<4>::new(1000);
        let key = ErrorKey::new(1, 0);

        assert_eq!(
            limiter.record_error(key, 100),
            LogAction::EmitFirst {
                key,
                timestamp_ms: 100
            }
        );

        for t in (200..=900).step_by(100) {
            assert_eq!(limiter.record_error(key, t), LogAction::Suppress);
        }
        assert_eq!(limiter.total_suppressed(), 8);
        assert_eq!(limiter.total_emitted(), 1);

        assert_eq!(
            limiter.record_error(key, 1100),
            LogAction::EmitPeriodic {
                key,
                suppressed: 8,
                first_ms: 100,
                last_ms: 1100,
            }
        );
        assert_eq!(limiter.record_error(key, 1200), LogAction::Suppress);

        let summary = limiter.record_recovery(key, 1500).unwrap();
        assert_eq!(
            summary,
            RecoverySummary {
                key,
                suppressed: 1,
                first_ms: 100,
                last_ms: 1200,
                recovered_ms: 1500,
            }
        );
        assert_eq!(limiter.active_count(), 0);
        assert_eq!(limiter.record_recovery(key, 1600), None);
    }

    #[test]
    fn multiple_devices_same_category_tracked_independently() {
        let mut limiter = LogRateLimiter::<4>::new(500);
        let dev0 = ErrorKey::new(2, 0);
        let dev1 = ErrorKey::new(2, 1);

        assert!(matches!(
            limiter.record_error(dev0, 10),
            LogAction::EmitFirst { .. }
        ));
        assert!(matches!(
            limiter.record_error(dev1, 20),
            LogAction::EmitFirst { .. }
        ));
        assert_eq!(limiter.record_error(dev0, 100), LogAction::Suppress);
        assert_eq!(limiter.record_error(dev1, 110), LogAction::Suppress);
        assert_eq!(limiter.active_count(), 2);

        let r0 = limiter.record_recovery(dev0, 200).unwrap();
        assert_eq!(r0.key, dev0);
        assert_eq!(r0.suppressed, 1);
        assert_eq!(limiter.active_count(), 1);
    }

    #[test]
    fn clock_wraparound_handled_correctly() {
        let mut limiter = LogRateLimiter::<2>::new(100);
        let key = ErrorKey::new(3, 0);
        let start = u32::MAX - 40;

        assert!(matches!(
            limiter.record_error(key, start),
            LogAction::EmitFirst { .. }
        ));
        // 50 ms later (wrapped past u32::MAX) -> still suppressed
        assert_eq!(
            limiter.record_error(key, start.wrapping_add(50)),
            LogAction::Suppress
        );
        // 100 ms later (wrapped past u32::MAX) -> periodic summary emitted
        assert_eq!(
            limiter.record_error(key, start.wrapping_add(100)),
            LogAction::EmitPeriodic {
                key,
                suppressed: 1,
                first_ms: start,
                last_ms: start.wrapping_add(100),
            }
        );
    }

    #[test]
    fn overflow_does_not_swallow_distinct_errors() {
        let mut limiter = LogRateLimiter::<2>::new(1000);
        let k0 = ErrorKey::new(1, 0);
        let k1 = ErrorKey::new(1, 1);
        let k2 = ErrorKey::new(9, 0);

        assert!(matches!(
            limiter.record_error(k0, 0),
            LogAction::EmitFirst { .. }
        ));
        assert!(matches!(
            limiter.record_error(k1, 1),
            LogAction::EmitFirst { .. }
        ));
        assert_eq!(
            limiter.record_error(k2, 2),
            LogAction::EmitOverflow {
                key: k2,
                timestamp_ms: 2
            }
        );
        assert_eq!(limiter.total_overflow(), 1);
        assert_eq!(limiter.total_emitted(), 3);
    }
}
