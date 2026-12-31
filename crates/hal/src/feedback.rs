//! Optional GPIO buzzer and vibrator feedback sink with non-blocking pulse timing.

use embedded_hal::digital::OutputPin;
use ravomio_ui::feedback::{FeedbackKind, FeedbackPolicy, FeedbackSink, NonBlockingPulse};

/// Optional dual-channel GPIO feedback driver.
///
/// Either `haptic` or `audio` (or both) may be `None` when the board lacks that
/// peripheral; missing peripherals silently no-op and never affect UI operation.
pub struct GpioFeedback<H, A> {
    haptic: Option<H>,
    audio: Option<A>,
    pulse: NonBlockingPulse,
}

impl<H: OutputPin, A: OutputPin> GpioFeedback<H, A> {
    /// Creates a new optional GPIO feedback sink.
    #[inline]
    pub const fn new(haptic: Option<H>, audio: Option<A>) -> Self {
        Self {
            haptic,
            audio,
            pulse: NonBlockingPulse::new(),
        }
    }

    /// Drives the optional output pins based on the current pulse state.
    #[inline]
    fn apply(&mut self, haptic_on: bool, audio_on: bool) {
        if let Some(pin) = self.haptic.as_mut() {
            let _ = if haptic_on {
                pin.set_high()
            } else {
                pin.set_low()
            };
        }
        if let Some(pin) = self.audio.as_mut() {
            let _ = if audio_on {
                pin.set_high()
            } else {
                pin.set_low()
            };
        }
    }
}

impl<H: OutputPin, A: OutputPin> FeedbackSink for GpioFeedback<H, A> {
    #[inline]
    fn emit(&mut self, kind: FeedbackKind, policy: FeedbackPolicy, now_ms: u64) {
        self.pulse.trigger(kind, policy, now_ms);
        let (h, a) = self.pulse.update(now_ms);
        self.apply(h, a);
    }

    #[inline]
    fn tick(&mut self, now_ms: u64) {
        let (h, a) = self.pulse.update(now_ms);
        self.apply(h, a);
    }

    #[inline]
    fn is_active(&self) -> bool {
        self.pulse.is_active()
    }
}

#[cfg(test)]
mod tests {
    use core::convert::Infallible;
    use embedded_hal::digital::{ErrorType, OutputPin};
    use ravomio_ui::feedback::{FeedbackDispatcher, FeedbackKind, FeedbackPolicy};

    use super::*;

    #[derive(Default)]
    struct MockPin {
        high: bool,
    }

    impl ErrorType for MockPin {
        type Error = Infallible;
    }

    impl OutputPin for MockPin {
        fn set_low(&mut self) -> Result<(), Self::Error> {
            self.high = false;
            Ok(())
        }

        fn set_high(&mut self) -> Result<(), Self::Error> {
            self.high = true;
            Ok(())
        }
    }

    #[test]
    fn optional_peripherals_work_when_missing() {
        let fb: GpioFeedback<MockPin, MockPin> = GpioFeedback::new(None, None);
        let mut disp = FeedbackDispatcher::new(fb, FeedbackPolicy::both_enabled());
        assert!(disp.trigger(FeedbackKind::Confirm, 0));
        disp.tick(100);
        assert_eq!(disp.stats().confirm_count, 1);
    }

    #[test]
    fn gpio_feedback_drives_active_channels_only() {
        let fb = GpioFeedback::new(Some(MockPin::default()), Some(MockPin::default()));
        let mut disp = FeedbackDispatcher::new(fb, FeedbackPolicy::new(true, false));
        assert!(disp.trigger(FeedbackKind::Confirm, 10));
        assert!(disp.sink().haptic.as_ref().unwrap().high);
        assert!(!disp.sink().audio.as_ref().unwrap().high);

        disp.tick(25);
        assert!(!disp.sink().haptic.as_ref().unwrap().high);
    }
}
