//! `#![no_std]`, zero-heap front/back buffer ownership and VBLANK swap controller for RGB
//! parallel scanout panels (e.g. LTDC / LCD_CAM / DPI controllers).
//!
//! Unlike SPI tearing-effect (`TE`) single-GRAM panels, RGB scanout controllers continuously
//! read the active front buffer on every frame period. Writing to the front buffer during active
//! scanout causes visible tearing. [`RgbSwapController`] enforces strict ownership:
//! - The active [`Self::front`] buffer is owned by scanout and can never be acquired or
//!   submitted for CPU/DMA writes.
//! - The back buffer transitions `Free -> Rendering -> Pending -> Free` (after VBLANK swap).
//! - If rendering finishes **before** the VBLANK commit point, the new frame swaps cleanly at
//!   that VBLANK.
//! - If rendering finishes **after** the VBLANK commit point (late), the previous front buffer
//!   is scanned again, [`VblankStats::repeat_frames`] and [`VblankStats::late_submissions`] are
//!   incremented, and the pending frame waits until the next VBLANK.

/// Identifier for one of the two framebuffers in a double-buffered RGB scanout pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BufferId {
    /// Buffer A (index 0).
    A,
    /// Buffer B (index 1).
    B,
}

impl BufferId {
    /// Returns the opposite buffer.
    #[inline]
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

/// Errors returned by [`RgbSwapController`] when buffer ownership invariants would be violated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SwapError {
    /// Attempted to write or submit the buffer currently owned by continuous scanout.
    ScanoutBusy,
    /// The back buffer is already in use (`Rendering` or `Pending`).
    BackBufferBusy,
    /// Attempted to submit when no render pass is active on the back buffer.
    NotRendering,
}

/// Outcome of a [`RgbSwapController::submit`] call relative to the frame's VBLANK window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SubmitOutcome {
    /// Submitted before the target VBLANK commit point; will swap on the upcoming VBLANK.
    OnTime,
    /// Submitted after the current frame's VBLANK commit point had already passed; previous
    /// frame is repeated and this frame waits for the next VBLANK.
    Late,
}

/// Result of processing a single VBLANK edge via [`RgbSwapController::on_vblank`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum VblankEvent {
    /// Pending back buffer was promoted to front; includes wait ticks since submission.
    Swapped {
        new_front: BufferId,
        wait_ticks: u64,
    },
    /// No pending buffer was ready; previous front buffer was scanned again.
    Repeated { front: BufferId },
}

/// Scanout timing parameters in caller-chosen `u64` monotonic ticks (e.g. microseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct RgbTiming {
    /// Total duration of one frame (active scanout + vertical blanking).
    pub frame_period_ticks: u64,
    /// Duration of active pixel scanout within a frame period.
    /// The VBLANK window is `[active_ticks, frame_period_ticks)`.
    pub active_ticks: u64,
}

impl RgbTiming {
    /// Creates timing parameters, clamping `active_ticks` to `frame_period_ticks` and ensuring
    /// `frame_period_ticks >= 1`.
    #[inline]
    pub const fn new(frame_period_ticks: u64, active_ticks: u64) -> Self {
        let period = if frame_period_ticks == 0 {
            1
        } else {
            frame_period_ticks
        };
        let active = if active_ticks > period {
            period
        } else {
            active_ticks
        };
        Self {
            frame_period_ticks: period,
            active_ticks: active,
        }
    }

    /// Length of the vertical blanking interval in ticks.
    #[inline]
    pub const fn vblank_ticks(self) -> u64 {
        self.frame_period_ticks.saturating_sub(self.active_ticks)
    }
}

/// Cumulative swap, repeat, and wait-time statistics collected by [`RgbSwapController`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct VblankStats {
    /// Total number of front/back buffer swaps committed at VBLANK.
    pub swaps_completed: u64,
    /// Number of VBLANK scans where no new frame was ready and the previous front buffer repeated.
    pub repeat_frames: u64,
    /// Number of submissions that missed their target VBLANK and had to wait for a later VBLANK.
    pub late_submissions: u64,
    /// Wait time (in ticks) from the most recent `submit` to its VBLANK swap commit.
    pub last_swap_wait_ticks: u64,
    /// Maximum wait time (in ticks) observed across all committed swaps.
    pub max_swap_wait_ticks: u64,
    /// Sum of wait times (in ticks) across all committed swaps.
    pub total_swap_wait_ticks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackState {
    Free,
    Rendering { target_vblank_tick: u64 },
    Pending { submitted_at: u64 },
}

/// Double-buffer ownership and VBLANK swap state machine for RGB parallel scanout displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbSwapController {
    front: BufferId,
    back_state: BackState,
    timing: RgbTiming,
    frame_start_tick: u64,
    stats: VblankStats,
}

impl RgbSwapController {
    /// Creates a new controller starting with [`BufferId::A`] as the active front buffer at
    /// `start_tick`.
    #[inline]
    pub const fn new(timing: RgbTiming, start_tick: u64) -> Self {
        Self {
            front: BufferId::A,
            back_state: BackState::Free,
            timing,
            frame_start_tick: start_tick,
            stats: VblankStats {
                swaps_completed: 0,
                repeat_frames: 0,
                late_submissions: 0,
                last_swap_wait_ticks: 0,
                max_swap_wait_ticks: 0,
                total_swap_wait_ticks: 0,
            },
        }
    }

    /// Buffer currently owned by the continuous scanout controller (must never be written).
    #[inline]
    pub const fn front(&self) -> BufferId {
        self.front
    }

    /// Buffer opposite the active front buffer.
    #[inline]
    pub const fn back(&self) -> BufferId {
        self.front.other()
    }

    /// Configured scanout timing.
    #[inline]
    pub const fn timing(&self) -> RgbTiming {
        self.timing
    }

    /// Cumulative VBLANK swap statistics.
    #[inline]
    pub const fn stats(&self) -> VblankStats {
        self.stats
    }

    /// Returns `true` if `now` falls inside the vertical blanking interval of the current frame.
    #[inline]
    pub const fn is_in_vblank(&self, now: u64) -> bool {
        let offset = now.saturating_sub(self.frame_start_tick) % self.timing.frame_period_ticks;
        offset >= self.timing.active_ticks
    }

    /// Timestamp of the next VBLANK commit boundary (end of the current frame period).
    #[inline]
    pub const fn next_vblank_tick(&self) -> u64 {
        self.frame_start_tick
            .saturating_add(self.timing.frame_period_ticks)
    }

    /// Acquires exclusive write ownership of the back buffer for rendering.
    ///
    /// Never returns the active [`Self::front`] buffer.
    pub fn begin_render(&mut self) -> Result<BufferId, SwapError> {
        match self.back_state {
            BackState::Free => {
                self.back_state = BackState::Rendering {
                    target_vblank_tick: self.next_vblank_tick(),
                };
                Ok(self.back())
            }
            BackState::Rendering { .. } | BackState::Pending { .. } => {
                Err(SwapError::BackBufferBusy)
            }
        }
    }

    /// Submits a rendered back buffer to be swapped at VBLANK.
    ///
    /// Returns [`SwapError::ScanoutBusy`] if `buf` is currently being scanned out.
    /// Advances the scanout clock to `now` first so any missed VBLANK edges are accounted for as
    /// repeated frames, and returns [`SubmitOutcome::Late`] if `now` passed the render pass's
    /// original target VBLANK.
    pub fn submit(&mut self, buf: BufferId, now: u64) -> Result<SubmitOutcome, SwapError> {
        if buf == self.front {
            return Err(SwapError::ScanoutBusy);
        }

        let target_vblank_tick = match self.back_state {
            BackState::Rendering { target_vblank_tick } => target_vblank_tick,
            BackState::Free | BackState::Pending { .. } => return Err(SwapError::NotRendering),
        };

        // Advance scanout across any VBLANK boundaries that occurred while rendering.
        self.advance_to(now);

        let outcome = if now > target_vblank_tick {
            self.stats.late_submissions = self.stats.late_submissions.saturating_add(1);
            SubmitOutcome::Late
        } else {
            SubmitOutcome::OnTime
        };

        self.back_state = BackState::Pending { submitted_at: now };
        Ok(outcome)
    }

    /// Processes a single VBLANK edge at `vblank_tick`.
    pub fn on_vblank(&mut self, vblank_tick: u64) -> VblankEvent {
        self.frame_start_tick = vblank_tick;
        match self.back_state {
            BackState::Pending { submitted_at } => {
                self.front = self.front.other();
                self.back_state = BackState::Free;
                let wait_ticks = vblank_tick.saturating_sub(submitted_at);
                self.stats.swaps_completed = self.stats.swaps_completed.saturating_add(1);
                self.stats.last_swap_wait_ticks = wait_ticks;
                if wait_ticks > self.stats.max_swap_wait_ticks {
                    self.stats.max_swap_wait_ticks = wait_ticks;
                }
                self.stats.total_swap_wait_ticks =
                    self.stats.total_swap_wait_ticks.saturating_add(wait_ticks);
                VblankEvent::Swapped {
                    new_front: self.front,
                    wait_ticks,
                }
            }
            BackState::Free | BackState::Rendering { .. } => {
                self.stats.repeat_frames = self.stats.repeat_frames.saturating_add(1);
                VblankEvent::Repeated { front: self.front }
            }
        }
    }

    /// Advances simulated scanout across all VBLANK boundaries with timestamp `<= now`.
    /// Returns the number of swaps committed during this advance.
    pub fn advance_to(&mut self, now: u64) -> u64 {
        let mut swaps = 0;
        while now >= self.next_vblank_tick() {
            let vblank = self.next_vblank_tick();
            if matches!(self.on_vblank(vblank), VblankEvent::Swapped { .. }) {
                swaps += 1;
            }
        }
        swaps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMING_60HZ: RgbTiming = RgbTiming::new(16_667, 15_000);

    #[test]
    fn front_buffer_cannot_be_submitted_or_acquired() {
        let mut ctrl = RgbSwapController::new(TIMING_60HZ, 0);
        assert_eq!(ctrl.front(), BufferId::A);

        let back = ctrl.begin_render().unwrap();
        assert_eq!(back, BufferId::B);
        assert_ne!(back, ctrl.front());

        // Attempting to acquire a second buffer while back is busy fails.
        assert_eq!(ctrl.begin_render(), Err(SwapError::BackBufferBusy));

        // Attempting to submit the active front buffer is rejected.
        assert_eq!(ctrl.submit(BufferId::A, 5_000), Err(SwapError::ScanoutBusy));
    }

    #[test]
    fn on_time_submit_swaps_at_next_vblank() {
        let mut ctrl = RgbSwapController::new(TIMING_60HZ, 0);
        let back = ctrl.begin_render().unwrap();
        let outcome = ctrl.submit(back, 12_000).unwrap();
        assert_eq!(outcome, SubmitOutcome::OnTime);
        assert_eq!(ctrl.front(), BufferId::A);

        // Before VBLANK, front buffer is unchanged.
        assert_eq!(ctrl.advance_to(16_000), 0);
        assert_eq!(ctrl.front(), BufferId::A);
        assert!(ctrl.is_in_vblank(16_000));

        // At VBLANK, buffer B becomes front with wait = 16_667 - 12_000 = 4_667.
        assert_eq!(ctrl.advance_to(16_667), 1);
        assert_eq!(ctrl.front(), BufferId::B);
        let stats = ctrl.stats();
        assert_eq!(stats.swaps_completed, 1);
        assert_eq!(stats.repeat_frames, 0);
        assert_eq!(stats.late_submissions, 0);
        assert_eq!(stats.last_swap_wait_ticks, 4_667);
    }

    #[test]
    fn late_submit_repeats_previous_frame_and_waits_for_next_vblank() {
        let mut ctrl = RgbSwapController::new(TIMING_60HZ, 0);
        let back = ctrl.begin_render().unwrap();

        // Rendering finishes after the first VBLANK (16_667).
        let outcome = ctrl.submit(back, 18_000).unwrap();
        assert_eq!(outcome, SubmitOutcome::Late);
        assert_eq!(ctrl.front(), BufferId::A);
        assert_eq!(ctrl.stats().repeat_frames, 1);
        assert_eq!(ctrl.stats().late_submissions, 1);

        // Next VBLANK commits buffer B (wait = 33_334 - 18_000 = 15_334).
        assert_eq!(ctrl.advance_to(33_334), 1);
        assert_eq!(ctrl.front(), BufferId::B);
        let stats = ctrl.stats();
        assert_eq!(stats.swaps_completed, 1);
        assert_eq!(stats.repeat_frames, 1);
        assert_eq!(stats.last_swap_wait_ticks, 15_334);
        assert_eq!(stats.max_swap_wait_ticks, 15_334);
        assert_eq!(stats.total_swap_wait_ticks, 15_334);
    }

    #[test]
    fn idle_scanout_repeats_previous_frame() {
        let mut ctrl = RgbSwapController::new(TIMING_60HZ, 0);
        assert_eq!(ctrl.advance_to(50_001), 0);
        assert_eq!(ctrl.front(), BufferId::A);
        assert_eq!(ctrl.stats().swaps_completed, 0);
        assert_eq!(ctrl.stats().repeat_frames, 3);
    }
}
