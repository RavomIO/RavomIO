//! E-paper (EPD) partial/full refresh policy based on confirmed panel history.
//!
//! Tracks consecutive partial refreshes, accumulated local inversion cost, and
//! cold-boot / power-loss state using board-configured thresholds. History is
//! updated **only** when [`EpdRefreshPolicy::commit_confirmed`] is called after
//! the panel confirms completion, so a failed transfer never resets counters
//! prematurely.

/// Board-level parameters governing EPD partial vs. full refresh decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct EpdPolicyConfig {
    /// Maximum consecutive partial refreshes allowed before forcing a full refresh.
    pub max_partial_refreshes: u16,
    /// Maximum accumulated local inversion cost before forcing a full refresh.
    pub max_inversion_budget: u32,
    /// Dirty area percentage (0..=100) above which a refresh is treated as a full page turn.
    pub full_refresh_area_ratio_percent: u8,
    /// Whether the first refresh after power-on or power-loss recovery must be full.
    pub force_full_on_boot: bool,
}

impl Default for EpdPolicyConfig {
    fn default() -> Self {
        Self {
            max_partial_refreshes: 5,
            max_inversion_budget: 1000,
            full_refresh_area_ratio_percent: 60,
            force_full_on_boot: true,
        }
    }
}

/// Selected refresh waveform mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum EpdRefreshMode {
    /// Fast partial refresh (may accumulate ghosting on real panels).
    Partial,
    /// Full refresh cycle to clear accumulated panel state.
    Full,
}

/// Reason explaining why a refresh mode was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum EpdRefreshReason {
    /// First refresh after cold boot or power-loss recovery.
    ColdBoot,
    /// Caller explicitly requested a full refresh.
    Forced,
    /// Dirty area met or exceeded `full_refresh_area_ratio_percent`.
    FullPageArea,
    /// Consecutive partial refresh count reached `max_partial_refreshes`.
    PartialCountLimit,
    /// Accumulated inversion cost would reach or exceed `max_inversion_budget`.
    InversionBudgetLimit,
    /// All thresholds remain within budget; partial refresh is allowed.
    PartialAllowed,
}

/// Decision produced by [`EpdRefreshPolicy::decide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct EpdRefreshDecision {
    pub mode: EpdRefreshMode,
    pub reason: EpdRefreshReason,
}

/// Confirmed refresh history snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct EpdRefreshHistory {
    pub consecutive_partials: u16,
    pub accumulated_inversion: u32,
    pub last_confirmed_full: bool,
    pub boot_sync_done: bool,
    pub total_full_refreshes: u32,
    pub total_partial_refreshes: u32,
    pub failed_attempts: u32,
}

/// Stateful, zero-allocation EPD refresh policy engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpdRefreshPolicy {
    config: EpdPolicyConfig,
    screen_area: u32,
    history: EpdRefreshHistory,
}

impl EpdRefreshPolicy {
    /// Create a new policy engine for a panel of `width x height` pixels.
    pub const fn new(config: EpdPolicyConfig, width: u16, height: u16) -> Self {
        Self {
            config,
            screen_area: (width as u32) * (height as u32),
            history: EpdRefreshHistory {
                consecutive_partials: 0,
                accumulated_inversion: 0,
                last_confirmed_full: false,
                boot_sync_done: false,
                total_full_refreshes: 0,
                total_partial_refreshes: 0,
                failed_attempts: 0,
            },
        }
    }

    /// Return the active board configuration.
    #[inline]
    pub const fn config(&self) -> EpdPolicyConfig {
        self.config
    }

    /// Return the current confirmed history snapshot.
    #[inline]
    pub const fn history(&self) -> EpdRefreshHistory {
        self.history
    }

    /// Return the extra RAM footprint (in bytes) of this policy instance.
    #[inline]
    pub const fn extra_ram_bytes() -> usize {
        core::mem::size_of::<Self>()
    }

    /// Decide whether the next refresh should be partial or full without mutating history.
    pub fn decide(
        &self,
        dirty_area: u32,
        inversion_delta: u32,
        force_full: bool,
    ) -> EpdRefreshDecision {
        if force_full {
            return EpdRefreshDecision {
                mode: EpdRefreshMode::Full,
                reason: EpdRefreshReason::Forced,
            };
        }

        if self.config.force_full_on_boot && !self.history.boot_sync_done {
            return EpdRefreshDecision {
                mode: EpdRefreshMode::Full,
                reason: EpdRefreshReason::ColdBoot,
            };
        }

        if self.screen_area > 0 {
            let threshold = (self.screen_area as u64)
                .saturating_mul(self.config.full_refresh_area_ratio_percent.min(100) as u64)
                / 100;
            if (dirty_area as u64) >= threshold && threshold > 0 {
                return EpdRefreshDecision {
                    mode: EpdRefreshMode::Full,
                    reason: EpdRefreshReason::FullPageArea,
                };
            }
        }

        if self.history.consecutive_partials >= self.config.max_partial_refreshes {
            return EpdRefreshDecision {
                mode: EpdRefreshMode::Full,
                reason: EpdRefreshReason::PartialCountLimit,
            };
        }

        let projected_inversion = self
            .history
            .accumulated_inversion
            .saturating_add(inversion_delta);
        if projected_inversion >= self.config.max_inversion_budget {
            return EpdRefreshDecision {
                mode: EpdRefreshMode::Full,
                reason: EpdRefreshReason::InversionBudgetLimit,
            };
        }

        EpdRefreshDecision {
            mode: EpdRefreshMode::Partial,
            reason: EpdRefreshReason::PartialAllowed,
        }
    }

    /// Commit a refresh result **only after the panel confirms completion**.
    pub fn commit_confirmed(&mut self, decision: EpdRefreshDecision, inversion_delta: u32) {
        self.history.boot_sync_done = true;
        match decision.mode {
            EpdRefreshMode::Full => {
                self.history.consecutive_partials = 0;
                self.history.accumulated_inversion = 0;
                self.history.last_confirmed_full = true;
                self.history.total_full_refreshes =
                    self.history.total_full_refreshes.saturating_add(1);
            }
            EpdRefreshMode::Partial => {
                self.history.consecutive_partials =
                    self.history.consecutive_partials.saturating_add(1);
                self.history.accumulated_inversion = self
                    .history
                    .accumulated_inversion
                    .saturating_add(inversion_delta);
                self.history.last_confirmed_full = false;
                self.history.total_partial_refreshes =
                    self.history.total_partial_refreshes.saturating_add(1);
            }
        }
    }

    /// Record a failed refresh attempt without resetting or advancing refresh counters.
    pub fn record_failed(&mut self) {
        self.history.failed_attempts = self.history.failed_attempts.saturating_add(1);
    }

    /// Mark panel history as invalid after power loss so the next refresh can force a full sync.
    pub fn restore_after_power_loss(&mut self) {
        self.history.consecutive_partials = 0;
        self.history.accumulated_inversion = 0;
        self.history.last_confirmed_full = false;
        self.history.boot_sync_done = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> EpdPolicyConfig {
        EpdPolicyConfig {
            max_partial_refreshes: 3,
            max_inversion_budget: 250,
            full_refresh_area_ratio_percent: 60,
            force_full_on_boot: true,
        }
    }

    #[test]
    fn repeated_digit_updates_trigger_partial_count_limit() {
        let mut policy = EpdRefreshPolicy::new(test_config(), 200, 200);
        let small_area = 20 * 30; // 600 px = 1.5%

        // Cold boot must be full.
        let d0 = policy.decide(small_area, 40, false);
        assert_eq!(d0.mode, EpdRefreshMode::Full);
        assert_eq!(d0.reason, EpdRefreshReason::ColdBoot);
        policy.commit_confirmed(d0, 40);

        // Next 3 small updates are partial.
        for expected_count in 1..=3 {
            let d = policy.decide(small_area, 40, false);
            assert_eq!(d.mode, EpdRefreshMode::Partial);
            assert_eq!(d.reason, EpdRefreshReason::PartialAllowed);
            policy.commit_confirmed(d, 40);
            assert_eq!(policy.history().consecutive_partials, expected_count);
        }

        // 4th update hits partial count limit -> full refresh.
        let d4 = policy.decide(small_area, 40, false);
        assert_eq!(d4.mode, EpdRefreshMode::Full);
        assert_eq!(d4.reason, EpdRefreshReason::PartialCountLimit);
        policy.commit_confirmed(d4, 40);
        assert_eq!(policy.history().consecutive_partials, 0);
        assert_eq!(policy.history().accumulated_inversion, 0);
        assert_eq!(policy.history().total_full_refreshes, 2);
        assert_eq!(policy.history().total_partial_refreshes, 3);
    }

    #[test]
    fn inversion_budget_forces_full_before_count_limit() {
        let mut policy = EpdRefreshPolicy::new(test_config(), 200, 200);
        let small_area = 100;

        let d0 = policy.decide(small_area, 0, false);
        policy.commit_confirmed(d0, 0);

        let d1 = policy.decide(small_area, 150, false);
        assert_eq!(d1.mode, EpdRefreshMode::Partial);
        policy.commit_confirmed(d1, 150);

        // 150 + 120 = 270 >= 250 -> InversionBudgetLimit.
        let d2 = policy.decide(small_area, 120, false);
        assert_eq!(d2.mode, EpdRefreshMode::Full);
        assert_eq!(d2.reason, EpdRefreshReason::InversionBudgetLimit);
    }

    #[test]
    fn full_page_turn_forces_full_refresh() {
        let mut policy = EpdRefreshPolicy::new(test_config(), 200, 200);
        let d0 = policy.decide(100, 0, false);
        policy.commit_confirmed(d0, 0);

        let page_area = 200 * 120; // exactly 60% of 40000
        let d1 = policy.decide(page_area, 10, false);
        assert_eq!(d1.mode, EpdRefreshMode::Full);
        assert_eq!(d1.reason, EpdRefreshReason::FullPageArea);
    }

    #[test]
    fn failed_refresh_does_not_reset_history() {
        let mut policy = EpdRefreshPolicy::new(test_config(), 200, 200);
        let d0 = policy.decide(100, 0, false);
        policy.commit_confirmed(d0, 0);

        let d1 = policy.decide(100, 80, false);
        policy.commit_confirmed(d1, 80);

        let d2 = policy.decide(100, 200, false);
        assert_eq!(d2.mode, EpdRefreshMode::Full);
        assert_eq!(d2.reason, EpdRefreshReason::InversionBudgetLimit);

        // Transfer fails -> history must NOT be reset.
        policy.record_failed();
        assert_eq!(policy.history().consecutive_partials, 1);
        assert_eq!(policy.history().accumulated_inversion, 80);
        assert_eq!(policy.history().failed_attempts, 1);
        assert_eq!(policy.history().total_full_refreshes, 1);

        // Next decision still demands full refresh.
        let d3 = policy.decide(100, 200, false);
        assert_eq!(d3.mode, EpdRefreshMode::Full);
        assert_eq!(d3.reason, EpdRefreshReason::InversionBudgetLimit);
    }

    #[test]
    fn power_loss_recovery_forces_cold_boot_full_refresh() {
        let mut policy = EpdRefreshPolicy::new(test_config(), 200, 200);
        let d0 = policy.decide(100, 0, false);
        policy.commit_confirmed(d0, 0);
        let d1 = policy.decide(100, 20, false);
        assert_eq!(d1.mode, EpdRefreshMode::Partial);
        policy.commit_confirmed(d1, 20);

        policy.restore_after_power_loss();
        let d2 = policy.decide(100, 20, false);
        assert_eq!(d2.mode, EpdRefreshMode::Full);
        assert_eq!(d2.reason, EpdRefreshReason::ColdBoot);
        assert!(EpdRefreshPolicy::extra_ram_bytes() <= 64);
    }
}
