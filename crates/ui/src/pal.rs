//! Platform Abstraction Layer (`Pal`) traits and single-threaded input state machine.
//!
//! Core UI and rendering logic depends only on [`Pal`], [`Clock`], [`InputSource`], and
//! [`DisplaySink`](crate::DisplaySink) / [`MonoPageSink`](crate::MonoPageSink), keeping
//! application and widget code completely free of platform `#[cfg]` attributes.

use core::fmt;

use crate::IRect;
use crate::ui::Input;

/// Monotonic millisecond clock (`u32` wraps every ~49.7 days; use [`elapsed_ms`] for deltas).
pub trait Clock {
    /// Current monotonic timestamp in milliseconds.
    fn now_ms(&self) -> u32;
}

/// Computes wrap-safe elapsed milliseconds between `now` and an earlier timestamp `since`.
#[inline]
pub const fn elapsed_ms(now: u32, since: u32) -> u32 {
    now.wrapping_sub(since)
}

/// Decoupled voice intent recognized by an on-device ASR/keyword-spotting source.
///
/// Independent of any specific microphone, codec, or NPU SDK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum VoiceIntent {
    /// Wake-word detected (e.g. assistant activation).
    Wake,
    /// Voice confirmation ("yes", "confirm", "ok").
    Confirm,
    /// Voice cancellation / back / dismiss ("no", "cancel").
    Cancel,
    /// Move focus to the next interactive widget by voice.
    NavigateNext,
    /// Move focus to the previous interactive widget by voice.
    NavigatePrev,
    /// Relative value adjustment by voice (e.g. volume/brightness delta).
    Adjust(i32),
    /// Application-defined semantic command ID.
    Command(u16),
}

/// Cardinal direction for sensor-agnostic swipe or tilt gestures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum GestureDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Sensor-agnostic gesture event (touch, radar, ToF, IMU, or vision NPU).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum GestureKind {
    Tap,
    DoubleTap,
    LongPress,
    Swipe(GestureDirection),
    Shake,
    Tilt(GestureDirection),
    /// Application-defined gesture ID.
    Custom(u16),
}

/// Lifecycle state of an on-device AI agent observable by the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum AgentState {
    #[default]
    Idle,
    Listening,
    Thinking,
    Speaking,
}

/// Semantic context or suggestion emitted by an on-device agent runtime.
///
/// Decoupled from any specific inference engine or transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum AgentContext {
    /// Agent transitioned to a new interaction state.
    StateChanged(AgentState),
    /// Agent directs UI focus to a specific focusable widget index.
    FocusTarget(usize),
    /// Agent suggests an application-defined action ID for user confirmation.
    SuggestAction(u16),
    /// Agent signals a scene/context tag change (e.g. workout, sleep, alert).
    ContextTag(u16),
}

/// Hardware or host input event polled in a single-threaded main loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PalEvent {
    /// Pointer / touch moved to physical pixel `(x, y)`.
    PointerMove { x: i32, y: i32 },
    /// Pointer / touch pressed at physical pixel `(x, y)`.
    PointerDown { x: i32, y: i32 },
    /// Pointer / touch released at physical pixel `(x, y)`.
    PointerUp { x: i32, y: i32 },
    /// Move focus to the next interactive widget (Tab / Down / Encoder CW).
    FocusNext,
    /// Move focus to the previous interactive widget (Shift+Tab / Up / Encoder CCW).
    FocusPrev,
    /// Incremental value adjustment (Left/Right arrow or rotary encoder step).
    Adjust(i32),
    /// Activate focused widget (Enter / Space / GPIO confirm button).
    Confirm,
    /// Host window expose/resize or panel wake requiring a full screen refresh.
    RedrawRequested,
    /// Host requested clean shutdown (window close / Escape).
    Quit,
    /// Decoupled voice intent with confidence percentage (`0..=100`).
    VoiceIntent { intent: VoiceIntent, confidence: u8 },
    /// Sensor-agnostic gesture event.
    Gesture(GestureKind),
    /// On-device agent semantic context or state update.
    AgentContext(AgentContext),
}

/// Non-blocking event source polled once per frame in a single-threaded loop.
pub trait InputSource {
    type Error;

    /// Pops the next queued input event, or `Ok(None)` when no more events are pending.
    fn poll_event(&mut self) -> Result<Option<PalEvent>, Self::Error>;
}

/// Platform policy governing text/caret cursor blinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum CursorBlinkPolicy {
    /// Cursor blinking is disabled; no periodic redraws are scheduled.
    Disabled,
    /// Full blink cycle in milliseconds (`on` for the first half, `off` for the second half).
    /// A `period_ms` of `0` is treated as disabled.
    Periodic { period_ms: u32 },
}

impl CursorBlinkPolicy {
    /// Returns `true` when periodic cursor blinking is active.
    #[inline]
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Periodic { period_ms } if period_ms > 0)
    }

    /// Returns the active full blink cycle in milliseconds, or `None` when disabled.
    #[inline]
    pub const fn period_ms(self) -> Option<u32> {
        match self {
            Self::Periodic { period_ms } if period_ms > 0 => Some(period_ms),
            _ => None,
        }
    }

    /// Returns whether the cursor should be drawn at `elapsed_ms` since focus/edit.
    ///
    /// Unfocused cursors are always hidden; when blinking is disabled, focused cursors stay visible.
    #[inline]
    pub const fn cursor_visible(self, focused: bool, elapsed_ms: u32) -> bool {
        if !focused {
            return false;
        }
        match self {
            Self::Periodic { period_ms } if period_ms > 0 => {
                let half = if period_ms / 2 > 0 {
                    period_ms / 2
                } else {
                    1
                };
                (elapsed_ms % period_ms) < half
            }
            _ => true,
        }
    }

    /// Milliseconds until the next cursor blink transition, or `None` if no periodic redraw is needed.
    ///
    /// Returns `None` when unfocused or when blinking is disabled.
    #[inline]
    pub const fn next_blink_delay_ms(self, focused: bool, elapsed_ms: u32) -> Option<u32> {
        if !focused {
            return None;
        }
        match self {
            Self::Periodic { period_ms } if period_ms > 0 => {
                let half = if period_ms / 2 > 0 {
                    period_ms / 2
                } else {
                    1
                };
                let phase = elapsed_ms % period_ms;
                if phase < half {
                    Some(half - phase)
                } else {
                    Some(period_ms - phase)
                }
            }
            _ => None,
        }
    }
}

/// Platform-injected interaction timing policy (double-click interval & cursor blink period).
///
/// Widgets and input trackers consume this policy instead of hard-coding timing constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct InteractionTiming {
    /// Maximum elapsed milliseconds between two clicks to be classified as a double-click.
    /// Comparisons are inclusive (`elapsed_ms <= double_click_interval_ms`).
    pub double_click_interval_ms: u32,
    /// Cursor blink policy (periodic or disabled).
    pub cursor_blink: CursorBlinkPolicy,
}

impl InteractionTiming {
    /// Default interaction timing: 500 ms double-click, 1000 ms blink cycle.
    pub const DEFAULT: Self = Self {
        double_click_interval_ms: 500,
        cursor_blink: CursorBlinkPolicy::Periodic { period_ms: 1000 },
    };

    /// Returns a copy with cursor blinking disabled.
    #[inline]
    pub const fn with_blink_disabled(mut self) -> Self {
        self.cursor_blink = CursorBlinkPolicy::Disabled;
        self
    }

    /// Returns a copy with the specified double-click interval in milliseconds.
    #[inline]
    pub const fn with_double_click_interval_ms(mut self, interval_ms: u32) -> Self {
        self.double_click_interval_ms = interval_ms;
        self
    }

    /// Returns a copy with the specified cursor blink period in milliseconds (`0` disables blinking).
    #[inline]
    pub const fn with_cursor_blink_period_ms(mut self, period_ms: u32) -> Self {
        self.cursor_blink = if period_ms == 0 {
            CursorBlinkPolicy::Disabled
        } else {
            CursorBlinkPolicy::Periodic { period_ms }
        };
        self
    }
}

impl Default for InteractionTiming {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Deterministic double-click classifier driven by platform [`InteractionTiming`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DoubleClickDetector {
    last_click_ms: Option<u32>,
}

impl DoubleClickDetector {
    /// Creates a new detector with no prior click recorded.
    #[inline]
    pub const fn new() -> Self {
        Self {
            last_click_ms: None,
        }
    }

    /// Resets any pending first click.
    #[inline]
    pub fn reset(&mut self) {
        self.last_click_ms = None;
    }

    /// Records a click at `now_ms` and returns `true` if it completes a double-click
    /// (`elapsed_ms(now_ms, prev) <= timing.double_click_interval_ms`).
    ///
    /// When a double-click fires, the pending first click is cleared so a third rapid click
    /// starts a fresh sequence.
    #[inline]
    pub fn record_click(&mut self, now_ms: u32, timing: InteractionTiming) -> bool {
        if let Some(prev) = self.last_click_ms
            && elapsed_ms(now_ms, prev) <= timing.double_click_interval_ms
        {
            self.last_click_ms = None;
            return true;
        }
        self.last_click_ms = Some(now_ms);
        false
    }
}

/// Unified Platform Abstraction Layer binding display sink, non-blocking input, and timer.
pub trait Pal {
    /// Concrete display sink (`DisplaySink<P>` or `MonoPageSink`).
    type Display;
    /// Platform input polling error type.
    type InputError;

    /// Physical pixel bounds of the display (`0..width × 0..height`).
    fn screen_bounds(&self) -> IRect;

    /// Mutable access to the underlying display sink for `render_strips` / `render_mono_pages`.
    fn display(&mut self) -> &mut Self::Display;

    /// Monotonic millisecond timestamp (SysTick on MCU, `Instant` on OS/Linux).
    fn now_ms(&self) -> u32;

    /// Polls the next pending hardware or window event without blocking.
    fn poll_event(&mut self) -> Result<Option<PalEvent>, Self::InputError>;

    /// Platform-injected interaction timing policy (double-click interval & cursor blink).
    fn interaction_timing(&self) -> InteractionTiming {
        InteractionTiming::DEFAULT
    }
}

/// Custom `#![no_std]` error enum unifying display and input failures without requiring `std`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PalError<D, I> {
    Display(D),
    Input(I),
}

impl<D: fmt::Display, I: fmt::Display> fmt::Display for PalError<D, I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Display(e) => write!(f, "display error: {e}"),
            Self::Input(e) => write!(f, "input error: {e}"),
        }
    }
}

impl<D, I> core::error::Error for PalError<D, I>
where
    D: fmt::Debug + fmt::Display,
    I: fmt::Debug + fmt::Display,
{
}

/// Per-frame aggregated input snapshot produced by [`InputTracker::poll_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FrameInput {
    /// Immediate-mode widget input snapshot for [`Ui::new`](crate::Ui::new).
    pub ui: Input,
    /// Currently focused widget index.
    pub focus_index: usize,
    /// Accumulated `PalEvent::Adjust` / `VoiceIntent::Adjust` delta during this frame.
    pub adjust_delta: i32,
    /// True if any pointer, focus, confirm, adjust, or semantic state changed this frame.
    pub interacted: bool,
    /// True if the host requested a full screen redraw (expose/wake).
    pub redraw_requested: bool,
    /// True if the host requested application exit.
    pub quit_requested: bool,
    /// Latest voice intent received during this frame, if any.
    pub voice_intent: Option<VoiceIntent>,
    /// Confidence (`0..=100`) associated with `voice_intent`, or `0` when none.
    pub voice_confidence: u8,
    /// Latest sensor-agnostic gesture received during this frame, if any.
    pub gesture: Option<GestureKind>,
    /// Latest on-device agent context event received during this frame, if any.
    pub agent_context: Option<AgentContext>,
    /// Current persistent on-device agent lifecycle state tracked across frames.
    pub agent_state: AgentState,
}

/// Zero-allocation stateful tracker converting discrete [`PalEvent`]s into per-frame [`FrameInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InputTracker {
    pointer: Option<(i32, i32)>,
    pointer_down: bool,
    focus_index: usize,
    focusable_count: usize,
    agent_state: AgentState,
}

impl InputTracker {
    /// Creates a new tracker with focus on widget `0`.
    pub const fn new() -> Self {
        Self {
            pointer: None,
            pointer_down: false,
            focus_index: 0,
            focusable_count: 0,
            agent_state: AgentState::Idle,
        }
    }

    /// Current focused widget index.
    #[inline]
    pub const fn focus_index(&self) -> usize {
        self.focus_index
    }

    /// Current persistent on-device agent lifecycle state.
    #[inline]
    pub const fn agent_state(&self) -> AgentState {
        self.agent_state
    }

    /// Updates the known number of focusable widgets from the last rendered [`Ui::focusable_count`](crate::Ui::focusable_count),
    /// clamping/wrapping `focus_index` when needed.
    #[inline]
    pub fn sync_focusable_count(&mut self, count: usize) {
        self.focusable_count = count;
        if count > 0 && self.focus_index >= count {
            self.focus_index %= count;
        }
    }

    #[inline]
    fn step_focus_next(&mut self) {
        if self.focusable_count > 0 {
            self.focus_index = (self.focus_index + 1) % self.focusable_count;
        } else {
            self.focus_index = self.focus_index.saturating_add(1);
        }
    }

    #[inline]
    fn step_focus_prev(&mut self) {
        if self.focusable_count > 0 {
            self.focus_index = (self.focus_index + self.focusable_count - 1) % self.focusable_count;
        } else {
            self.focus_index = self.focus_index.saturating_sub(1);
        }
    }

    /// Drains all pending [`PalEvent`]s from `pal` and returns the aggregated [`FrameInput`].
    pub fn poll_frame<P: Pal>(&mut self, pal: &mut P) -> Result<FrameInput, P::InputError> {
        let mut out = FrameInput {
            ui: Input {
                pointer: self.pointer,
                pointer_down: self.pointer_down,
                pointer_clicked: false,
                confirm: false,
            },
            focus_index: self.focus_index,
            adjust_delta: 0,
            interacted: false,
            redraw_requested: false,
            quit_requested: false,
            voice_intent: None,
            voice_confidence: 0,
            gesture: None,
            agent_context: None,
            agent_state: self.agent_state,
        };

        while let Some(ev) = pal.poll_event()? {
            self.apply_event(ev, &mut out);
        }

        out.ui.pointer = self.pointer;
        out.ui.pointer_down = self.pointer_down;
        out.focus_index = self.focus_index;
        out.agent_state = self.agent_state;
        Ok(out)
    }

    /// Applies a single [`PalEvent`] into `out` (useful when feeding events manually in tests or ISRs).
    pub fn apply_event(&mut self, ev: PalEvent, out: &mut FrameInput) {
        match ev {
            PalEvent::PointerMove { x, y } => {
                if self.pointer != Some((x, y)) {
                    self.pointer = Some((x, y));
                    out.interacted = true;
                }
            }
            PalEvent::PointerDown { x, y } => {
                self.pointer = Some((x, y));
                if !self.pointer_down {
                    self.pointer_down = true;
                    out.interacted = true;
                }
            }
            PalEvent::PointerUp { x, y } => {
                self.pointer = Some((x, y));
                if self.pointer_down {
                    self.pointer_down = false;
                    out.ui.pointer_clicked = true;
                }
                out.interacted = true;
            }
            PalEvent::FocusNext => {
                self.step_focus_next();
                out.interacted = true;
            }
            PalEvent::FocusPrev => {
                self.step_focus_prev();
                out.interacted = true;
            }
            PalEvent::Adjust(delta) => {
                if delta != 0 {
                    out.adjust_delta = out.adjust_delta.saturating_add(delta);
                    out.interacted = true;
                }
            }
            PalEvent::Confirm => {
                out.ui.confirm = true;
                out.interacted = true;
            }
            PalEvent::RedrawRequested => {
                out.redraw_requested = true;
            }
            PalEvent::Quit => {
                out.quit_requested = true;
            }
            PalEvent::VoiceIntent { intent, confidence } => {
                out.voice_intent = Some(intent);
                out.voice_confidence = confidence.min(100);
                out.interacted = true;
                match intent {
                    VoiceIntent::Confirm => out.ui.confirm = true,
                    VoiceIntent::NavigateNext => self.step_focus_next(),
                    VoiceIntent::NavigatePrev => self.step_focus_prev(),
                    VoiceIntent::Adjust(delta) => {
                        if delta != 0 {
                            out.adjust_delta = out.adjust_delta.saturating_add(delta);
                        }
                    }
                    VoiceIntent::Wake | VoiceIntent::Cancel | VoiceIntent::Command(_) => {}
                }
            }
            PalEvent::Gesture(kind) => {
                out.gesture = Some(kind);
                out.interacted = true;
            }
            PalEvent::AgentContext(ctx) => {
                out.agent_context = Some(ctx);
                out.interacted = true;
                match ctx {
                    AgentContext::StateChanged(state) => {
                        self.agent_state = state;
                    }
                    AgentContext::FocusTarget(idx) => {
                        self.focus_index = if self.focusable_count > 0 {
                            idx % self.focusable_count
                        } else {
                            idx
                        };
                    }
                    AgentContext::SuggestAction(_) | AgentContext::ContextTag(_) => {}
                }
            }
        }
        out.ui.pointer = self.pointer;
        out.ui.pointer_down = self.pointer_down;
        out.focus_index = self.focus_index;
        out.agent_state = self.agent_state;
    }
}

/// Generic `#![no_std]` composite PAL assembling any display sink, [`InputSource`], and [`Clock`].
///
/// Ideal for bare-metal targets (`STM32`, `ESP32-C3`, `CH32`) where display, GPIO input, and
/// `SysTick` / `mtime` clock come from separate board peripherals.
pub struct EmbeddedPal<D, I, C> {
    bounds: IRect,
    display: D,
    input: I,
    clock: C,
}

impl<D, I, C> EmbeddedPal<D, I, C> {
    /// Wraps `display`, `input`, and `clock` into a unified [`Pal`] covering `bounds`.
    pub const fn new(bounds: IRect, display: D, input: I, clock: C) -> Self {
        Self {
            bounds,
            display,
            input,
            clock,
        }
    }

    /// Borrows the underlying display, input source, and clock.
    #[inline]
    pub const fn parts(&self) -> (&D, &I, &C) {
        (&self.display, &self.input, &self.clock)
    }

    /// Mutably borrows the underlying display, input source, and clock.
    #[inline]
    pub fn parts_mut(&mut self) -> (&mut D, &mut I, &mut C) {
        (&mut self.display, &mut self.input, &mut self.clock)
    }

    /// Consumes the PAL and returns `(display, input, clock)`.
    #[inline]
    pub fn into_parts(self) -> (D, I, C) {
        (self.display, self.input, self.clock)
    }
}

impl<D, I, C> Pal for EmbeddedPal<D, I, C>
where
    I: InputSource,
    C: Clock,
{
    type Display = D;
    type InputError = I::Error;

    #[inline]
    fn screen_bounds(&self) -> IRect {
        self.bounds
    }

    #[inline]
    fn display(&mut self) -> &mut Self::Display {
        &mut self.display
    }

    #[inline]
    fn now_ms(&self) -> u32 {
        self.clock.now_ms()
    }

    #[inline]
    fn poll_event(&mut self) -> Result<Option<PalEvent>, Self::InputError> {
        self.input.poll_event()
    }
}

/// Lock-free `AtomicU32` millisecond clock driven by a bare-metal `SysTick` or timer ISR.
#[cfg(target_has_atomic = "32")]
pub struct AtomicClock {
    ms: core::sync::atomic::AtomicU32,
}

#[cfg(target_has_atomic = "32")]
impl Default for AtomicClock {
    fn default() -> Self {
        Self::new(0)
    }
}

#[cfg(target_has_atomic = "32")]
impl AtomicClock {
    /// Creates an atomic millisecond counter initialized to `initial_ms`.
    pub const fn new(initial_ms: u32) -> Self {
        Self {
            ms: core::sync::atomic::AtomicU32::new(initial_ms),
        }
    }

    /// Advances the clock by `delta_ms` (safe to call from a timer/SysTick interrupt handler).
    #[inline]
    pub fn tick(&self, delta_ms: u32) {
        self.ms
            .fetch_add(delta_ms, core::sync::atomic::Ordering::Relaxed);
    }

    /// Sets the current millisecond timestamp directly.
    #[inline]
    pub fn set(&self, now_ms: u32) {
        self.ms.store(now_ms, core::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(target_has_atomic = "32")]
impl Clock for AtomicClock {
    #[inline]
    fn now_ms(&self) -> u32 {
        self.ms.load(core::sync::atomic::Ordering::Relaxed)
    }
}

impl<C: Clock + ?Sized> Clock for &C {
    #[inline]
    fn now_ms(&self) -> u32 {
        (**self).now_ms()
    }
}

/// No-op input source for display-only firmware or headless benchmarks.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullInput;

impl InputSource for NullInput {
    type Error = core::convert::Infallible;

    #[inline]
    fn poll_event(&mut self) -> Result<Option<PalEvent>, Self::Error> {
        Ok(None)
    }
}

/// Zero-allocation [`InputSource`] multiplexer combining two decoupled input sources
/// (e.g. physical GPIO keypad + voice/NPU semantic event source).
///
/// Polls `primary` first; when empty, polls `secondary`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MergedInput<A, B> {
    primary: A,
    secondary: B,
}

impl<A, B> MergedInput<A, B> {
    /// Creates a composite input source polling `primary` before `secondary`.
    pub const fn new(primary: A, secondary: B) -> Self {
        Self { primary, secondary }
    }

    /// Borrows `(primary, secondary)`.
    #[inline]
    pub const fn parts(&self) -> (&A, &B) {
        (&self.primary, &self.secondary)
    }

    /// Mutably borrows `(primary, secondary)`.
    #[inline]
    pub fn parts_mut(&mut self) -> (&mut A, &mut B) {
        (&mut self.primary, &mut self.secondary)
    }

    /// Consumes the multiplexer and returns `(primary, secondary)`.
    #[inline]
    pub fn into_parts(self) -> (A, B) {
        (self.primary, self.secondary)
    }
}

impl<A, B> InputSource for MergedInput<A, B>
where
    A: InputSource,
    B: InputSource<Error = A::Error>,
{
    type Error = A::Error;

    #[inline]
    fn poll_event(&mut self) -> Result<Option<PalEvent>, Self::Error> {
        if let Some(ev) = self.primary.poll_event()? {
            return Ok(Some(ev));
        }
        self.secondary.poll_event()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_click_before_at_and_after_threshold() {
        let timing = InteractionTiming::DEFAULT.with_double_click_interval_ms(300);

        // Before threshold (299 ms)
        let mut d = DoubleClickDetector::new();
        assert!(!d.record_click(1_000, timing));
        assert!(d.record_click(1_299, timing));
        // Third click starts a fresh sequence
        assert!(!d.record_click(1_350, timing));

        // Exactly at threshold (300 ms)
        let mut d = DoubleClickDetector::new();
        assert!(!d.record_click(1_000, timing));
        assert!(d.record_click(1_300, timing));

        // After threshold (301 ms)
        let mut d = DoubleClickDetector::new();
        assert!(!d.record_click(1_000, timing));
        assert!(!d.record_click(1_301, timing));
        // Subsequent click within 300 ms of the second click still triggers
        assert!(d.record_click(1_601, timing));

        // Wrap-around across u32::MAX
        let mut d = DoubleClickDetector::new();
        let start = u32::MAX - 100;
        assert!(!d.record_click(start, timing));
        assert!(d.record_click(start.wrapping_add(300), timing));
    }

    #[test]
    fn cursor_blink_unfocused_or_disabled_schedules_no_redraw() {
        let periodic = CursorBlinkPolicy::Periodic { period_ms: 1000 };
        assert!(periodic.is_enabled());
        assert_eq!(periodic.period_ms(), Some(1000));
        assert!(periodic.cursor_visible(true, 0));
        assert!(periodic.cursor_visible(true, 499));
        assert!(!periodic.cursor_visible(true, 500));
        assert!(!periodic.cursor_visible(true, 999));
        assert_eq!(periodic.next_blink_delay_ms(true, 0), Some(500));
        assert_eq!(periodic.next_blink_delay_ms(true, 200), Some(300));
        assert_eq!(periodic.next_blink_delay_ms(true, 500), Some(500));
        assert_eq!(periodic.next_blink_delay_ms(true, 750), Some(250));

        // Unfocused: hidden and no periodic redraw
        assert!(!periodic.cursor_visible(false, 0));
        assert_eq!(periodic.next_blink_delay_ms(false, 0), None);
        assert_eq!(periodic.next_blink_delay_ms(false, 500), None);

        // Disabled (explicit or period_ms == 0): visible when focused, no periodic redraw
        for disabled in [
            CursorBlinkPolicy::Disabled,
            CursorBlinkPolicy::Periodic { period_ms: 0 },
        ] {
            assert!(!disabled.is_enabled());
            assert_eq!(disabled.period_ms(), None);
            assert!(disabled.cursor_visible(true, 0));
            assert!(disabled.cursor_visible(true, 750));
            assert!(!disabled.cursor_visible(false, 0));
            assert_eq!(disabled.next_blink_delay_ms(true, 0), None);
            assert_eq!(disabled.next_blink_delay_ms(false, 0), None);
        }

        let timing_disabled = InteractionTiming::DEFAULT.with_cursor_blink_period_ms(0);
        assert_eq!(timing_disabled.cursor_blink, CursorBlinkPolicy::Disabled);
    }
}
