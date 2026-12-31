//! Interruptible, allocation-free asset prewarming plan and runner.
//!
//! Already-baked glyphs are not re-rasterized; only lookup, text layout, and
//! image decode work that actually incurs first-use cost is scheduled.
//! Prewarming runs in page-first-use order and yields immediately whenever
//! user input is pending so business events are never dropped.

/// Controls which pages participate in asset prewarming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PrewarmPolicy {
    /// Do not prewarm any resources during idle time.
    Disabled,
    /// Prewarm only the initial page and the predicted next page.
    FirstAndNext,
    /// Prewarm every asset in the plan.
    Full,
}

/// Kind of first-use work associated with an asset.
///
/// Baked glyphs are excluded by design because they require no runtime
/// rasterization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum AssetKind {
    /// Font index / glyph table lookup warm-up.
    FontLookup,
    /// Text wrapping and measurement layout cache warm-up.
    TextLayout,
    /// Compressed or packed image decode warm-up.
    ImageDecode,
}

/// Single asset entry in a prewarm plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PrewarmItem {
    /// Stable asset identifier.
    pub id: u16,
    /// Page index where the asset is first used.
    pub page: u8,
    /// Type of first-use work.
    pub kind: AssetKind,
    /// Cache footprint in bytes.
    pub bytes: u32,
    /// Estimated first-use cost in microseconds.
    pub cost_us: u32,
}

/// Result of a single idle prewarm step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum StepResult {
    /// Warmed the given asset ID.
    Warmed(u16),
    /// Yielded immediately because input is pending.
    Interrupted,
    /// All scheduled items have already been warmed.
    Done,
}

/// Telemetry for prewarm cache efficiency and startup/page-switch costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PrewarmStats {
    pub items_warmed: u32,
    pub bytes_warmed: u32,
    pub bytes_hit: u32,
    pub interrupted_count: u32,
    pub cold_start_us: u32,
    pub first_page_switch_us: u32,
}

impl PrewarmStats {
    /// Bytes warmed into cache that were never actually used.
    #[inline]
    pub const fn bytes_wasted(self) -> u32 {
        self.bytes_warmed.saturating_sub(self.bytes_hit)
    }
}

/// Fixed-capacity, ordered prewarm plan built for a template or UI spec.
#[derive(Debug, Clone)]
pub struct PrewarmPlan<const N: usize> {
    items: [Option<PrewarmItem>; N],
    len: usize,
}

impl<const N: usize> Default for PrewarmPlan<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> PrewarmPlan<N> {
    /// Creates an empty prewarm plan.
    pub const fn new() -> Self {
        Self {
            items: [None; N],
            len: 0,
        }
    }

    /// Appends an item to the plan. Returns `false` if the plan is full.
    pub fn push(&mut self, item: PrewarmItem) -> bool {
        if self.len >= N {
            return false;
        }
        self.items[self.len] = Some(item);
        self.len += 1;
        true
    }

    /// Number of items in the plan.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the plan has no items.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns a filtered copy of the plan containing only items allowed by
    /// `policy` for `first_page` and `next_page`.
    pub fn pruned(
        &self,
        policy: PrewarmPolicy,
        first_page: u8,
        next_page: u8,
    ) -> PrewarmPlan<N> {
        let mut out = PrewarmPlan::new();
        if policy == PrewarmPolicy::Disabled {
            return out;
        }
        for item in self.items.iter().take(self.len).flatten() {
            let keep = match policy {
                PrewarmPolicy::Disabled => false,
                PrewarmPolicy::FirstAndNext => item.page == first_page || item.page == next_page,
                PrewarmPolicy::Full => true,
            };
            if keep {
                let _ = out.push(*item);
            }
        }
        out
    }

    /// Returns the item at `index`, if present.
    #[inline]
    pub fn get(&self, index: usize) -> Option<PrewarmItem> {
        if index < self.len {
            self.items[index]
        } else {
            None
        }
    }
}

/// Stateful, interruptible runner executing a [`PrewarmPlan`].
#[derive(Debug, Clone)]
pub struct PrewarmRunner<const N: usize> {
    plan: PrewarmPlan<N>,
    warmed: [bool; N],
    hit: [bool; N],
    cursor: usize,
    stats: PrewarmStats,
}

impl<const N: usize> PrewarmRunner<N> {
    /// Creates a new runner for the given pruned plan.
    pub fn new(plan: PrewarmPlan<N>) -> Self {
        Self {
            plan,
            warmed: [false; N],
            hit: [false; N],
            cursor: 0,
            stats: PrewarmStats::default(),
        }
    }

    /// Advances prewarming by at most one item.
    ///
    /// When `input_pending` is `true`, yields immediately with
    /// [`StepResult::Interrupted`] without advancing the cursor.
    pub fn step(&mut self, input_pending: bool) -> StepResult {
        if input_pending {
            self.stats.interrupted_count = self.stats.interrupted_count.saturating_add(1);
            return StepResult::Interrupted;
        }
        if self.cursor >= self.plan.len() {
            return StepResult::Done;
        }
        let idx = self.cursor;
        self.cursor += 1;
        if let Some(item) = self.plan.get(idx) {
            self.warmed[idx] = true;
            self.stats.items_warmed = self.stats.items_warmed.saturating_add(1);
            self.stats.bytes_warmed = self.stats.bytes_warmed.saturating_add(item.bytes);
            self.stats.cold_start_us = self.stats.cold_start_us.saturating_add(item.cost_us);
            StepResult::Warmed(item.id)
        } else {
            StepResult::Done
        }
    }

    /// Records that an asset was actually used by the UI.
    ///
    /// Returns `true` on a cache hit (already warmed), or `false` on a miss
    /// (adds the asset's cost to `first_page_switch_us`).
    pub fn record_use(&mut self, id: u16, cost_us_on_miss: u32) -> bool {
        for i in 0..self.plan.len() {
            if let Some(item) = self.plan.get(i)
                && item.id == id
            {
                if self.warmed[i] {
                    if !self.hit[i] {
                        self.hit[i] = true;
                        self.stats.bytes_hit = self.stats.bytes_hit.saturating_add(item.bytes);
                    }
                    return true;
                } else {
                    self.stats.first_page_switch_us = self
                        .stats
                        .first_page_switch_us
                        .saturating_add(cost_us_on_miss);
                    return false;
                }
            }
        }
        self.stats.first_page_switch_us = self
            .stats
            .first_page_switch_us
            .saturating_add(cost_us_on_miss);
        false
    }

    /// Returns whether all items in the plan have been processed.
    #[inline]
    pub fn is_done(&self) -> bool {
        self.cursor >= self.plan.len()
    }

    /// Returns the collected telemetry snapshot.
    #[inline]
    pub const fn stats(&self) -> PrewarmStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plan() -> PrewarmPlan<6> {
        let mut plan = PrewarmPlan::new();
        // Page 0: first screen
        assert!(plan.push(PrewarmItem {
            id: 1,
            page: 0,
            kind: AssetKind::FontLookup,
            bytes: 256,
            cost_us: 120,
        }));
        assert!(plan.push(PrewarmItem {
            id: 2,
            page: 0,
            kind: AssetKind::TextLayout,
            bytes: 512,
            cost_us: 180,
        }));
        // Page 1: next screen
        assert!(plan.push(PrewarmItem {
            id: 3,
            page: 1,
            kind: AssetKind::ImageDecode,
            bytes: 4096,
            cost_us: 900,
        }));
        // Page 2: rarely visited screen
        assert!(plan.push(PrewarmItem {
            id: 4,
            page: 2,
            kind: AssetKind::ImageDecode,
            bytes: 8192,
            cost_us: 1500,
        }));
        plan
    }

    #[test]
    fn compare_disabled_first_and_next_and_full_policies() {
        let base = sample_plan();

        let mut disabled = PrewarmRunner::new(base.pruned(PrewarmPolicy::Disabled, 0, 1));
        while disabled.step(false) != StepResult::Done {}
        // Simulate first screen + switch to page 1.
        assert!(!disabled.record_use(1, 120));
        assert!(!disabled.record_use(2, 180));
        assert!(!disabled.record_use(3, 900));
        let ds = disabled.stats();
        assert_eq!(ds.cold_start_us, 0);
        assert_eq!(ds.first_page_switch_us, 1200);
        assert_eq!(ds.bytes_wasted(), 0);

        let mut on_demand = PrewarmRunner::new(base.pruned(PrewarmPolicy::FirstAndNext, 0, 1));
        while on_demand.step(false) != StepResult::Done {}
        assert!(on_demand.record_use(1, 120));
        assert!(on_demand.record_use(2, 180));
        assert!(on_demand.record_use(3, 900));
        let os = on_demand.stats();
        assert_eq!(os.cold_start_us, 1200);
        assert_eq!(os.first_page_switch_us, 0);
        assert_eq!(os.bytes_hit, 256 + 512 + 4096);
        assert_eq!(os.bytes_wasted(), 0);

        let mut full = PrewarmRunner::new(base.pruned(PrewarmPolicy::Full, 0, 1));
        while full.step(false) != StepResult::Done {}
        assert!(full.record_use(1, 120));
        assert!(full.record_use(2, 180));
        assert!(full.record_use(3, 900));
        let fs = full.stats();
        assert_eq!(fs.cold_start_us, 2700);
        assert_eq!(fs.first_page_switch_us, 0);
        assert_eq!(fs.bytes_wasted(), 8192);
    }

    #[test]
    fn input_interrupts_prewarm_without_losing_events() {
        let base = sample_plan();
        let mut runner = PrewarmRunner::new(base.pruned(PrewarmPolicy::FirstAndNext, 0, 1));
        let mut events_handled = 0u32;

        assert_eq!(runner.step(false), StepResult::Warmed(1));
        // Input arrives mid-prewarm.
        assert_eq!(runner.step(true), StepResult::Interrupted);
        events_handled += 1;
        // Resumes cleanly from item 2.
        assert_eq!(runner.step(false), StepResult::Warmed(2));
        assert_eq!(runner.step(false), StepResult::Warmed(3));
        assert_eq!(runner.step(false), StepResult::Done);
        assert_eq!(events_handled, 1);
        assert_eq!(runner.stats().interrupted_count, 1);
        assert_eq!(runner.stats().items_warmed, 3);
    }
}
