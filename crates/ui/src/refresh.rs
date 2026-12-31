//! Frame-level refresh request aggregation for `no_std` UIs and hosts.
//!
//! Each frame starts with [`RefreshRequest::WaitEvent`], widgets merge their
//! own requests for the current frame, and the host consumes the single summary
//! returned at frame end:
//!
//! ```text
//! Immediate  >  At(earliest_deadline_ms)  >  WaitEvent
//! ```
//!
//! Because [`FrameRefresh`] is reset every frame via [`FrameRefresh::begin_frame`],
//! removed widgets naturally stop contributing requests without needing manual
//! unregistration.

/// Priority-ordered refresh request delivered from a UI frame to the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum RefreshRequest {
    /// No timer or immediate redraw is needed; the host may wait for an external event.
    #[default]
    WaitEvent,
    /// Redraw at or before the given absolute monotonic timestamp (milliseconds).
    At(u64),
    /// Redraw immediately on the next available frame without sleeping.
    Immediate,
}

impl RefreshRequest {
    /// Creates a deadline request relative to `now_ms`.
    ///
    /// A zero delay produces [`Self::Immediate`]; otherwise the timestamp saturates at `u64::MAX`.
    #[inline]
    pub const fn after_ms(now_ms: u64, delay_ms: u64) -> Self {
        if delay_ms == 0 {
            Self::Immediate
        } else {
            Self::At(now_ms.saturating_add(delay_ms))
        }
    }

    /// Merges two refresh requests according to `Immediate > At(min) > WaitEvent`.
    #[inline]
    pub const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Immediate, _) | (_, Self::Immediate) => Self::Immediate,
            (Self::At(a), Self::At(b)) => {
                if a <= b {
                    Self::At(a)
                } else {
                    Self::At(b)
                }
            }
            (Self::At(a), Self::WaitEvent) | (Self::WaitEvent, Self::At(a)) => Self::At(a),
            (Self::WaitEvent, Self::WaitEvent) => Self::WaitEvent,
        }
    }

    /// Preempts any waiting or scheduled request when an external event arrives.
    #[inline]
    pub const fn merge_external_wake(self) -> Self {
        Self::Immediate
    }

    /// Returns `true` when an immediate redraw was requested.
    #[inline]
    pub const fn is_immediate(self) -> bool {
        matches!(self, Self::Immediate)
    }

    /// Returns the earliest absolute deadline in milliseconds, if scheduled.
    #[inline]
    pub const fn deadline_ms(self) -> Option<u64> {
        match self {
            Self::At(ms) => Some(ms),
            Self::WaitEvent | Self::Immediate => None,
        }
    }

    /// Computes how long the host should wait relative to `now_ms`.
    ///
    /// - `Immediate` => `Some(0)`
    /// - `At(deadline)` => `Some(deadline.saturating_sub(now_ms))`
    /// - `WaitEvent` => `None` (wait indefinitely for an external event)
    #[inline]
    pub const fn wait_ms(self, now_ms: u64) -> Option<u64> {
        match self {
            Self::Immediate => Some(0),
            Self::At(deadline) => Some(deadline.saturating_sub(now_ms)),
            Self::WaitEvent => None,
        }
    }
}

/// Per-frame collector that merges widget refresh requests into one host summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FrameRefresh {
    now_ms: u64,
    request: RefreshRequest,
}

impl FrameRefresh {
    /// Starts a new frame collector at `now_ms` with [`RefreshRequest::WaitEvent`].
    #[inline]
    pub const fn new(now_ms: u64) -> Self {
        Self {
            now_ms,
            request: RefreshRequest::WaitEvent,
        }
    }

    /// Resets the collector for a new frame, clearing all requests from removed widgets.
    #[inline]
    pub fn begin_frame(&mut self, now_ms: u64) {
        self.now_ms = now_ms;
        self.request = RefreshRequest::WaitEvent;
    }

    /// Current monotonic frame timestamp in milliseconds.
    #[inline]
    pub const fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Merges an explicit [`RefreshRequest`] into the current frame summary.
    #[inline]
    pub fn request(&mut self, req: RefreshRequest) {
        self.request = self.request.merge(req);
    }

    /// Requests an immediate redraw for the next frame.
    #[inline]
    pub fn request_immediate(&mut self) {
        self.request = self.request.merge(RefreshRequest::Immediate);
    }

    /// Requests a redraw at an absolute monotonic timestamp (milliseconds).
    #[inline]
    pub fn request_at(&mut self, deadline_ms: u64) {
        self.request = self.request.merge(RefreshRequest::At(deadline_ms));
    }

    /// Requests a redraw `delay_ms` after the current frame timestamp.
    #[inline]
    pub fn request_after_ms(&mut self, delay_ms: u64) {
        self.request = self
            .request
            .merge(RefreshRequest::after_ms(self.now_ms, delay_ms));
    }

    /// Signals that an external event (e.g. async result arrival) preempts waiting/timers.
    #[inline]
    pub fn notify_external_event(&mut self) {
        self.request = self.request.merge_external_wake();
    }

    /// Advances the observed timestamp on continuous input without postponing any
    /// absolute [`RefreshRequest::At`] deadline already scheduled in this frame.
    #[inline]
    pub fn observe_input_at(&mut self, input_ms: u64) {
        if input_ms > self.now_ms {
            self.now_ms = input_ms;
        }
    }

    /// Returns the merged [`RefreshRequest`] summary for the host.
    #[inline]
    pub const fn summary(&self) -> RefreshRequest {
        self.request
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_spinner_and_async_result_priority() {
        // Countdown wants an update at t=1000ms, spinner wants t=1016ms, async result arrives.
        let mut frame = FrameRefresh::new(1000);
        assert_eq!(frame.summary(), RefreshRequest::WaitEvent);

        // Countdown due in 500ms -> At(1500)
        frame.request_after_ms(500);
        assert_eq!(frame.summary(), RefreshRequest::At(1500));

        // Spinner due in 16ms -> earliest deadline wins: At(1016)
        frame.request_after_ms(16);
        assert_eq!(frame.summary(), RefreshRequest::At(1016));
        assert_eq!(frame.summary().wait_ms(1000), Some(16));

        // Another widget scheduling the exact same tick coalesces cleanly.
        frame.request_at(1016);
        assert_eq!(frame.summary(), RefreshRequest::At(1016));

        // Async result external event preempts the scheduled timer.
        frame.notify_external_event();
        assert_eq!(frame.summary(), RefreshRequest::Immediate);
        assert_eq!(frame.summary().wait_ms(1000), Some(0));
    }

    #[test]
    fn removed_widget_leaves_no_stale_request() {
        let mut frame = FrameRefresh::new(2000);
        // Frame 1: spinner is mounted and asks for 16ms updates.
        frame.request_after_ms(16);
        assert_eq!(frame.summary(), RefreshRequest::At(2016));

        // Frame 2: spinner is removed and emits no request.
        frame.begin_frame(2016);
        assert_eq!(frame.summary(), RefreshRequest::WaitEvent);
        assert_eq!(frame.summary().wait_ms(2016), None);
    }

    #[test]
    fn continuous_input_does_not_postpone_absolute_deadline() {
        let mut frame = FrameRefresh::new(100);
        // Countdown has an absolute deadline at t=1000ms.
        frame.request_at(1000);

        // Continuous input events arrive at 250ms, 600ms, 950ms.
        frame.observe_input_at(250);
        assert_eq!(frame.summary(), RefreshRequest::At(1000));
        assert_eq!(frame.summary().wait_ms(frame.now_ms()), Some(750));

        frame.observe_input_at(600);
        assert_eq!(frame.summary(), RefreshRequest::At(1000));
        assert_eq!(frame.summary().wait_ms(frame.now_ms()), Some(400));

        frame.observe_input_at(950);
        assert_eq!(frame.summary(), RefreshRequest::At(1000));
        assert_eq!(frame.summary().wait_ms(frame.now_ms()), Some(50));

        // Input past the deadline clamps remaining wait to 0ms, never pushes the deadline forward.
        frame.observe_input_at(1100);
        assert_eq!(frame.summary(), RefreshRequest::At(1000));
        assert_eq!(frame.summary().wait_ms(frame.now_ms()), Some(0));
    }

    #[test]
    fn after_ms_zero_is_immediate_and_saturates() {
        assert_eq!(RefreshRequest::after_ms(10, 0), RefreshRequest::Immediate);
        assert_eq!(
            RefreshRequest::after_ms(u64::MAX - 5, 100),
            RefreshRequest::At(u64::MAX)
        );
    }
}
