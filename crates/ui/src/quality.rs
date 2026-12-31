//! Hysteresis-based visual quality degradation for non-essential effects (`no_std`).
//!
//! Tracks per-frame durations against a target budget and temporarily disables optional
//! decorative effects (such as drop shadows or extra blur) after sustained over-budget
//! frames. Recovering back to [`QualityLevel::Full`] requires consecutive frames with
//! stable headroom below `budget_us - recover_headroom_us` to avoid oscillation.
//!
//! Application state, input handling, logical animation durations, text, focus rings,
//! and hints are never altered by quality level transitions.

/// Active visual quality tier for optional decorative effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum QualityLevel {
    /// All optional decorative effects are enabled.
    #[default]
    Full,
    /// Optional decorative effects are temporarily disabled to protect frame pacing.
    Reduced,
}

impl QualityLevel {
    /// Returns the effective visual flags for this quality tier.
    #[inline]
    pub const fn effects(self) -> QualityEffects {
        match self {
            Self::Full => QualityEffects {
                decorative_shadows: true,
                extra_blur: true,
                text_visible: true,
                focus_visible: true,
                hints_visible: true,
            },
            Self::Reduced => QualityEffects {
                decorative_shadows: false,
                extra_blur: false,
                text_visible: true,
                focus_visible: true,
                hints_visible: true,
            },
        }
    }
}

/// Visual effect toggles derived from a [`QualityLevel`].
///
/// Core readability flags (`text_visible`, `focus_visible`, `hints_visible`) are always
/// `true` regardless of degradation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct QualityEffects {
    /// Whether optional decorative drop shadows should be rendered.
    pub decorative_shadows: bool,
    /// Whether optional extra blur/softening passes should be rendered.
    pub extra_blur: bool,
    /// Always `true`: primary text must stay visible during degradation.
    pub text_visible: bool,
    /// Always `true`: focus indicators must stay visible during degradation.
    pub focus_visible: bool,
    /// Always `true`: interaction hints must stay visible during degradation.
    pub hints_visible: bool,
}

/// Configuration for hysteresis-based quality degradation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct QualityPolicy {
    /// Target frame time budget in microseconds.
    pub budget_us: u32,
    /// Consecutive over-budget frames required before switching from `Full` to `Reduced`.
    pub degrade_after_over_budget: u8,
    /// Margin below `budget_us` required for a frame to count as stable headroom.
    pub recover_headroom_us: u32,
    /// Consecutive stable-headroom frames required before switching from `Reduced` to `Full`.
    pub recover_after_stable: u8,
}

impl QualityPolicy {
    /// Default 60 FPS (16.6 ms) hysteresis policy.
    pub const DEFAULT_60FPS: Self = Self {
        budget_us: 16_666,
        degrade_after_over_budget: 3,
        recover_headroom_us: 3_000,
        recover_after_stable: 5,
    };

    /// Creates a policy with explicit thresholds. Zero streak thresholds are clamped to `1`.
    #[inline]
    pub const fn new(
        budget_us: u32,
        degrade_after_over_budget: u8,
        recover_headroom_us: u32,
        recover_after_stable: u8,
    ) -> Self {
        Self {
            budget_us,
            degrade_after_over_budget: if degrade_after_over_budget == 0 {
                1
            } else {
                degrade_after_over_budget
            },
            recover_headroom_us,
            recover_after_stable: if recover_after_stable == 0 {
                1
            } else {
                recover_after_stable
            },
        }
    }

    /// Maximum frame time (in microseconds) that counts as stable recovery headroom.
    #[inline]
    pub const fn recover_threshold_us(self) -> u32 {
        self.budget_us.saturating_sub(self.recover_headroom_us)
    }
}

/// Cumulative runtime telemetry for a [`QualityController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct QualityStats {
    /// Total number of recorded frames.
    pub frames: u32,
    /// Number of frames that exceeded `policy.budget_us`.
    pub over_budget_frames: u32,
    /// Number of `Full -> Reduced` transitions.
    pub degrade_count: u32,
    /// Number of `Reduced -> Full` transitions.
    pub recover_count: u32,
    /// Highest single frame duration observed (microseconds).
    pub max_frame_us: u32,
    /// Sum of all recorded frame durations (microseconds).
    pub total_frame_us: u64,
    /// Current active quality tier.
    pub level: QualityLevel,
}

/// Allocation-free quality controller with hysteresis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct QualityController {
    policy: QualityPolicy,
    enabled: bool,
    over_streak: u8,
    stable_streak: u8,
    stats: QualityStats,
}

impl QualityController {
    /// Creates an enabled controller using `policy`.
    #[inline]
    pub const fn new(policy: QualityPolicy) -> Self {
        Self {
            policy: QualityPolicy::new(
                policy.budget_us,
                policy.degrade_after_over_budget,
                policy.recover_headroom_us,
                policy.recover_after_stable,
            ),
            enabled: true,
            over_streak: 0,
            stable_streak: 0,
            stats: QualityStats {
                frames: 0,
                over_budget_frames: 0,
                degrade_count: 0,
                recover_count: 0,
                max_frame_us: 0,
                total_frame_us: 0,
                level: QualityLevel::Full,
            },
        }
    }

    /// Creates a disabled controller that records frame telemetry while always staying `Full`.
    #[inline]
    pub const fn disabled(budget_us: u32) -> Self {
        let mut ctrl = Self::new(QualityPolicy::new(budget_us, 1, 0, 1));
        ctrl.enabled = false;
        ctrl
    }

    /// Records a single frame duration (in microseconds) and returns the active [`QualityLevel`].
    pub fn record_frame(&mut self, frame_us: u32) -> QualityLevel {
        self.stats.frames = self.stats.frames.saturating_add(1);
        self.stats.total_frame_us = self.stats.total_frame_us.saturating_add(frame_us as u64);
        if frame_us > self.stats.max_frame_us {
            self.stats.max_frame_us = frame_us;
        }

        let over_budget = frame_us > self.policy.budget_us;
        if over_budget {
            self.stats.over_budget_frames = self.stats.over_budget_frames.saturating_add(1);
        }

        if !self.enabled {
            return self.stats.level;
        }

        if over_budget {
            self.stable_streak = 0;
            self.over_streak = self.over_streak.saturating_add(1);
            if self.stats.level == QualityLevel::Full
                && self.over_streak >= self.policy.degrade_after_over_budget
            {
                self.stats.level = QualityLevel::Reduced;
                self.stats.degrade_count = self.stats.degrade_count.saturating_add(1);
                self.over_streak = 0;
            }
        } else {
            self.over_streak = 0;
            if frame_us <= self.policy.recover_threshold_us() {
                self.stable_streak = self.stable_streak.saturating_add(1);
                if self.stats.level == QualityLevel::Reduced
                    && self.stable_streak >= self.policy.recover_after_stable
                {
                    self.stats.level = QualityLevel::Full;
                    self.stats.recover_count = self.stats.recover_count.saturating_add(1);
                    self.stable_streak = 0;
                }
            } else {
                // Inside hysteresis deadband: neither over budget nor enough headroom to recover.
                self.stable_streak = 0;
            }
        }

        self.stats.level
    }

    /// Returns the current [`QualityLevel`].
    #[inline]
    pub const fn level(&self) -> QualityLevel {
        self.stats.level
    }

    /// Returns the current [`QualityEffects`] toggles.
    #[inline]
    pub const fn effects(&self) -> QualityEffects {
        self.stats.level.effects()
    }

    /// Returns a snapshot of cumulative telemetry.
    #[inline]
    pub const fn stats(&self) -> QualityStats {
        self.stats
    }

    /// Resets counters and restores [`QualityLevel::Full`].
    #[inline]
    pub fn reset(&mut self) {
        self.over_streak = 0;
        self.stable_streak = 0;
        self.stats = QualityStats {
            frames: 0,
            over_budget_frames: 0,
            degrade_count: 0,
            recover_count: 0,
            max_frame_us: 0,
            total_frame_us: 0,
            level: QualityLevel::Full,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_policy() -> QualityPolicy {
        QualityPolicy::new(16_000, 3, 3_000, 4)
    }

    #[test]
    fn sustained_overload_degrades_then_stable_headroom_recovers() {
        let mut ctrl = QualityController::new(test_policy());

        // 2 over-budget frames are below the degrade threshold (3).
        assert_eq!(ctrl.record_frame(18_000), QualityLevel::Full);
        assert_eq!(ctrl.record_frame(19_000), QualityLevel::Full);
        // 3rd consecutive over-budget frame triggers degradation.
        assert_eq!(ctrl.record_frame(20_000), QualityLevel::Reduced);

        let reduced = ctrl.effects();
        assert!(!reduced.decorative_shadows);
        assert!(!reduced.extra_blur);
        assert!(reduced.text_visible);
        assert!(reduced.focus_visible);
        assert!(reduced.hints_visible);

        // 3 frames with stable headroom (<= 13_000 us) keep Reduced until 4th consecutive frame.
        assert_eq!(ctrl.record_frame(12_000), QualityLevel::Reduced);
        assert_eq!(ctrl.record_frame(12_500), QualityLevel::Reduced);
        assert_eq!(ctrl.record_frame(13_000), QualityLevel::Reduced);
        assert_eq!(ctrl.record_frame(11_000), QualityLevel::Full);

        let full = ctrl.effects();
        assert!(full.decorative_shadows);
        assert!(full.extra_blur);
        assert!(full.text_visible);
        assert!(full.focus_visible);
        assert!(full.hints_visible);

        let stats = ctrl.stats();
        assert_eq!(stats.frames, 7);
        assert_eq!(stats.over_budget_frames, 3);
        assert_eq!(stats.degrade_count, 1);
        assert_eq!(stats.recover_count, 1);
        assert_eq!(stats.max_frame_us, 20_000);
        assert_eq!(stats.total_frame_us, 105_500);
    }

    #[test]
    fn short_spike_does_not_degrade() {
        let mut ctrl = QualityController::new(test_policy());
        let trace = [12_000, 12_500, 24_000, 22_000, 14_000, 12_000, 25_000, 13_000];
        for frame_us in trace {
            assert_eq!(ctrl.record_frame(frame_us), QualityLevel::Full);
        }
        let stats = ctrl.stats();
        assert_eq!(stats.degrade_count, 0);
        assert_eq!(stats.recover_count, 0);
        assert_eq!(stats.over_budget_frames, 3);
    }

    #[test]
    fn deadband_oscillation_prevents_flapping() {
        let mut ctrl = QualityController::new(test_policy());

        // Enter Reduced via sustained overload.
        for _ in 0..3 {
            ctrl.record_frame(18_000);
        }
        assert_eq!(ctrl.level(), QualityLevel::Reduced);

        // Oscillate inside the deadband (13_001..=16_000) and occasional headroom frames.
        let trace = [
            14_000, 15_500, 12_500, 14_500, 12_000, 15_000, 13_500, 12_000,
        ];
        for frame_us in trace {
            assert_eq!(ctrl.record_frame(frame_us), QualityLevel::Reduced);
        }
        let stats = ctrl.stats();
        assert_eq!(stats.degrade_count, 1);
        assert_eq!(stats.recover_count, 0);
    }

    #[test]
    fn disabled_controller_keeps_default_full_quality() {
        let mut ctrl = QualityController::disabled(16_000);
        for _ in 0..10 {
            assert_eq!(ctrl.record_frame(30_000), QualityLevel::Full);
        }
        let stats = ctrl.stats();
        assert_eq!(stats.frames, 10);
        assert_eq!(stats.over_budget_frames, 10);
        assert_eq!(stats.degrade_count, 0);
        assert_eq!(stats.recover_count, 0);
    }
}
