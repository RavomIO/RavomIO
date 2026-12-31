//! Lightweight, `#![no_std]` power-management constraint audit log.
//!
//! Inspired by ESP-IDF's `esp_pm_lock` tracking: records which peripherals or
//! subsystems currently hold a constraint that prevents the system from scaling
//! down CPU/APB clocks or entering light sleep.
//!
//! Unlike device power refcounting, this module only explains *why* the system
//! power state is restricted. All storage is fixed-capacity (`N`) with zero
//! heap allocation, and when `enabled` is `false`, `acquire`/`release` are
//! immediate no-ops.

/// System power-management constraint that blocks a lower power state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PmLockKind {
    /// Prevents CPU frequency from scaling below the requested floor.
    MinCpuFreq = 0,
    /// Prevents APB bus clock scaling.
    NoApbScale = 1,
    /// Prevents the system from entering light sleep.
    NoLightSleep = 2,
}

impl PmLockKind {
    /// Number of distinct constraint kinds.
    pub const COUNT: usize = 3;

    /// Returns a dense index in `0..Self::COUNT`.
    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// All defined constraint kinds in canonical order.
    #[inline]
    pub const fn all() -> [Self; Self::COUNT] {
        [Self::MinCpuFreq, Self::NoApbScale, Self::NoLightSleep]
    }
}

/// Active constraint holder record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PmLockEntry {
    /// Static tag identifying the peripheral or driver holding the lock.
    pub source: &'static str,
    /// Constraint kind held by `source`.
    pub kind: PmLockKind,
    /// Timestamp (microseconds) when this `(source, kind)` entry was first acquired.
    pub started_at_us: u64,
    /// Active nesting depth for `(source, kind)`.
    pub nest_count: u32,
}

/// Aggregated restriction report at a given timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PmLockReport {
    /// Total restricted duration (microseconds) per [`PmLockKind`].
    /// Overlapping holds for the same kind are merged and never double-counted.
    pub total_restricted_us: [u64; PmLockKind::COUNT],
    /// Number of currently active lock acquisitions (including nesting) per kind.
    pub active_count: [u32; PmLockKind::COUNT],
}

impl PmLockReport {
    /// Returns the merged restricted duration in microseconds for `kind`.
    #[inline]
    pub const fn restricted_us(&self, kind: PmLockKind) -> u64 {
        self.total_restricted_us[kind.index()]
    }

    /// Returns the active acquisition count (including nesting) for `kind`.
    #[inline]
    pub const fn active_holders(&self, kind: PmLockKind) -> u32 {
        self.active_count[kind.index()]
    }
}

/// Fixed-capacity, allocation-free audit table for active PM constraints.
#[derive(Debug, Clone)]
pub struct PmLockAudit<const N: usize> {
    enabled: bool,
    entries: [Option<PmLockEntry>; N],
    kind_active: [u32; PmLockKind::COUNT],
    kind_window_start: [Option<u64>; PmLockKind::COUNT],
    accumulated_us: [u64; PmLockKind::COUNT],
    dropped_events: u32,
    unmatched_releases: u32,
}

impl<const N: usize> PmLockAudit<N> {
    /// Creates a new audit table. When `enabled` is `false`, `acquire` and
    /// `release` return immediately without mutating state.
    pub const fn new(enabled: bool) -> Self {
        Self {
            enabled,
            entries: [None; N],
            kind_active: [0; PmLockKind::COUNT],
            kind_window_start: [None; PmLockKind::COUNT],
            accumulated_us: [0; PmLockKind::COUNT],
            dropped_events: 0,
            unmatched_releases: 0,
        }
    }

    /// Creates a disabled audit table for zero-overhead hot paths.
    pub const fn disabled() -> Self {
        Self::new(false)
    }

    /// Returns whether audit recording is currently enabled.
    #[inline]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Enables or disables audit recording.
    #[inline]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Records a constraint acquisition from `source` at `now_us`.
    ///
    /// Returns `true` when disabled or when the acquisition was recorded, and
    /// `false` if the table is full (incrementing [`Self::dropped_events`]).
    pub fn acquire(&mut self, source: &'static str, kind: PmLockKind, now_us: u64) -> bool {
        if !self.enabled {
            return true;
        }

        let mut free_slot = None;
        for (idx, slot) in self.entries.iter_mut().enumerate() {
            match slot {
                Some(entry) if entry.source == source && entry.kind == kind => {
                    entry.nest_count = entry.nest_count.saturating_add(1);
                    let k = kind.index();
                    self.kind_active[k] = self.kind_active[k].saturating_add(1);
                    return true;
                }
                None if free_slot.is_none() => free_slot = Some(idx),
                _ => {}
            }
        }

        let Some(slot_idx) = free_slot else {
            self.dropped_events = self.dropped_events.saturating_add(1);
            return false;
        };

        self.entries[slot_idx] = Some(PmLockEntry {
            source,
            kind,
            started_at_us: now_us,
            nest_count: 1,
        });

        let k = kind.index();
        if self.kind_active[k] == 0 {
            self.kind_window_start[k] = Some(now_us);
        }
        self.kind_active[k] = self.kind_active[k].saturating_add(1);
        true
    }

    /// Records a constraint release from `source` at `now_us`.
    ///
    /// Returns `true` when disabled or when a matching entry was decremented,
    /// and `false` if no matching active entry exists (incrementing
    /// [`Self::unmatched_releases`]).
    pub fn release(&mut self, source: &'static str, kind: PmLockKind, now_us: u64) -> bool {
        if !self.enabled {
            return true;
        }

        let mut found = None;
        for (idx, slot) in self.entries.iter().enumerate() {
            if let Some(entry) = slot
                && entry.source == source
                && entry.kind == kind
            {
                found = Some(idx);
                break;
            }
        }

        let Some(slot_idx) = found else {
            self.unmatched_releases = self.unmatched_releases.saturating_add(1);
            return false;
        };

        if let Some(entry) = &mut self.entries[slot_idx] {
            entry.nest_count = entry.nest_count.saturating_sub(1);
            if entry.nest_count == 0 {
                self.entries[slot_idx] = None;
            }
        }

        let k = kind.index();
        self.kind_active[k] = self.kind_active[k].saturating_sub(1);
        if self.kind_active[k] == 0
            && let Some(start) = self.kind_window_start[k].take()
        {
            self.accumulated_us[k] = self.accumulated_us[k].saturating_add(now_us.saturating_sub(start));
        }
        true
    }

    /// Iterates over currently active lock entries.
    pub fn active_entries(&self) -> impl Iterator<Item = &PmLockEntry> {
        self.entries.iter().filter_map(|s| s.as_ref())
    }

    /// Number of distinct `(source, kind)` entries currently held.
    pub fn active_len(&self) -> usize {
        self.active_entries().count()
    }

    /// Number of acquisitions dropped because the fixed-size table was full.
    #[inline]
    pub const fn dropped_events(&self) -> u32 {
        self.dropped_events
    }

    /// Number of releases that did not match any active entry.
    #[inline]
    pub const fn unmatched_releases(&self) -> u32 {
        self.unmatched_releases
    }

    /// Computes a snapshot report of restricted durations as of `now_us`.
    ///
    /// Active windows (including forgotten releases) are measured from when
    /// the constraint first became active up to `now_us` without mutating state.
    pub fn report(&self, now_us: u64) -> PmLockReport {
        let mut total_restricted_us = self.accumulated_us;
        for kind in PmLockKind::all() {
            let k = kind.index();
            if let Some(start) = self.kind_window_start[k] {
                total_restricted_us[k] =
                    total_restricted_us[k].saturating_add(now_us.saturating_sub(start));
            }
        }
        PmLockReport {
            total_restricted_us,
            active_count: self.kind_active,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_spi_backlight_and_forgotten_release_merge_without_double_counting() {
        let mut audit = PmLockAudit::<8>::new(true);

        // SPI holds NoLightSleep [100, 500] and MinCpuFreq [100, 300]
        assert!(audit.acquire("spi0", PmLockKind::NoLightSleep, 100));
        assert!(audit.acquire("spi0", PmLockKind::MinCpuFreq, 100));

        // Nested acquire from spi0 on MinCpuFreq
        assert!(audit.acquire("spi0", PmLockKind::MinCpuFreq, 150));

        // Backlight overlaps SPI on NoLightSleep [200, 700]
        assert!(audit.acquire("backlight", PmLockKind::NoLightSleep, 200));

        // Forgotten release: uart0 acquires NoApbScale at 250 and never releases
        assert!(audit.acquire("uart0", PmLockKind::NoApbScale, 250));

        // First spi0 MinCpuFreq release only decrements nesting count
        assert!(audit.release("spi0", PmLockKind::MinCpuFreq, 260));
        assert_eq!(audit.report(260).active_holders(PmLockKind::MinCpuFreq), 1);

        // Second spi0 MinCpuFreq release closes window [100, 300] => 200us
        assert!(audit.release("spi0", PmLockKind::MinCpuFreq, 300));
        assert_eq!(audit.report(300).active_holders(PmLockKind::MinCpuFreq), 0);

        // SPI releases NoLightSleep at 500, but backlight still holds it
        assert!(audit.release("spi0", PmLockKind::NoLightSleep, 500));
        assert_eq!(audit.report(500).active_holders(PmLockKind::NoLightSleep), 1);

        // Backlight releases NoLightSleep at 700 => merged [100, 700] = 600us (not 400 + 500)
        assert!(audit.release("backlight", PmLockKind::NoLightSleep, 700));

        // Inspect at t = 1000 while uart0 is still holding NoApbScale
        let report = audit.report(1000);
        assert_eq!(report.restricted_us(PmLockKind::MinCpuFreq), 200);
        assert_eq!(report.restricted_us(PmLockKind::NoLightSleep), 600);
        assert_eq!(report.restricted_us(PmLockKind::NoApbScale), 750);
        assert_eq!(report.active_holders(PmLockKind::NoApbScale), 1);

        // Only the forgotten uart0 entry remains active
        assert_eq!(audit.active_len(), 1);
        let holder = audit.active_entries().next().unwrap();
        assert_eq!(holder.source, "uart0");
        assert_eq!(holder.kind, PmLockKind::NoApbScale);
        assert_eq!(holder.started_at_us, 250);
        assert_eq!(holder.nest_count, 1);
    }

    #[test]
    fn disabled_audit_is_noop() {
        let mut audit = PmLockAudit::<4>::disabled();
        assert!(!audit.is_enabled());
        assert!(audit.acquire("spi0", PmLockKind::NoLightSleep, 10));
        assert!(audit.release("spi0", PmLockKind::NoLightSleep, 50));
        assert_eq!(audit.active_len(), 0);
        assert_eq!(audit.dropped_events(), 0);
        assert_eq!(audit.unmatched_releases(), 0);
        let report = audit.report(100);
        assert_eq!(report.restricted_us(PmLockKind::NoLightSleep), 0);
    }

    #[test]
    fn table_full_and_unmatched_release_are_counted() {
        let mut audit = PmLockAudit::<1>::new(true);
        assert!(audit.acquire("spi0", PmLockKind::MinCpuFreq, 0));
        assert!(!audit.acquire("i2c0", PmLockKind::MinCpuFreq, 10));
        assert_eq!(audit.dropped_events(), 1);

        assert!(!audit.release("uart0", PmLockKind::NoLightSleep, 20));
        assert_eq!(audit.unmatched_releases(), 1);
    }
}
