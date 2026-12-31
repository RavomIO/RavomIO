//! Semantic interaction feedback decoupled from platform haptic/audio hardware.
//!
//! Inspired by Flutter's `Feedback` API: widgets/controllers report semantic
//! actions ([`FeedbackKind`]) such as confirm, long press, or invalid action,
//! while a replaceable [`FeedbackSink`] maps them to optional buzzer or vibrator
//! outputs. Feedback is non-blocking (`MAX_INPUT_WAIT_MS == 0`) and is
//! suppressed if invoked during a strip render callback.

/// Semantic interaction event that may trigger haptic or audio feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum FeedbackKind {
    /// Confirmed user action (short click / accept).
    Confirm,
    /// Recognized long-press gesture.
    LongPress,
    /// Invalid or rejected action.
    Invalid,
}

/// Output channel enablement policy. Both channels may be disabled independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FeedbackPolicy {
    pub haptic_enabled: bool,
    pub audio_enabled: bool,
}

impl FeedbackPolicy {
    /// Creates a policy with explicit channel enable flags.
    #[inline]
    pub const fn new(haptic_enabled: bool, audio_enabled: bool) -> Self {
        Self {
            haptic_enabled,
            audio_enabled,
        }
    }

    /// Enables both haptic and audio channels.
    #[inline]
    pub const fn both_enabled() -> Self {
        Self {
            haptic_enabled: true,
            audio_enabled: true,
        }
    }

    /// Disables both haptic and audio channels.
    #[inline]
    pub const fn disabled() -> Self {
        Self {
            haptic_enabled: false,
            audio_enabled: false,
        }
    }

    /// Returns `true` if at least one feedback channel is enabled.
    #[inline]
    pub const fn any_enabled(self) -> bool {
        self.haptic_enabled || self.audio_enabled
    }
}

impl Default for FeedbackPolicy {
    fn default() -> Self {
        Self::both_enabled()
    }
}

/// Non-blocking pulse durations (in milliseconds) for a [`FeedbackKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PulseSpec {
    pub haptic_ms: u16,
    pub audio_ms: u16,
}

impl PulseSpec {
    /// Default pulse timings for a semantic [`FeedbackKind`].
    #[inline]
    pub const fn for_kind(kind: FeedbackKind) -> Self {
        match kind {
            FeedbackKind::Confirm => Self {
                haptic_ms: 15,
                audio_ms: 20,
            },
            FeedbackKind::LongPress => Self {
                haptic_ms: 40,
                audio_ms: 35,
            },
            FeedbackKind::Invalid => Self {
                haptic_ms: 60,
                audio_ms: 80,
            },
        }
    }
}

/// Upper bound on input-loop blocking caused by feedback pulses (non-blocking timer).
pub const MAX_INPUT_WAIT_MS: u64 = 0;

/// Replaceable platform sink for haptic/audio feedback.
pub trait FeedbackSink {
    /// Starts feedback for `kind` using non-blocking timing.
    fn emit(&mut self, kind: FeedbackKind, policy: FeedbackPolicy, now_ms: u64);

    /// Advances non-blocking pulse timers to `now_ms`.
    fn tick(&mut self, now_ms: u64);

    /// Returns `true` if either channel is currently active.
    fn is_active(&self) -> bool {
        false
    }
}

/// No-op feedback sink used when buzzer and vibrator peripherals are absent.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullFeedback;

impl FeedbackSink for NullFeedback {
    #[inline]
    fn emit(&mut self, _kind: FeedbackKind, _policy: FeedbackPolicy, _now_ms: u64) {}

    #[inline]
    fn tick(&mut self, _now_ms: u64) {}
}

/// Non-blocking dual-channel pulse timer state machine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NonBlockingPulse {
    haptic_until_ms: Option<u64>,
    audio_until_ms: Option<u64>,
}

impl NonBlockingPulse {
    /// Creates an idle pulse timer.
    #[inline]
    pub const fn new() -> Self {
        Self {
            haptic_until_ms: None,
            audio_until_ms: None,
        }
    }

    /// Triggers pulses according to `kind`, `policy`, and `now_ms`.
    #[inline]
    pub fn trigger(&mut self, kind: FeedbackKind, policy: FeedbackPolicy, now_ms: u64) {
        let spec = PulseSpec::for_kind(kind);
        if policy.haptic_enabled && spec.haptic_ms > 0 {
            self.haptic_until_ms = Some(now_ms.saturating_add(spec.haptic_ms as u64));
        }
        if policy.audio_enabled && spec.audio_ms > 0 {
            self.audio_until_ms = Some(now_ms.saturating_add(spec.audio_ms as u64));
        }
    }

    /// Advances timers to `now_ms` and returns `(haptic_active, audio_active)`.
    #[inline]
    pub fn update(&mut self, now_ms: u64) -> (bool, bool) {
        if let Some(until) = self.haptic_until_ms
            && now_ms >= until
        {
            self.haptic_until_ms = None;
        }
        if let Some(until) = self.audio_until_ms
            && now_ms >= until
        {
            self.audio_until_ms = None;
        }
        (self.haptic_until_ms.is_some(), self.audio_until_ms.is_some())
    }

    /// Returns `true` if either channel is currently active.
    #[inline]
    pub const fn is_active(&self) -> bool {
        self.haptic_until_ms.is_some() || self.audio_until_ms.is_some()
    }
}

/// Statistics recorded by [`FeedbackDispatcher`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FeedbackStats {
    pub confirm_count: u32,
    pub long_press_count: u32,
    pub invalid_count: u32,
    pub suppressed_in_render: u32,
}

impl FeedbackStats {
    /// Total emitted feedback triggers.
    #[inline]
    pub const fn total_emitted(self) -> u32 {
        self.confirm_count
            .saturating_add(self.long_press_count)
            .saturating_add(self.invalid_count)
    }
}

/// Coordinates semantic feedback triggers, channel policy, and render-strip guard.
#[derive(Debug)]
pub struct FeedbackDispatcher<S: FeedbackSink> {
    sink: S,
    policy: FeedbackPolicy,
    in_render_strip: bool,
    stats: FeedbackStats,
}

impl<S: FeedbackSink> FeedbackDispatcher<S> {
    /// Creates a dispatcher wrapping `sink` with `policy`.
    #[inline]
    pub const fn new(sink: S, policy: FeedbackPolicy) -> Self {
        Self {
            sink,
            policy,
            in_render_strip: false,
            stats: FeedbackStats {
                confirm_count: 0,
                long_press_count: 0,
                invalid_count: 0,
                suppressed_in_render: 0,
            },
        }
    }

    /// Updates the channel enablement policy.
    #[inline]
    pub fn set_policy(&mut self, policy: FeedbackPolicy) {
        self.policy = policy;
    }

    /// Returns the active channel enablement policy.
    #[inline]
    pub const fn policy(&self) -> FeedbackPolicy {
        self.policy
    }

    /// Returns a reference to the underlying sink.
    #[inline]
    pub const fn sink(&self) -> &S {
        &self.sink
    }

    /// Returns a mutable reference to the underlying sink.
    #[inline]
    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Returns current trigger statistics.
    #[inline]
    pub const fn stats(&self) -> FeedbackStats {
        self.stats
    }

    /// Enters a strip-render callback where feedback triggers are forbidden.
    #[inline]
    pub fn enter_render_strip(&mut self) {
        self.in_render_strip = true;
    }

    /// Exits a strip-render callback.
    #[inline]
    pub fn exit_render_strip(&mut self) {
        self.in_render_strip = false;
    }

    /// Executes `f` inside a guarded strip-render scope.
    #[inline]
    pub fn with_render_strip<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let prev = self.in_render_strip;
        self.in_render_strip = true;
        let out = f(self);
        self.in_render_strip = prev;
        out
    }

    /// Triggers semantic feedback for a confirmed interaction event.
    ///
    /// Returns `false` if called inside a strip-render callback or when both
    /// channels are disabled.
    #[inline]
    pub fn trigger(&mut self, kind: FeedbackKind, now_ms: u64) -> bool {
        if self.in_render_strip {
            self.stats.suppressed_in_render = self.stats.suppressed_in_render.saturating_add(1);
            return false;
        }
        if !self.policy.any_enabled() {
            return false;
        }
        match kind {
            FeedbackKind::Confirm => {
                self.stats.confirm_count = self.stats.confirm_count.saturating_add(1);
            }
            FeedbackKind::LongPress => {
                self.stats.long_press_count = self.stats.long_press_count.saturating_add(1);
            }
            FeedbackKind::Invalid => {
                self.stats.invalid_count = self.stats.invalid_count.saturating_add(1);
            }
        }
        self.sink.emit(kind, self.policy, now_ms);
        true
    }

    /// Advances non-blocking pulse timers to `now_ms`.
    #[inline]
    pub fn tick(&mut self, now_ms: u64) {
        self.sink.tick(now_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingSink {
        pulse: NonBlockingPulse,
        events: [(Option<FeedbackKind>, u64); 16],
        len: usize,
        haptic_on: bool,
        audio_on: bool,
    }

    impl FeedbackSink for RecordingSink {
        fn emit(&mut self, kind: FeedbackKind, policy: FeedbackPolicy, now_ms: u64) {
            if self.len < self.events.len() {
                self.events[self.len] = (Some(kind), now_ms);
                self.len += 1;
            }
            self.pulse.trigger(kind, policy, now_ms);
            let (h, a) = self.pulse.update(now_ms);
            self.haptic_on = h;
            self.audio_on = a;
        }

        fn tick(&mut self, now_ms: u64) {
            let (h, a) = self.pulse.update(now_ms);
            self.haptic_on = h;
            self.audio_on = a;
        }

        fn is_active(&self) -> bool {
            self.pulse.is_active()
        }
    }

    #[test]
    fn suppresses_feedback_during_multi_strip_redraw() {
        let mut disp = FeedbackDispatcher::new(RecordingSink::default(), FeedbackPolicy::both_enabled());
        for _strip in 0..8 {
            disp.with_render_strip(|d| {
                assert!(!d.trigger(FeedbackKind::Confirm, 10));
            });
        }
        let stats = disp.stats();
        assert_eq!(stats.total_emitted(), 0);
        assert_eq!(stats.suppressed_in_render, 8);
    }

    #[test]
    fn counts_long_press_cancel_and_burst_events() {
        let mut disp = FeedbackDispatcher::new(RecordingSink::default(), FeedbackPolicy::both_enabled());
        // Confirmed click
        assert!(disp.trigger(FeedbackKind::Confirm, 0));
        // Long press
        assert!(disp.trigger(FeedbackKind::LongPress, 500));
        // Cancelled / invalid
        assert!(disp.trigger(FeedbackKind::Invalid, 700));
        // Burst of 3 confirmations
        assert!(disp.trigger(FeedbackKind::Confirm, 900));
        assert!(disp.trigger(FeedbackKind::Confirm, 920));
        assert!(disp.trigger(FeedbackKind::Confirm, 940));

        let stats = disp.stats();
        assert_eq!(stats.confirm_count, 4);
        assert_eq!(stats.long_press_count, 1);
        assert_eq!(stats.invalid_count, 1);
        assert_eq!(stats.total_emitted(), 6);
        assert_eq!(MAX_INPUT_WAIT_MS, 0);
    }

    #[test]
    fn disabled_channels_and_null_sink_do_not_block() {
        let mut disp = FeedbackDispatcher::new(NullFeedback, FeedbackPolicy::disabled());
        assert!(!disp.trigger(FeedbackKind::Confirm, 100));
        disp.tick(100);
        assert_eq!(disp.stats().total_emitted(), 0);
    }

    #[test]
    fn non_blocking_pulse_turns_off_after_deadline() {
        let mut disp = FeedbackDispatcher::new(RecordingSink::default(), FeedbackPolicy::new(true, true));
        assert!(disp.trigger(FeedbackKind::Confirm, 100));
        assert!(disp.sink().haptic_on);
        assert!(disp.sink().audio_on);

        disp.tick(114);
        assert!(disp.sink().haptic_on);
        assert!(disp.sink().audio_on);

        disp.tick(115);
        assert!(!disp.sink().haptic_on);
        assert!(disp.sink().audio_on);

        disp.tick(120);
        assert!(!disp.sink().haptic_on);
        assert!(!disp.sink().audio_on);
    }
}
