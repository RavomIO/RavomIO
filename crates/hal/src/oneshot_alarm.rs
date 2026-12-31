//! `#![no_std]`, zero-heap, chip-agnostic runtime helpers for anti-jank 60 FPS embedded UIs.
//!
//! These state machines isolate the three most common non-rendering frame-drop causes on MCUs
//! (observed on ESP32-C3 hardware during CATCAT optimization):
//! 1. [`DeferredPersist`]: debounced dirty-flag persistence that keeps synchronous Flash/NVS
//!    erases (30–80 ms XIP stalls) out of input callbacks and active animations, while still
//!    flushing reliably before sleep.
//! 2. [`PwmFadeState`]: non-blocking hardware PWM / backlight fade tracker with mid-flight
//!    retargeting, eliminating `while is_duty_fade_running() {}` spin-waits (80–200 ms stalls)
//!    with pure integer interpolation (zero `f32`, zero visual jump).
//! 3. [`FramePacer`]: active vs. idle dual-cadence loop scheduler that yields at a fine active
//!    cadence (e.g. 1 ms) during animations so BLE/USB/interrupts never starve, and transitions
//!    to long idle sleep (or deep-sleep handoff with zero SPI traffic) once settled.
//! 4. [`OneShotAlarm`] & [`AlarmState`]: optional reprogrammable one-shot hardware alarm
//!    interface with generation-guarded cancellation and ISR timestamp recording.
//!
//! All timestamps and durations use generic caller-chosen `u64` monotonic ticks (typically
//! microseconds or milliseconds), so every type works identically in both `embassy` async tasks
//! and bare-metal polling loops.

/// Debounced dirty-flag persistence state machine.
///
/// Instead of erasing/writing Flash synchronously inside a button or knob callback, call
/// [`Self::mark_dirty`] on each state change and poll [`Self::should_flush`] in the main loop.
/// A flush is permitted only once all animations and active user inputs have settled and at least
/// `idle_delay_ticks` have elapsed since the most recent edit.
///
/// Before entering low-power sleep, check [`Self::should_flush_before_sleep`] to guarantee no
/// pending edits are lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DeferredPersist {
    dirty: bool,
    dirty_since: Option<u64>,
    idle_delay_ticks: u64,
}

impl DeferredPersist {
    /// Creates a clean persistence tracker with the given debounce delay in monotonic ticks
    /// (for example `1_500_000` for a 1.5 s delay when using microsecond ticks).
    #[inline]
    pub const fn new(idle_delay_ticks: u64) -> Self {
        Self {
            dirty: false,
            dirty_since: None,
            idle_delay_ticks,
        }
    }

    /// Configured idle debounce delay in ticks.
    #[inline]
    pub const fn idle_delay_ticks(&self) -> u64 {
        self.idle_delay_ticks
    }

    /// Updates the idle debounce delay in ticks without clearing dirty state.
    #[inline]
    pub fn set_idle_delay_ticks(&mut self, idle_delay_ticks: u64) {
        self.idle_delay_ticks = idle_delay_ticks;
    }

    /// Returns `true` if there are unflushed modifications.
    #[inline]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Monotonic tick timestamp of the latest [`Self::mark_dirty`] call, if dirty.
    #[inline]
    pub const fn dirty_since(&self) -> Option<u64> {
        self.dirty_since
    }

    /// Marks persisted state as dirty and resets the debounce timestamp to `now`.
    #[inline]
    pub fn mark_dirty(&mut self, now: u64) {
        self.dirty = true;
        self.dirty_since = Some(now);
    }

    /// Returns `true` only when:
    /// - state is dirty,
    /// - no UI animation is running (`!animating`),
    /// - no user input is actively held or repeating (`!input_active`), and
    /// - `now.saturating_sub(dirty_since) >= idle_delay_ticks`.
    #[inline]
    pub fn should_flush(&self, now: u64, animating: bool, input_active: bool) -> bool {
        if !self.dirty || animating || input_active {
            return false;
        }
        match self.dirty_since {
            Some(since) => now.saturating_sub(since) >= self.idle_delay_ticks,
            None => false,
        }
    }

    /// Returns ticks remaining until the debounce window expires, or `None` when clean.
    ///
    /// Returns `Some(0)` once the debounce interval has elapsed (even if flushing is currently
    /// deferred by `animating` or `input_active`). Intended to feed directly into
    /// [`FramePacer::next_wait_ticks`].
    #[inline]
    pub fn remaining_ticks(&self, now: u64) -> Option<u64> {
        if !self.dirty {
            return None;
        }
        let since = self.dirty_since?;
        let elapsed = now.saturating_sub(since);
        Some(self.idle_delay_ticks.saturating_sub(elapsed))
    }

    /// Returns `true` if pending edits must be flushed immediately before entering sleep,
    /// bypassing the normal idle debounce delay.
    #[inline]
    pub const fn should_flush_before_sleep(&self) -> bool {
        self.dirty
    }

    /// Clears the dirty flag and debounce timestamp after a successful Flash/NVS write.
    #[inline]
    pub fn mark_clean(&mut self) {
        self.dirty = false;
        self.dirty_since = None;
    }
}

/// Hardware or software PWM fade instruction returned by [`PwmFadeState::retarget`].
///
/// Feed `from_duty`, `to_duty`, and `duration_ticks` into a non-blocking hardware PWM fade API
/// (such as ESP32 LEDC `start_duty_fade`), or call [`PwmFadeState::sample`] periodically for a
/// software-stepped PWM fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PwmFadeCommand {
    /// Starting duty snapped from the live interpolated value at the retarget instant.
    pub from_duty: u16,
    /// Target duty to reach when the fade completes.
    pub to_duty: u16,
    /// Fade duration in monotonic ticks (`0` means apply `to_duty` immediately).
    pub duration_ticks: u64,
}

impl PwmFadeCommand {
    /// Returns `true` when the caller should apply [`Self::to_duty`] immediately (`set_duty`)
    /// rather than starting a timed hardware fade.
    #[inline]
    pub const fn is_instant(&self) -> bool {
        self.from_duty == self.to_duty || self.duration_ticks == 0
    }

    /// Returns `true` when `from_duty` already equals `to_duty`.
    #[inline]
    pub const fn is_noop(&self) -> bool {
        self.from_duty == self.to_duty
    }
}

/// Non-blocking PWM / backlight fade state machine with mid-flight retargeting.
///
/// Tracks the live interpolated duty using pure integer linear interpolation (zero `f32`,
/// zero heap, zero busy-wait). Calling [`Self::retarget`] while a prior fade is still in flight
/// snapshots the current interpolated duty and begins the new fade smoothly from that exact
/// point with zero visual jump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PwmFadeState {
    current_duty: u16,
    start_duty: u16,
    target_duty: u16,
    start_tick: u64,
    duration_ticks: u64,
    active: bool,
}

impl PwmFadeState {
    /// Creates a settled PWM fade tracker at `initial_duty`.
    #[inline]
    pub const fn new(initial_duty: u16) -> Self {
        Self {
            current_duty: initial_duty,
            start_duty: initial_duty,
            target_duty: initial_duty,
            start_tick: 0,
            duration_ticks: 0,
            active: false,
        }
    }

    /// Converts a logical brightness/duty level in `0..=max_duty` into an Active-LOW hardware
    /// duty (`max_duty` = OFF, `0` = full ON), clamping inputs above `max_duty`.
    #[inline]
    pub const fn invert_duty(duty: u16, max_duty: u16) -> u16 {
        let clamped = if duty > max_duty { max_duty } else { duty };
        max_duty - clamped
    }

    /// Last sampled or settled duty value.
    #[inline]
    pub const fn current_duty(&self) -> u16 {
        self.current_duty
    }

    /// Starting duty of the current (or most recent) fade segment.
    #[inline]
    pub const fn start_duty(&self) -> u16 {
        self.start_duty
    }

    /// Target duty of the current (or most recent) fade segment.
    #[inline]
    pub const fn target_duty(&self) -> u16 {
        self.target_duty
    }

    /// Start timestamp (in ticks) of the current fade segment.
    #[inline]
    pub const fn start_tick(&self) -> u64 {
        self.start_tick
    }

    /// Configured duration (in ticks) of the current fade segment.
    #[inline]
    pub const fn duration_ticks(&self) -> u64 {
        self.duration_ticks
    }

    /// Returns `true` if a fade is still in progress at timestamp `now`.
    #[inline]
    pub fn is_active(&self, now: u64) -> bool {
        self.active
            && self.duration_ticks > 0
            && self.start_duty != self.target_duty
            && now.saturating_sub(self.start_tick) < self.duration_ticks
    }

    /// Computes the interpolated duty at timestamp `now` without mutating internal state.
    #[inline]
    pub fn peek(&self, now: u64) -> u16 {
        if !self.active || self.duration_ticks == 0 || self.start_duty == self.target_duty {
            return self.target_duty;
        }
        let elapsed = now.saturating_sub(self.start_tick);
        if elapsed >= self.duration_ticks {
            return self.target_duty;
        }
        if self.target_duty >= self.start_duty {
            let span = (self.target_duty - self.start_duty) as u64;
            let delta = scale_linear_u16(span, elapsed, self.duration_ticks);
            self.start_duty + delta
        } else {
            let span = (self.start_duty - self.target_duty) as u64;
            let delta = scale_linear_u16(span, elapsed, self.duration_ticks);
            self.start_duty - delta
        }
    }

    /// Advances internal state to timestamp `now`, settling cleanly at `target_duty` once
    /// `duration_ticks` has elapsed, and returns the current duty.
    #[inline]
    pub fn sample(&mut self, now: u64) -> u16 {
        let duty = self.peek(now);
        if self.is_active(now) {
            self.current_duty = duty;
        } else {
            self.active = false;
            self.current_duty = self.target_duty;
        }
        self.current_duty
    }

    /// Immediately sets the duty to `duty` and cancels any active fade.
    #[inline]
    pub fn snap(&mut self, now: u64, duty: u16) {
        self.current_duty = duty;
        self.start_duty = duty;
        self.target_duty = duty;
        self.start_tick = now;
        self.duration_ticks = 0;
        self.active = false;
    }

    /// Retargets the fade smoothly from the current live duty at `now` toward `target_duty`
    /// over `duration_ticks`, returning a [`PwmFadeCommand`] for hardware or software actuation.
    ///
    /// If `duration_ticks == 0` or the current live duty already equals `target_duty`, the state
    /// settles immediately at `target_duty` and returns a command with `duration_ticks == 0`.
    pub fn retarget(
        &mut self,
        now: u64,
        target_duty: u16,
        duration_ticks: u64,
    ) -> PwmFadeCommand {
        let from_duty = self.sample(now);
        if from_duty == target_duty || duration_ticks == 0 {
            self.snap(now, target_duty);
            return PwmFadeCommand {
                from_duty,
                to_duty: target_duty,
                duration_ticks: 0,
            };
        }

        self.current_duty = from_duty;
        self.start_duty = from_duty;
        self.target_duty = target_duty;
        self.start_tick = now;
        self.duration_ticks = duration_ticks;
        self.active = true;

        PwmFadeCommand {
            from_duty,
            to_duty: target_duty,
            duration_ticks,
        }
    }
}

#[inline]
fn scale_linear_u16(span: u64, elapsed: u64, duration: u64) -> u16 {
    if let Some(prod) = span.checked_mul(elapsed) {
        (prod / duration) as u16
    } else {
        (((span as u128) * (elapsed as u128)) / (duration as u128)) as u16
    }
}

/// Operating cadence selected by [`FramePacer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum FrameMode {
    /// Active rendering / animation phase: short cooperative yield (e.g. 1 ms) so BLE, USB,
    /// and interrupt tasks never starve while keeping frame pacing jitter under 1 ms.
    Active,
    /// Settled UI with zero SPI traffic: longer sleep interval or deep-sleep handoff.
    Idle,
}

/// Active vs. idle dual-cadence frame and sleep scheduler.
///
/// Decouples high-responsiveness animation pacing from idle power-saving sleep so UI loops
/// neither burn power / spam SPI while idle nor drop frames / starve communication stacks during
/// active animations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FramePacer {
    active_yield_ticks: u64,
    idle_sleep_ticks: u64,
}

impl Default for FramePacer {
    #[inline]
    fn default() -> Self {
        Self::default_micros()
    }
}

impl FramePacer {
    /// Creates a dual-cadence pacer with explicit `active_yield_ticks` and `idle_sleep_ticks`.
    #[inline]
    pub const fn new(active_yield_ticks: u64, idle_sleep_ticks: u64) -> Self {
        Self {
            active_yield_ticks,
            idle_sleep_ticks,
        }
    }

    /// Preset for microsecond clocks: `1_000 µs` (1 ms) active yield, `16_000 µs` (16 ms) idle sleep.
    #[inline]
    pub const fn default_micros() -> Self {
        Self::new(1_000, 16_000)
    }

    /// Preset for millisecond clocks: `1 ms` active yield, `16 ms` idle sleep.
    #[inline]
    pub const fn default_millis() -> Self {
        Self::new(1, 16)
    }

    /// Configured active-phase yield duration in ticks.
    #[inline]
    pub const fn active_yield_ticks(&self) -> u64 {
        self.active_yield_ticks
    }

    /// Configured idle-phase sleep duration in ticks.
    #[inline]
    pub const fn idle_sleep_ticks(&self) -> u64 {
        self.idle_sleep_ticks
    }

    /// Selects [`FrameMode::Active`] while animating and [`FrameMode::Idle`] once settled.
    #[inline]
    pub const fn mode(&self, animating: bool) -> FrameMode {
        if animating {
            FrameMode::Active
        } else {
            FrameMode::Idle
        }
    }

    /// Computes how many ticks the main loop should yield or sleep before the next iteration.
    ///
    /// - When `animating` is `true`, always returns `active_yield_ticks` so animations stay smooth
    ///   while giving BLE/USB/background tasks deterministic CPU time.
    /// - When `animating` is `false`:
    ///   - If `pending_persist` is `Some(remaining)`, returns `idle_sleep_ticks.min(remaining)` so
    ///     an idle loop wakes on time for a debounced Flash write without oversleeping (and
    ///     returns `0` if `remaining == 0`).
    ///   - If `pending_persist` is `None`, returns `idle_sleep_ticks`.
    #[inline]
    pub const fn next_wait_ticks(&self, animating: bool, pending_persist: Option<u64>) -> u64 {
        if animating {
            return self.active_yield_ticks;
        }
        match pending_persist {
            Some(remaining) if remaining < self.idle_sleep_ticks => remaining,
            _ => self.idle_sleep_ticks,
        }
    }

    /// Returns both the selected [`FrameMode`] and the wait duration in ticks.
    #[inline]
    pub const fn schedule(&self, animating: bool, pending_persist: Option<u64>) -> (FrameMode, u64) {
        (
            self.mode(animating),
            self.next_wait_ticks(animating, pending_persist),
        )
    }

    /// Returns `true` when it is safe to hand off to deep sleep (no animations, no held inputs,
    /// and no dirty deferred persistence waiting to be flushed).
    #[inline]
    pub const fn can_deep_sleep(
        &self,
        animating: bool,
        input_active: bool,
        pending_persist: Option<u64>,
    ) -> bool {
        !animating && !input_active && pending_persist.is_none()
    }
}

/// Recorded one-shot alarm event produced by an ISR or expired-deadline poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct AlarmEvent {
    /// Generation token associated with the armed deadline.
    pub generation: u32,
    /// Monotonic tick timestamp recorded when the alarm fired.
    pub fired_at: u64,
    /// Target deadline that was armed for this generation.
    pub target: u64,
}

impl AlarmEvent {
    /// How many ticks after `target` the event was observed (`0` if on time or early).
    #[inline]
    pub const fn lateness(self) -> u64 {
        self.fired_at.saturating_sub(self.target)
    }
}

/// Optional hardware one-shot alarm interface for frame deadlines (e.g. ESP32-C3 GPTimer).
///
/// Interrupt handlers should only record the fire timestamp and wake the UI loop; UI work stays
/// outside interrupt context. Hardware without a reprogrammable timer can fall back to
/// [`FramePacer::next_wait_ticks`] or [`AlarmState::next_wait_ticks`].
pub trait OneShotAlarm {
    /// Error type returned by hardware timer operations.
    type Error;

    /// Programs the hardware alarm to fire once at monotonic tick `deadline`.
    fn arm(&mut self, deadline: u64) -> Result<(), Self::Error>;

    /// Cancels the currently armed alarm and masks any stale pending event.
    fn cancel(&mut self) -> Result<(), Self::Error>;

    /// Returns and clears the recorded fire timestamp if an active alarm fired.
    fn take_fired(&mut self) -> Option<u64>;
}

/// Generation-guarded one-shot deadline state machine.
///
/// - [`Self::arm_earlier`] replaces the active target only if the new deadline is strictly earlier.
/// - [`Self::replace`] unconditionally moves the deadline (earlier or later) and advances the
///   generation to mask stale interrupts from prior arms.
/// - [`Self::cancel`] clears the active target and advances the generation so already-pending
///   events from older generations are ignored.
/// - [`Self::on_isr`] only records the timestamp and wakes the UI loop; it performs no UI work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct AlarmState {
    armed_target: Option<u64>,
    generation: u32,
    pending: Option<AlarmEvent>,
}

impl AlarmState {
    /// Creates an unarmed alarm state at generation `0`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            armed_target: None,
            generation: 0,
            pending: None,
        }
    }

    /// Currently armed deadline, if any.
    #[inline]
    pub const fn armed_target(&self) -> Option<u64> {
        self.armed_target
    }

    /// Current generation token used to filter stale interrupt events.
    #[inline]
    pub const fn generation(&self) -> u32 {
        self.generation
    }

    /// Returns `true` if a deadline is currently armed.
    #[inline]
    pub const fn is_armed(&self) -> bool {
        self.armed_target.is_some()
    }

    /// Arms `target` if no deadline is armed or if `target` is strictly earlier than the current
    /// deadline. Returns `true` when the target was updated.
    #[inline]
    pub fn arm_earlier(&mut self, target: u64) -> bool {
        match self.armed_target {
            Some(current) if target >= current => false,
            _ => {
                self.replace(target);
                true
            }
        }
    }

    /// Unconditionally replaces the active deadline (earlier or later), clears any stale pending
    /// event, and returns the new generation token.
    #[inline]
    pub fn replace(&mut self, target: u64) -> u32 {
        self.generation = self.generation.wrapping_add(1);
        self.armed_target = Some(target);
        self.pending = None;
        self.generation
    }

    /// Cancels the active deadline, masks any pending stale event, and returns the new generation.
    #[inline]
    pub fn cancel(&mut self) -> u32 {
        self.generation = self.generation.wrapping_add(1);
        self.armed_target = None;
        self.pending = None;
        self.generation
    }

    /// Records a hardware interrupt firing at `fired_at` for `generation`.
    ///
    /// Stale or cancelled generations are dropped and return `false`. When accepted, the active
    /// one-shot target is cleared and the UI loop can retrieve the event via [`Self::poll`].
    #[inline]
    pub fn on_isr(&mut self, generation: u32, fired_at: u64) -> bool {
        let Some(target) = self.armed_target else {
            return false;
        };
        if generation != self.generation {
            return false;
        }
        self.armed_target = None;
        self.pending = Some(AlarmEvent {
            generation,
            fired_at,
            target,
        });
        true
    }

    /// Retrieves a pending ISR event or fires immediately if the armed deadline has already
    /// expired (`now >= target`).
    #[inline]
    pub fn poll(&mut self, now: u64) -> Option<AlarmEvent> {
        if let Some(ev) = self.pending.take()
            && ev.generation == self.generation
        {
            return Some(ev);
        }
        let target = self.armed_target?;
        if now >= target {
            self.armed_target = None;
            return Some(AlarmEvent {
                generation: self.generation,
                fired_at: now,
                target,
            });
        }
        None
    }

    /// Computes a capped sleep duration for hardware without a reprogrammable one-shot alarm.
    #[inline]
    pub const fn next_wait_ticks(&self, now: u64, fallback_wait_ticks: u64) -> u64 {
        match self.armed_target {
            Some(target) => {
                let remaining = target.saturating_sub(now);
                if remaining < fallback_wait_ticks {
                    remaining
                } else {
                    fallback_wait_ticks
                }
            }
            None => fallback_wait_ticks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_persist_debounce_and_reset_on_repeated_edits() {
        let mut persist = DeferredPersist::new(1_500_000);
        assert!(!persist.is_dirty());
        assert_eq!(persist.dirty_since(), None);
        assert_eq!(persist.remaining_ticks(0), None);
        assert!(!persist.should_flush(10_000_000, false, false));

        // First edit at t = 1_000_000 us.
        persist.mark_dirty(1_000_000);
        assert!(persist.is_dirty());
        assert_eq!(persist.dirty_since(), Some(1_000_000));
        assert_eq!(persist.remaining_ticks(2_000_000), Some(500_000));
        assert!(!persist.should_flush(2_499_999, false, false));

        // Second edit at t = 2_000_000 us resets the 1.5 s debounce window.
        persist.mark_dirty(2_000_000);
        assert_eq!(persist.dirty_since(), Some(2_000_000));
        assert!(!persist.should_flush(2_500_000, false, false));
        assert!(!persist.should_flush(3_499_999, false, false));
        assert_eq!(persist.remaining_ticks(3_499_999), Some(1));

        // Exact debounce boundary flushes when idle.
        assert_eq!(persist.remaining_ticks(3_500_000), Some(0));
        assert!(persist.should_flush(3_500_000, false, false));
    }

    #[test]
    fn deferred_persist_suppressed_by_animation_and_input() {
        let mut persist = DeferredPersist::new(1_500_000);
        persist.mark_dirty(100_000);

        // Even well past the 1.5 s deadline, active animation or held input blocks Flash erase.
        let t = 5_000_000;
        assert!(!persist.should_flush(t, true, false));
        assert!(!persist.should_flush(t, false, true));
        assert!(!persist.should_flush(t, true, true));

        // As soon as both settle, flush is immediately permitted without extra delay.
        assert!(persist.should_flush(t, false, false));
    }

    #[test]
    fn deferred_persist_pre_sleep_flush_and_mark_clean() {
        let mut persist = DeferredPersist::new(1_500_000);
        assert!(!persist.should_flush_before_sleep());

        persist.mark_dirty(500_000);
        // Before debounce expires, normal flush is false, but pre-sleep flush is true.
        assert!(!persist.should_flush(600_000, false, false));
        assert!(persist.should_flush_before_sleep());

        persist.mark_clean();
        assert!(!persist.is_dirty());
        assert_eq!(persist.dirty_since(), None);
        assert_eq!(persist.remaining_ticks(2_500_000), None);
        assert!(!persist.should_flush_before_sleep());
        assert!(!persist.should_flush(2_500_000, false, false));
    }

    #[test]
    fn deferred_persist_zero_delay_and_saturating_timestamps() {
        let mut instant = DeferredPersist::new(0);
        instant.mark_dirty(100);
        assert!(instant.should_flush(100, false, false));
        // Backward timestamp saturates to 0 elapsed, which still meets 0 delay.
        assert!(instant.should_flush(50, false, false));
        assert_eq!(instant.remaining_ticks(50), Some(0));

        // Non-zero delay with backward timestamp must NOT spuriously flush.
        let mut delayed = DeferredPersist::new(1_000);
        delayed.mark_dirty(u64::MAX - 500);
        assert!(!delayed.should_flush(0, false, false));
        assert_eq!(delayed.remaining_ticks(0), Some(1_000));
        assert!(!delayed.should_flush(u64::MAX, false, false));
        assert_eq!(delayed.remaining_ticks(u64::MAX), Some(500));

        delayed.set_idle_delay_ticks(500);
        assert_eq!(delayed.idle_delay_ticks(), 500);
        assert!(delayed.should_flush(u64::MAX, false, false));
    }

    #[test]
    fn pwm_fade_linear_interpolation_up_and_down_settles_cleanly() {
        let mut fade = PwmFadeState::new(0);
        assert_eq!(fade.current_duty(), 0);
        assert!(!fade.is_active(0));

        // Fade UP: 0 -> 100 over 100_000 us.
        let cmd = fade.retarget(1_000, 100, 100_000);
        assert_eq!(
            cmd,
            PwmFadeCommand {
                from_duty: 0,
                to_duty: 100,
                duration_ticks: 100_000,
            }
        );
        assert!(!cmd.is_instant());
        assert!(!cmd.is_noop());
        assert!(fade.is_active(1_000));
        assert_eq!(fade.sample(1_000), 0);
        assert_eq!(fade.sample(26_000), 25);
        assert_eq!(fade.sample(51_000), 50);
        assert_eq!(fade.sample(76_000), 75);
        assert!(fade.is_active(100_999));
        assert_eq!(fade.sample(101_000), 100);
        assert!(!fade.is_active(101_000));
        assert_eq!(fade.current_duty(), 100);

        // Fade DOWN: 100 -> 20 over 80_000 us.
        let down = fade.retarget(200_000, 20, 80_000);
        assert_eq!(
            down,
            PwmFadeCommand {
                from_duty: 100,
                to_duty: 20,
                duration_ticks: 80_000,
            }
        );
        assert_eq!(fade.sample(220_000), 80);
        assert_eq!(fade.sample(240_000), 60);
        assert_eq!(fade.sample(260_000), 40);
        assert_eq!(fade.sample(280_000), 20);
        assert!(!fade.is_active(280_000));
        assert_eq!(fade.sample(500_000), 20);
    }

    #[test]
    fn pwm_fade_mid_flight_retarget_has_zero_jump() {
        let mut fade = PwmFadeState::new(0);
        // Start wake fade: 0 -> 100 over 100_000 us.
        let _ = fade.retarget(0, 100, 100_000);

        // At t = 40_000 us (40% in), interrupt and retarget down to 10 over 60_000 us.
        let live_before = fade.peek(40_000);
        assert_eq!(live_before, 40);

        let cmd = fade.retarget(40_000, 10, 60_000);
        assert_eq!(
            cmd,
            PwmFadeCommand {
                from_duty: 40,
                to_duty: 10,
                duration_ticks: 60_000,
            }
        );
        // Zero jump at the retarget instant.
        assert_eq!(fade.sample(40_000), 40);
        // Halfway through the new fade (t = 70_000): 40 -> 10 midpoint = 25.
        assert_eq!(fade.sample(70_000), 25);

        // Interrupt a second time mid-flight at t = 70_000 back up to 85 over 120_000 us.
        let cmd2 = fade.retarget(70_000, 85, 120_000);
        assert_eq!(cmd2.from_duty, 25);
        assert_eq!(cmd2.to_duty, 85);
        assert_eq!(fade.sample(70_000), 25);
        assert_eq!(fade.sample(130_000), 55);
        assert_eq!(fade.sample(190_000), 85);
        assert!(!fade.is_active(190_000));
    }

    #[test]
    fn pwm_fade_zero_duration_and_same_target_snap() {
        let mut fade = PwmFadeState::new(15);

        // Zero-duration retarget snaps immediately.
        let cmd = fade.retarget(1_000, 85, 0);
        assert_eq!(
            cmd,
            PwmFadeCommand {
                from_duty: 15,
                to_duty: 85,
                duration_ticks: 0,
            }
        );
        assert!(cmd.is_instant());
        assert!(!cmd.is_noop());
        assert!(!fade.is_active(1_000));
        assert_eq!(fade.current_duty(), 85);
        assert_eq!(fade.sample(1_000), 85);

        // Retargeting to the exact current settled duty is an instant no-op.
        let noop = fade.retarget(2_000, 85, 100_000);
        assert!(noop.is_instant());
        assert!(noop.is_noop());
        assert_eq!(noop.duration_ticks, 0);
        assert!(!fade.is_active(2_000));

        // Mid-flight retarget to the exact current interpolated duty stops cleanly with zero jump.
        let _ = fade.retarget(10_000, 5, 80_000);
        assert_eq!(fade.peek(50_000), 45);
        let stop = fade.retarget(50_000, 45, 50_000);
        assert_eq!(
            stop,
            PwmFadeCommand {
                from_duty: 45,
                to_duty: 45,
                duration_ticks: 0,
            }
        );
        assert!(stop.is_instant());
        assert!(!fade.is_active(50_000));
        assert_eq!(fade.sample(90_000), 45);
    }

    #[test]
    fn pwm_fade_saturating_timestamps_and_large_duration_no_overflow() {
        let mut fade = PwmFadeState::new(0);
        // Huge duration where `span * elapsed` exceeds u64::MAX -> exercises u128 fallback.
        let big_dur = u64::MAX / 2;
        let _ = fade.retarget(100, u16::MAX, big_dur);
        // Backward timestamp saturates elapsed to 0 -> stays at start_duty.
        assert_eq!(fade.sample(50), 0);
        // Halfway through `big_dur` without overflow.
        let half = fade.sample(100 + big_dur / 2);
        assert!((32_766..=32_768).contains(&half), "unexpected half={half}");
        // Past duration settles cleanly at u16::MAX.
        assert_eq!(fade.sample(u64::MAX), u16::MAX);
        assert!(!fade.is_active(u64::MAX));
    }

    #[test]
    fn pwm_fade_invert_duty_for_active_low_backlight() {
        assert_eq!(PwmFadeState::invert_duty(0, 100), 100);
        assert_eq!(PwmFadeState::invert_duty(85, 100), 15);
        assert_eq!(PwmFadeState::invert_duty(100, 100), 0);
        assert_eq!(PwmFadeState::invert_duty(150, 100), 0);
        assert_eq!(PwmFadeState::invert_duty(0, 255), 255);
        assert_eq!(PwmFadeState::invert_duty(255, 255), 0);
    }

    #[test]
    fn frame_pacer_active_vs_idle_and_pending_persist_clamping() {
        let pacer = FramePacer::new(1_000, 16_000);
        assert_eq!(pacer, FramePacer::default());
        assert_eq!(pacer.active_yield_ticks(), 1_000);
        assert_eq!(pacer.idle_sleep_ticks(), 16_000);

        // Active animation always yields at the fine active cadence even if persist is overdue.
        assert_eq!(pacer.mode(true), FrameMode::Active);
        assert_eq!(pacer.next_wait_ticks(true, None), 1_000);
        assert_eq!(pacer.next_wait_ticks(true, Some(500)), 1_000);
        assert_eq!(pacer.next_wait_ticks(true, Some(0)), 1_000);
        assert_eq!(pacer.schedule(true, Some(0)), (FrameMode::Active, 1_000));

        // Idle with no pending persist sleeps for full idle_sleep_ticks.
        assert_eq!(pacer.mode(false), FrameMode::Idle);
        assert_eq!(pacer.next_wait_ticks(false, None), 16_000);

        // Idle with pending persist longer than idle_sleep_ticks keeps polling at idle cadence.
        assert_eq!(pacer.next_wait_ticks(false, Some(1_500_000)), 16_000);

        // Idle with pending persist shorter than idle_sleep_ticks clamps so flush fires on time.
        assert_eq!(pacer.next_wait_ticks(false, Some(4_500)), 4_500);
        assert_eq!(pacer.next_wait_ticks(false, Some(0)), 0);
        assert_eq!(pacer.schedule(false, Some(4_500)), (FrameMode::Idle, 4_500));

        let ms_pacer = FramePacer::default_millis();
        assert_eq!(ms_pacer.active_yield_ticks(), 1);
        assert_eq!(ms_pacer.idle_sleep_ticks(), 16);
    }

    #[test]
    fn frame_pacer_deep_sleep_handoff_gate() {
        let pacer = FramePacer::new(1_000, 50_000);
        assert!(pacer.can_deep_sleep(false, false, None));
        assert!(!pacer.can_deep_sleep(true, false, None));
        assert!(!pacer.can_deep_sleep(false, true, None));
        assert!(!pacer.can_deep_sleep(false, false, Some(100_000)));
        assert!(!pacer.can_deep_sleep(false, false, Some(0)));
    }

    #[test]
    fn integrated_runtime_loop_simulation() {
        let mut persist = DeferredPersist::new(1_500_000);
        let mut backlight = PwmFadeState::new(0);
        let pacer = FramePacer::new(1_000, 20_000);

        // 1. User wakes device and bumps brightness twice during fade-in.
        let cmd1 = backlight.retarget(0, 70, 140_000);
        assert_eq!(cmd1.from_duty, 0);
        persist.mark_dirty(0);

        // At t = 70_000 us, backlight is halfway (35) and user bumps again to 85.
        assert_eq!(
            pacer.schedule(backlight.is_active(70_000), persist.remaining_ticks(70_000)),
            (FrameMode::Active, 1_000)
        );
        let cmd2 = backlight.retarget(70_000, 85, 100_000);
        assert_eq!(cmd2.from_duty, 35);
        assert_eq!(cmd2.to_duty, 85);
        persist.mark_dirty(70_000);

        // 2. Backlight settles at t = 170_000 us; debounce is still pending until 1_570_000 us.
        assert_eq!(backlight.sample(170_000), 85);
        assert!(!backlight.is_active(170_000));
        assert!(!persist.should_flush(170_000, false, false));
        assert_eq!(
            pacer.schedule(false, persist.remaining_ticks(170_000)),
            (FrameMode::Idle, 20_000)
        );
        assert!(!pacer.can_deep_sleep(false, false, persist.remaining_ticks(170_000)));

        // 3. 5 ms before debounce expires (t = 1_565_000 us), pacer clamps wait to 5_000 us.
        assert_eq!(
            pacer.next_wait_ticks(false, persist.remaining_ticks(1_565_000)),
            5_000
        );

        // 4. At t = 1_570_000 us, debounced flush fires once and deep sleep becomes allowed.
        assert!(persist.should_flush(1_570_000, false, false));
        persist.mark_clean();
        assert!(pacer.can_deep_sleep(false, false, persist.remaining_ticks(1_570_000)));
        assert_eq!(
            pacer.schedule(false, persist.remaining_ticks(1_570_000)),
            (FrameMode::Idle, 20_000)
        );
    }

    #[test]
    fn oneshot_alarm_retarget_earlier_later_and_cancel_masking() {
        let mut alarm = AlarmState::new();
        assert!(!alarm.is_armed());
        assert_eq!(alarm.armed_target(), None);

        // Initial arm at t = 10_000.
        assert!(alarm.arm_earlier(10_000));
        let gen1 = alarm.generation();
        assert_eq!(alarm.armed_target(), Some(10_000));

        // Later request via arm_earlier keeps the earlier target and generation.
        assert!(!alarm.arm_earlier(15_000));
        assert_eq!(alarm.armed_target(), Some(10_000));
        assert_eq!(alarm.generation(), gen1);

        // Earlier request replaces the target and invalidates gen1.
        assert!(alarm.arm_earlier(6_000));
        let gen2 = alarm.generation();
        assert_ne!(gen2, gen1);
        assert_eq!(alarm.armed_target(), Some(6_000));
        assert!(!alarm.on_isr(gen1, 10_000));
        assert_eq!(alarm.armed_target(), Some(6_000));

        // Unconditional replace can move the deadline later and mask gen2.
        let gen3 = alarm.replace(20_000);
        assert_ne!(gen3, gen2);
        assert!(!alarm.on_isr(gen2, 6_000));
        assert_eq!(alarm.armed_target(), Some(20_000));

        // Cancel drops any pending event from gen3.
        assert!(alarm.on_isr(gen3, 20_005));
        let gen4 = alarm.cancel();
        assert_ne!(gen4, gen3);
        assert!(!alarm.is_armed());
        assert_eq!(alarm.poll(20_010), None);
        assert!(!alarm.on_isr(gen3, 20_005));
    }

    #[test]
    fn oneshot_alarm_expired_same_tick_race_and_counter_boundary() {
        let mut alarm = AlarmState::new();

        // Already-expired deadline fires immediately on poll with measured lateness.
        let gen1 = alarm.replace(1_000);
        let ev = alarm.poll(1_250).expect("expired deadline must fire");
        assert_eq!(ev.generation, gen1);
        assert_eq!(ev.target, 1_000);
        assert_eq!(ev.fired_at, 1_250);
        assert_eq!(ev.lateness(), 250);
        assert!(!alarm.is_armed());

        // Same-tick race: ISR fires at exact target tick before poll.
        let gen2 = alarm.replace(5_000);
        assert!(alarm.on_isr(gen2, 5_000));
        // Duplicate ISR for the same one-shot generation is ignored.
        assert!(!alarm.on_isr(gen2, 5_001));
        let ev2 = alarm.poll(5_000).expect("same-tick ISR event");
        assert_eq!(ev2.lateness(), 0);
        assert_eq!(alarm.poll(5_000), None);

        // Counter boundary at u64::MAX.
        let gen3 = alarm.replace(u64::MAX);
        assert_eq!(alarm.poll(u64::MAX - 1), None);
        let ev3 = alarm.poll(u64::MAX).expect("u64::MAX boundary must fire");
        assert_eq!(ev3.generation, gen3);
        assert_eq!(ev3.target, u64::MAX);
        assert_eq!(ev3.lateness(), 0);
    }

    #[test]
    fn oneshot_alarm_vs_fixed_polling_idle_wakes_and_lateness() {
        // Simulate 100_000 us window with only 3 sparse deadlines.
        let deadlines = [16_667u64, 52_300u64, 91_000u64];
        let period = 1_000u64; // 1 ms fixed polling fallback.
        let window_end = 100_000u64;

        // Fixed-period polling: wakes every 1 ms regardless of idle gaps.
        let mut poll_wakes = 0u32;
        let mut poll_max_lateness = 0u64;
        let mut next_idx = 0usize;
        let mut t = 0u64;
        while t <= window_end {
            poll_wakes += 1;
            if next_idx < deadlines.len() && t >= deadlines[next_idx] {
                let late = t.saturating_sub(deadlines[next_idx]);
                poll_max_lateness = poll_max_lateness.max(late);
                next_idx += 1;
            }
            t += period;
        }

        // One-shot alarm: wakes only once per deadline with zero polling lateness.
        let mut alarm = AlarmState::new();
        let mut oneshot_wakes = 0u32;
        let mut oneshot_max_lateness = 0u64;
        for &dl in &deadlines {
            let generation = alarm.replace(dl);
            assert!(alarm.on_isr(generation, dl));
            let ev = alarm.poll(dl).expect("alarm event");
            oneshot_wakes += 1;
            oneshot_max_lateness = oneshot_max_lateness.max(ev.lateness());
        }

        assert_eq!(oneshot_wakes, 3);
        assert_eq!(oneshot_max_lateness, 0);
        assert!(poll_wakes > oneshot_wakes * 20);
        assert!(poll_max_lateness > 0);

        // Fallback wait helper for hardware without OneShotAlarm caps at fallback interval.
        let _ = alarm.replace(10_000);
        assert_eq!(alarm.next_wait_ticks(1_000, 16_000), 9_000);
        assert_eq!(alarm.next_wait_ticks(1_000, 4_000), 4_000);
        assert_eq!(alarm.next_wait_ticks(12_000, 4_000), 0);
        let _ = alarm.cancel();
        assert_eq!(alarm.next_wait_ticks(1_000, 16_000), 16_000);
    }
}
