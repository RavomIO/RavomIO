//! Deterministic frame-jitter, frame-drop, and input-burst simulator for host testing (`SIM-01`).
//!
//! Host-only simulation primitive: does not affect default desktop or MCU board behavior.

use ravomio_ui::pal::PalEvent;

/// Scheduled perturbation injected at a specific nominal frame index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JitterEvent {
    /// Inject a short or long stall (in milliseconds) before advancing the frame.
    Stall { frame: u64, duration_ms: u32 },
    /// Inject a burst of input events at the given frame.
    InputBurst { frame: u64, events: Vec<PalEvent> },
}

/// Configurable, reproducible frame schedule for late-frame, drop, and input-burst testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSchedule {
    /// Nominal frame period in milliseconds (e.g. 16 for ~60 Hz).
    pub frame_period_ms: u32,
    /// Maximum number of frames rendered after a stall before dropping missed frames.
    ///
    /// Defaults to `1` so a long pause never triggers a consecutive catch-up storm.
    pub max_catchup_frames: u32,
    /// Scheduled stalls and input bursts.
    pub events: Vec<JitterEvent>,
}

impl FrameSchedule {
    /// Creates an empty schedule with the given nominal frame period (clamped to `>= 1 ms`).
    pub fn new(frame_period_ms: u32) -> Self {
        Self {
            frame_period_ms: frame_period_ms.max(1),
            max_catchup_frames: 1,
            events: Vec::new(),
        }
    }

    /// Sets the maximum number of catch-up frames rendered after a stall (clamped to `>= 1`).
    pub fn with_max_catchup(mut self, max_catchup_frames: u32) -> Self {
        self.max_catchup_frames = max_catchup_frames.max(1);
        self
    }

    /// Adds a stall of `duration_ms` at `frame`.
    pub fn stall(mut self, frame: u64, duration_ms: u32) -> Self {
        self.events.push(JitterEvent::Stall { frame, duration_ms });
        self
    }

    /// Adds an input burst delivered at `frame`.
    pub fn input_burst(mut self, frame: u64, events: Vec<PalEvent>) -> Self {
        self.events.push(JitterEvent::InputBurst { frame, events });
        self
    }

    /// Formats a deterministic replay spec string suitable for issue/test logs.
    pub fn replay_spec(&self) -> String {
        let mut parts = vec![
            format!("period={}ms", self.frame_period_ms),
            format!("max_catchup={}", self.max_catchup_frames),
        ];
        for ev in &self.events {
            match ev {
                JitterEvent::Stall { frame, duration_ms } => {
                    parts.push(format!("stall@{frame}={duration_ms}ms"));
                }
                JitterEvent::InputBurst { frame, events } => {
                    parts.push(format!("burst@{frame}={}", events.len()));
                }
            }
        }
        parts.join(",")
    }

    /// Returns the shell command to reproduce this host simulation test suite.
    pub fn replay_command(&self) -> String {
        format!(
            "cargo test -p ravomio-host --locked --lib jitter # {}",
            self.replay_spec()
        )
    }
}

/// Summary of a single simulated frame step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStepReport {
    pub frame: u64,
    pub sim_time_ms: u64,
    pub rendered_frames: u32,
    pub dropped_frames: u32,
    pub events_delivered: usize,
}

/// Divergence diagnostic pinpointing the first mismatched frame and replay command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DivergenceReport {
    pub frame: u64,
    pub time_ms: u64,
    pub replay_command: String,
}

/// Runs a [`FrameSchedule`] deterministically without real wall-clock sleeping.
pub struct JitterRunner {
    schedule: FrameSchedule,
    sim_time_ms: u64,
    total_rendered: u64,
    total_dropped: u64,
}

impl JitterRunner {
    pub fn new(schedule: FrameSchedule) -> Self {
        Self {
            schedule,
            sim_time_ms: 0,
            total_rendered: 0,
            total_dropped: 0,
        }
    }

    pub fn sim_time_ms(&self) -> u64 {
        self.sim_time_ms
    }

    pub fn total_rendered(&self) -> u64 {
        self.total_rendered
    }

    pub fn total_dropped(&self) -> u64 {
        self.total_dropped
    }

    /// Runs `total_frames` nominal steps, calling `on_step(sim_time_ms, events)` for each
    /// rendered frame. Returns per-step reports.
    pub fn run<F>(&mut self, total_frames: u64, mut on_step: F) -> Vec<FrameStepReport>
    where
        F: FnMut(u64, &[PalEvent]),
    {
        let period = u64::from(self.schedule.frame_period_ms);
        let max_catchup = self.schedule.max_catchup_frames;
        let mut reports = Vec::with_capacity(total_frames as usize);

        for frame in 0..total_frames {
            let mut extra_stall_ms: u64 = 0;
            let mut burst: Vec<PalEvent> = Vec::new();

            for ev in &self.schedule.events {
                match ev {
                    JitterEvent::Stall {
                        frame: target,
                        duration_ms,
                    } if *target == frame => {
                        extra_stall_ms = extra_stall_ms.saturating_add(u64::from(*duration_ms));
                    }
                    JitterEvent::InputBurst {
                        frame: target,
                        events,
                    } if *target == frame => {
                        burst.extend(events.iter().copied());
                    }
                    _ => {}
                }
            }

            let elapsed = period.saturating_add(extra_stall_ms);
            self.sim_time_ms = self.sim_time_ms.saturating_add(elapsed);

            let due_frames = (elapsed / period).max(1) as u32;
            let rendered = due_frames.min(max_catchup);
            let dropped = due_frames.saturating_sub(rendered);

            // Deliver the full input burst once on the first rendered frame after the stall.
            for i in 0..rendered {
                let events = if i == 0 { burst.as_slice() } else { &[] };
                on_step(self.sim_time_ms, events);
            }

            self.total_rendered = self.total_rendered.saturating_add(u64::from(rendered));
            self.total_dropped = self.total_dropped.saturating_add(u64::from(dropped));

            reports.push(FrameStepReport {
                frame,
                sim_time_ms: self.sim_time_ms,
                rendered_frames: rendered,
                dropped_frames: dropped,
                events_delivered: burst.len(),
            });
        }

        reports
    }

    /// Finds the first frame index where `expected` and `actual` differ, returning its
    /// timestamp and replay command.
    pub fn first_divergence<T: PartialEq>(
        &self,
        expected: &[T],
        actual: &[T],
    ) -> Option<DivergenceReport> {
        let len = expected.len().min(actual.len());
        for i in 0..len {
            if expected[i] != actual[i] {
                let frame = i as u64;
                return Some(DivergenceReport {
                    frame,
                    time_ms: frame.saturating_mul(u64::from(self.schedule.frame_period_ms)),
                    replay_command: self.schedule.replay_command(),
                });
            }
        }
        if expected.len() != actual.len() {
            let frame = len as u64;
            return Some(DivergenceReport {
                frame,
                time_ms: frame.saturating_mul(u64::from(self.schedule.frame_period_ms)),
                replay_command: self.schedule.replay_command(),
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_stall_drops_missed_frames_and_preserves_final_state() {
        let schedule = FrameSchedule::new(16)
            .with_max_catchup(1)
            .stall(2, 160) // 10 extra frame periods missed
            .input_burst(
                2,
                vec![
                    PalEvent::FocusNext,
                    PalEvent::Adjust(1),
                    PalEvent::Confirm,
                ],
            );

        let mut page = 0u32;
        let mut last_event = None;
        let mut runner = JitterRunner::new(schedule);
        let reports = runner.run(5, |_t, events| {
            for ev in events {
                match *ev {
                    PalEvent::FocusNext => {
                        page = page.saturating_add(1);
                        last_event = Some(PalEvent::FocusNext);
                    }
                    PalEvent::Confirm => {
                        last_event = Some(PalEvent::Confirm);
                    }
                    _ => {}
                }
            }
        });

        assert_eq!(reports.len(), 5);
        // Frame 2 had elapsed = 16 + 160 = 176ms -> 11 due frames, 1 rendered, 10 dropped.
        assert_eq!(reports[2].rendered_frames, 1);
        assert_eq!(reports[2].dropped_frames, 10);
        assert_eq!(reports[2].events_delivered, 3);
        assert_eq!(runner.total_rendered(), 5);
        assert_eq!(runner.total_dropped(), 10);
        assert_eq!(page, 1);
        assert_eq!(last_event, Some(PalEvent::Confirm));
    }

    #[test]
    fn first_divergence_reports_frame_time_and_replay_command() {
        let schedule = FrameSchedule::new(20).stall(1, 40);
        let runner = JitterRunner::new(schedule);

        let expected = [0u8, 1, 2, 3];
        let actual = [0u8, 1, 9, 3];
        let div = runner.first_divergence(&expected, &actual).unwrap();

        assert_eq!(div.frame, 2);
        assert_eq!(div.time_ms, 40);
        assert!(div.replay_command.contains("period=20ms"));
        assert!(div.replay_command.contains("stall@1=40ms"));
        assert!(runner.first_divergence(&expected, &expected).is_none());
    }
}
