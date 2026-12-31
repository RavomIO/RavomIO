//! Board-level wake source policy and one-shot held-key suppression.
//!
//! Inspired by ESP-IDF `esp_sleep_get_wakeup_cause()`: timer background maintenance,
//! UART, GPIO, and unknown wake sources can all resume the CPU, but only confirmed
//! user intent should power the display and dispatch menu key events.

/// Bitmask of hardware wake sources observed upon exiting sleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WakeSourceMask(u8);

impl WakeSourceMask {
    /// No wake source reported.
    pub const NONE: Self = Self(0);
    /// GPIO / button wake source.
    pub const GPIO: Self = Self(1 << 0);
    /// Periodic timer / RTC maintenance wake source.
    pub const TIMER: Self = Self(1 << 1);
    /// UART / serial wake source.
    pub const UART: Self = Self(1 << 2);
    /// Unknown or unclassified wake source.
    pub const UNKNOWN: Self = Self(1 << 3);

    /// Combine two source masks.
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Raw bit representation.
    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if no wake source bit is set.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if all bits in `other` are present in `self`.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Number of distinct wake source bits set.
    #[inline]
    pub const fn count_sources(self) -> u32 {
        self.0.count_ones()
    }

    /// Returns `true` when more than one wake source fired simultaneously.
    #[inline]
    pub const fn is_multi_source(self) -> bool {
        self.0.count_ones() > 1
    }

    /// Returns `true` when only the timer source is active.
    #[inline]
    pub const fn is_timer_only(self) -> bool {
        self.0 == Self::TIMER.0
    }

    /// Returns `true` when only the GPIO source is active.
    #[inline]
    pub const fn is_gpio_only(self) -> bool {
        self.0 == Self::GPIO.0
    }

    /// Returns `true` when only the UART source is active.
    #[inline]
    pub const fn is_uart_only(self) -> bool {
        self.0 == Self::UART.0
    }

    /// Returns `true` when the unknown source bit is set.
    #[inline]
    pub const fn has_unknown(self) -> bool {
        self.contains(Self::UNKNOWN)
    }
}

/// Lifecycle phase from wake source classification to first rendered frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeStage {
    /// Device is asleep; display and backlight are off.
    Sleeping,
    /// Wake source was inspected and suppressed (empty, unknown, or ambiguous multi-source).
    SourceClassified,
    /// Non-interactive background maintenance (e.g. timer or UART) with screen kept off.
    BackgroundMaintenance,
    /// Confirmed user wake turned the backlight on; awaiting first frame.
    BacklightOn,
    /// First UI frame has been presented after backlight turn-on.
    FirstFramePresented,
}

/// Board policy controlling when wake sources light the display and suppress held keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WakePolicy {
    /// Whether a GPIO-only wake lights the screen.
    pub light_on_gpio: bool,
    /// Whether a timer-only wake lights the screen.
    pub light_on_timer: bool,
    /// Whether a UART-only wake lights the screen.
    pub light_on_uart: bool,
    /// Whether an unknown wake source lights the screen.
    pub light_on_unknown: bool,
    /// Whether simultaneous multi-source wakes are allowed to light the screen.
    pub allow_multi_source_display: bool,
    /// Whether a key still held from wake must be consumed once before normal dispatch.
    pub consume_held_wake_key: bool,
}

impl WakePolicy {
    /// Safe board default: only confirmed GPIO-only wake lights the screen, and held
    /// wake keys are consumed once to prevent accidental menu actions.
    pub const fn board_default() -> Self {
        Self {
            light_on_gpio: true,
            light_on_timer: false,
            light_on_uart: false,
            light_on_unknown: false,
            allow_multi_source_display: false,
            consume_held_wake_key: true,
        }
    }
}

impl Default for WakePolicy {
    fn default() -> Self {
        Self::board_default()
    }
}

/// Policy decision returned by [`WakeController::on_wake`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WakeDecision {
    /// Whether the backlight/display should be powered on.
    pub light_screen: bool,
    /// Whether a held wake key was armed for one-shot suppression.
    pub suppress_held_key: bool,
    /// Whether subsequent key events may be dispatched immediately.
    pub dispatch_key_events: bool,
    /// Resulting wake lifecycle stage.
    pub stage: WakeStage,
}

/// Stateful tracker for wake policy, backlight turn-on count, and wake-to-first-frame stage.
#[derive(Debug, Clone, Copy)]
pub struct WakeController {
    policy: WakePolicy,
    stage: WakeStage,
    backlight_on: bool,
    backlight_on_count: u32,
    held_wake_key_pending: bool,
    first_frame_done: bool,
    last_sources: WakeSourceMask,
}

impl WakeController {
    /// Create a new controller starting in [`WakeStage::Sleeping`].
    pub const fn new(policy: WakePolicy) -> Self {
        Self {
            policy,
            stage: WakeStage::Sleeping,
            backlight_on: false,
            backlight_on_count: 0,
            held_wake_key_pending: false,
            first_frame_done: false,
            last_sources: WakeSourceMask::NONE,
        }
    }

    /// Evaluate a wake event and update backlight/stage state.
    pub fn on_wake(&mut self, sources: WakeSourceMask, wake_key_held: bool) -> WakeDecision {
        self.last_sources = sources;
        self.held_wake_key_pending = false;

        let (light_screen, next_stage) = if sources.is_empty() || sources.has_unknown() {
            (self.policy.light_on_unknown, WakeStage::SourceClassified)
        } else if sources.is_multi_source() {
            let allow = self.policy.allow_multi_source_display
                && sources.contains(WakeSourceMask::GPIO)
                && self.policy.light_on_gpio;
            (allow, WakeStage::SourceClassified)
        } else if sources.is_timer_only() {
            (self.policy.light_on_timer, WakeStage::BackgroundMaintenance)
        } else if sources.is_uart_only() {
            (self.policy.light_on_uart, WakeStage::BackgroundMaintenance)
        } else if sources.is_gpio_only() {
            (self.policy.light_on_gpio, WakeStage::SourceClassified)
        } else {
            (false, WakeStage::SourceClassified)
        };

        let suppress_held_key = wake_key_held
            && self.policy.consume_held_wake_key
            && (sources.contains(WakeSourceMask::GPIO) || sources.has_unknown());
        if suppress_held_key {
            self.held_wake_key_pending = true;
        }

        if light_screen {
            if !self.backlight_on {
                self.backlight_on = true;
                self.backlight_on_count = self.backlight_on_count.saturating_add(1);
                self.first_frame_done = false;
            }
            self.stage = WakeStage::BacklightOn;
        } else {
            self.backlight_on = false;
            self.first_frame_done = false;
            self.stage = next_stage;
        }

        WakeDecision {
            light_screen,
            suppress_held_key,
            dispatch_key_events: self.backlight_on && !self.held_wake_key_pending,
            stage: self.stage,
        }
    }

    /// Filter a key event according to backlight state and the one-shot held-key rule.
    ///
    /// Returns `true` only when the event should be dispatched to the UI/menu.
    pub fn filter_key_event(&mut self, _key_down: bool, is_release: bool) -> bool {
        if self.held_wake_key_pending {
            if is_release {
                self.held_wake_key_pending = false;
            }
            return false;
        }
        self.backlight_on
    }

    /// Record that the first UI frame after backlight turn-on has been presented.
    pub fn mark_first_frame(&mut self) {
        if self.backlight_on && !self.first_frame_done {
            self.first_frame_done = true;
            self.stage = WakeStage::FirstFramePresented;
        }
    }

    /// Transition back to sleep, resetting transient wake state while keeping counters.
    pub fn enter_sleep(&mut self) {
        self.backlight_on = false;
        self.first_frame_done = false;
        self.held_wake_key_pending = false;
        self.stage = WakeStage::Sleeping;
    }

    /// Whether the backlight is currently considered on.
    #[inline]
    pub const fn backlight_on(&self) -> bool {
        self.backlight_on
    }

    /// Cumulative number of times the backlight has been turned on.
    #[inline]
    pub const fn backlight_on_count(&self) -> u32 {
        self.backlight_on_count
    }

    /// Current wake-to-first-frame lifecycle stage.
    #[inline]
    pub const fn stage(&self) -> WakeStage {
        self.stage
    }

    /// Whether a held wake key is still waiting to be released and consumed.
    #[inline]
    pub const fn held_wake_key_pending(&self) -> bool {
        self.held_wake_key_pending
    }

    /// Last wake source mask passed to [`Self::on_wake`].
    #[inline]
    pub const fn last_sources(&self) -> WakeSourceMask {
        self.last_sources
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_maintenance_does_not_light_screen() {
        let mut ctrl = WakeController::new(WakePolicy::board_default());
        let decision = ctrl.on_wake(WakeSourceMask::TIMER, false);

        assert!(!decision.light_screen);
        assert!(!decision.dispatch_key_events);
        assert_eq!(decision.stage, WakeStage::BackgroundMaintenance);
        assert!(!ctrl.backlight_on());
        assert_eq!(ctrl.backlight_on_count(), 0);
        assert!(!ctrl.filter_key_event(true, false));
    }

    #[test]
    fn gpio_wake_lights_screen_and_consumes_held_key_once() {
        let mut ctrl = WakeController::new(WakePolicy::board_default());
        let decision = ctrl.on_wake(WakeSourceMask::GPIO, true);

        assert!(decision.light_screen);
        assert!(decision.suppress_held_key);
        assert!(!decision.dispatch_key_events);
        assert_eq!(decision.stage, WakeStage::BacklightOn);
        assert_eq!(ctrl.backlight_on_count(), 1);
        assert!(ctrl.held_wake_key_pending());

        // Held press is swallowed.
        assert!(!ctrl.filter_key_event(true, false));
        // Release consumes the one-shot flag without dispatching.
        assert!(!ctrl.filter_key_event(false, true));
        assert!(!ctrl.held_wake_key_pending());

        // Next user press is dispatched normally.
        assert!(ctrl.filter_key_event(true, false));

        ctrl.mark_first_frame();
        assert_eq!(ctrl.stage(), WakeStage::FirstFramePresented);
    }

    #[test]
    fn multi_source_and_unknown_do_not_trigger_menu_actions() {
        let mut ctrl = WakeController::new(WakePolicy::board_default());

        let multi = WakeSourceMask::GPIO.union(WakeSourceMask::TIMER);
        let d_multi = ctrl.on_wake(multi, true);
        assert!(!d_multi.light_screen);
        assert!(!d_multi.dispatch_key_events);
        assert_eq!(d_multi.stage, WakeStage::SourceClassified);
        assert_eq!(ctrl.backlight_on_count(), 0);
        assert!(!ctrl.filter_key_event(true, false));

        ctrl.enter_sleep();
        let d_unknown = ctrl.on_wake(WakeSourceMask::UNKNOWN, true);
        assert!(!d_unknown.light_screen);
        assert!(!d_unknown.dispatch_key_events);
        assert_eq!(d_unknown.stage, WakeStage::SourceClassified);
        assert_eq!(ctrl.backlight_on_count(), 0);
        assert!(!ctrl.filter_key_event(true, false));
    }

    #[test]
    fn backlight_count_tracks_across_sleep_cycles() {
        let mut ctrl = WakeController::new(WakePolicy::board_default());

        let _ = ctrl.on_wake(WakeSourceMask::TIMER, false);
        assert_eq!(ctrl.backlight_on_count(), 0);

        let _ = ctrl.on_wake(WakeSourceMask::GPIO, false);
        assert_eq!(ctrl.backlight_on_count(), 1);
        ctrl.mark_first_frame();
        assert_eq!(ctrl.stage(), WakeStage::FirstFramePresented);

        ctrl.enter_sleep();
        assert_eq!(ctrl.stage(), WakeStage::Sleeping);

        let _ = ctrl.on_wake(WakeSourceMask::GPIO, false);
        assert_eq!(ctrl.backlight_on_count(), 2);
        assert_eq!(ctrl.stage(), WakeStage::BacklightOn);
    }
}
