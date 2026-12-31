//! Deterministic animation timeline scrubber and curve comparator for the desktop simulator.
//!
//! All evaluation is pure and replays from the initial snapshot (`t = 0`), so scrubbing forward,
//! backward, or jumping directly to any timestamp produces the exact same track values and frame
//! buffer pixels as playing from the beginning — including stateful spring tracks.
//! Scrubbing only mutates in-memory simulator state and [`OsFramebuffer`], never real hardware.

use crate::OsFramebuffer;

/// Interpolation curve for an [`AnimationTrack`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrackCurve {
    /// Constant velocity linear interpolation.
    Linear,
    /// Quadratic ease-in (`t^2`).
    EaseInQuad,
    /// Quadratic ease-out (`1 - (1 - t)^2`).
    EaseOutQuad,
    /// Quadratic ease-in-out.
    EaseInOutQuad,
    /// Cubic ease-out (`1 - (1 - t)^3`).
    EaseOutCubic,
    /// Damped harmonic spring replayed deterministically from rest at `from`.
    Spring {
        stiffness: f32,
        damping: f32,
        mass: f32,
    },
}

impl TrackCurve {
    /// Evaluates a stateless easing curve for normalized `t` in `0.0..=1.0`.
    /// For [`TrackCurve::Spring`], returns `t` (use [`AnimationTrack::sample_at`] for replay).
    #[inline]
    pub fn ease(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear | Self::Spring { .. } => t,
            Self::EaseInQuad => t * t,
            Self::EaseOutQuad => 1.0 - (1.0 - t) * (1.0 - t),
            Self::EaseInOutQuad => {
                if t < 0.5 {
                    2.0 * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(2) / 2.0
                }
            }
            Self::EaseOutCubic => 1.0 - (1.0 - t).powi(3),
        }
    }
}

/// Definition of a single named animation track on an [`AnimationTimeline`].
#[derive(Debug, Clone, PartialEq)]
pub struct AnimationTrack {
    /// Human-readable track name.
    pub name: String,
    /// Start timestamp in milliseconds.
    pub start_ms: u32,
    /// Nominal duration in milliseconds.
    pub duration_ms: u32,
    /// Initial value at `t <= start_ms`.
    pub from: f32,
    /// Target value.
    pub to: f32,
    /// Curve used to advance from `from` to `to`.
    pub curve: TrackCurve,
}

impl AnimationTrack {
    /// Creates a new animation track.
    pub fn new(
        name: impl Into<String>,
        start_ms: u32,
        duration_ms: u32,
        from: f32,
        to: f32,
        curve: TrackCurve,
    ) -> Self {
        Self {
            name: name.into(),
            start_ms,
            duration_ms,
            from,
            to,
            curve,
        }
    }

    /// Inclusive end timestamp in milliseconds.
    #[inline]
    pub const fn end_ms(&self) -> u32 {
        self.start_ms.saturating_add(self.duration_ms)
    }

    /// Normalized progress in `0.0..=1.0` at `time_ms`.
    #[inline]
    pub fn progress_at(&self, time_ms: u32) -> f32 {
        if time_ms <= self.start_ms {
            return 0.0;
        }
        if self.duration_ms == 0 {
            return 1.0;
        }
        let elapsed = time_ms - self.start_ms;
        (elapsed as f32 / self.duration_ms as f32).clamp(0.0, 1.0)
    }

    /// Deterministically samples the track value at `time_ms` by replaying from its initial state.
    pub fn sample_at(&self, time_ms: u32, step_ms: u32) -> f32 {
        if time_ms <= self.start_ms {
            return self.from;
        }
        let elapsed_ms = time_ms - self.start_ms;
        match self.curve {
            TrackCurve::Spring {
                stiffness,
                damping,
                mass,
            } => replay_spring(
                self.from,
                self.to,
                stiffness,
                damping,
                mass.max(0.0001),
                elapsed_ms,
                step_ms.max(1),
            ),
            curve => {
                let eased = curve.ease(self.progress_at(time_ms));
                self.from + (self.to - self.from) * eased
            }
        }
    }
}

/// Sampled value for one track at a single timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackSample {
    pub name: String,
    pub value: f32,
    pub progress: f32,
}

/// Snapshot of all tracks evaluated at a single timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineSnapshot {
    pub time_ms: u32,
    pub samples: Vec<TrackSample>,
}

impl TimelineSnapshot {
    /// Looks up a track's sampled value by name.
    pub fn value_of(&self, name: &str) -> Option<f32> {
        self.samples
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.value)
    }

    /// Returns `value(track_a) - value(track_b)` at this snapshot's timestamp.
    pub fn compare(&self, track_a: &str, track_b: &str) -> Option<f32> {
        Some(self.value_of(track_a)? - self.value_of(track_b)?)
    }
}

/// Interactive simulator timeline supporting track listing, cursor scrubbing, and curve comparison.
#[derive(Debug, Clone)]
pub struct AnimationTimeline {
    tracks: Vec<AnimationTrack>,
    cursor_ms: u32,
    step_ms: u32,
}

impl Default for AnimationTimeline {
    fn default() -> Self {
        Self::new(16)
    }
}

impl AnimationTimeline {
    /// Creates a new empty timeline with a fixed simulation replay step (e.g. `16` ms).
    pub fn new(step_ms: u32) -> Self {
        Self {
            tracks: Vec::new(),
            cursor_ms: 0,
            step_ms: step_ms.max(1),
        }
    }

    /// Appends a track to the timeline.
    pub fn add_track(&mut self, track: AnimationTrack) {
        self.tracks.push(track);
    }

    /// Returns the registered tracks in order.
    #[inline]
    pub fn tracks(&self) -> &[AnimationTrack] {
        &self.tracks
    }

    /// Returns the current cursor timestamp in milliseconds.
    #[inline]
    pub const fn cursor_ms(&self) -> u32 {
        self.cursor_ms
    }

    /// Returns the total timeline duration (`max end_ms` across tracks).
    pub fn duration_ms(&self) -> u32 {
        self.tracks.iter().map(AnimationTrack::end_ms).max().unwrap_or(0)
    }

    /// Evaluates all tracks at `time_ms` without moving the cursor.
    pub fn sample_at(&self, time_ms: u32) -> TimelineSnapshot {
        let samples = self
            .tracks
            .iter()
            .map(|t| TrackSample {
                name: t.name.clone(),
                value: t.sample_at(time_ms, self.step_ms),
                progress: t.progress_at(time_ms),
            })
            .collect();
        TimelineSnapshot { time_ms, samples }
    }

    /// Moves the cursor to `time_ms` (clamped to `0..=duration_ms()`) and replays all tracks
    /// from their initial snapshot to produce a deterministic [`TimelineSnapshot`].
    pub fn scrub_to(&mut self, time_ms: u32) -> TimelineSnapshot {
        let clamped = time_ms.min(self.duration_ms());
        self.cursor_ms = clamped;
        self.sample_at(clamped)
    }

    /// Scrubs the timeline to `time_ms` and renders purely into the virtual [`OsFramebuffer`].
    pub fn scrub_and_render<F>(
        &mut self,
        time_ms: u32,
        fb: &mut OsFramebuffer,
        mut render: F,
    ) -> TimelineSnapshot
    where
        F: FnMut(&TimelineSnapshot, &mut OsFramebuffer),
    {
        let snapshot = self.scrub_to(time_ms);
        render(&snapshot, fb);
        snapshot
    }
}

fn replay_spring(
    from: f32,
    to: f32,
    stiffness: f32,
    damping: f32,
    mass: f32,
    elapsed_ms: u32,
    step_ms: u32,
) -> f32 {
    let mut pos = from;
    let mut vel = 0.0f32;
    let mut remaining = elapsed_ms;

    while remaining > 0 {
        let dt_ms = remaining.min(step_ms);
        let dt = dt_ms as f32 / 1000.0;
        let force = -stiffness * (pos - to) - damping * vel;
        let acc = force / mass;
        vel += acc * dt;
        pos += vel * dt;
        remaining -= dt_ms;
    }

    pos
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravomio_ui::IRect;
    use ravomio_ui::pixel::Xrgb8888;
    use ravomio_ui::render::DisplaySink;

    fn sample_timeline() -> AnimationTimeline {
        let mut tl = AnimationTimeline::new(10);
        tl.add_track(AnimationTrack::new(
            "linear",
            0,
            500,
            0.0,
            100.0,
            TrackCurve::Linear,
        ));
        tl.add_track(AnimationTrack::new(
            "ease_out",
            0,
            500,
            0.0,
            100.0,
            TrackCurve::EaseOutCubic,
        ));
        tl.add_track(AnimationTrack::new(
            "spring",
            0,
            500,
            0.0,
            100.0,
            TrackCurve::Spring {
                stiffness: 180.0,
                damping: 18.0,
                mass: 1.0,
            },
        ));
        tl
    }

    #[test]
    fn scrub_matches_forward_playback_including_spring() {
        let mut forward = sample_timeline();
        let mut forward_snaps = Vec::new();
        for t in (0..=500).step_by(50) {
            forward_snaps.push(forward.scrub_to(t));
        }

        let mut scrubbed = sample_timeline();
        // Jump around in non-monotonic order.
        let order = [500, 150, 0, 450, 250, 100, 350, 200, 50, 400, 300];
        for t in order {
            let snap = scrubbed.scrub_to(t);
            let expected = &forward_snaps[(t / 50) as usize];
            assert_eq!(snap, *expected, "mismatch at t={t}ms");
        }
    }

    #[test]
    fn compare_curves_at_same_timestamp() {
        let mut tl = sample_timeline();
        let mid = tl.scrub_to(250);
        let lin = mid.value_of("linear").unwrap();
        let ease = mid.value_of("ease_out").unwrap();
        assert!((lin - 50.0).abs() < 1e-4);
        assert!(ease > lin, "ease_out should lead linear at midpoint");
        let diff = mid.compare("ease_out", "linear").unwrap();
        assert!((diff - (ease - lin)).abs() < 1e-6);
    }

    #[test]
    fn scrub_and_render_produces_identical_framebuffer() {
        let render = |snap: &TimelineSnapshot, fb: &mut OsFramebuffer| {
            let x = snap.value_of("spring").unwrap().round() as i32;
            let rect = IRect::new(x.clamp(0, fb.width() - 4), 10, 4, 4);
            let px = vec![Xrgb8888(0x00FF_8000); 16];
            let _ = fb.flush(rect, &px);
        };

        let mut tl_a = sample_timeline();
        let mut fb_a = OsFramebuffer::new(140, 40);
        for t in (0..=200).step_by(20) {
            if t == 200 {
                fb_a = OsFramebuffer::new(140, 40);
            }
            tl_a.scrub_and_render(t, &mut fb_a, render);
        }

        let mut tl_b = sample_timeline();
        let mut fb_b = OsFramebuffer::new(140, 40);
        tl_b.scrub_to(500);
        tl_b.scrub_and_render(200, &mut fb_b, render);

        assert_eq!(fb_a.pixels(), fb_b.pixels());
        assert_eq!(tl_b.cursor_ms(), 200);
    }

    #[test]
    fn clamps_cursor_and_handles_delayed_track() {
        let mut tl = AnimationTimeline::new(16);
        tl.add_track(AnimationTrack::new(
            "delayed",
            100,
            200,
            10.0,
            50.0,
            TrackCurve::Linear,
        ));
        assert_eq!(tl.duration_ms(), 300);
        assert_eq!(tl.scrub_to(50).value_of("delayed"), Some(10.0));
        let end = tl.scrub_to(999);
        assert_eq!(end.time_ms, 300);
        assert_eq!(end.value_of("delayed"), Some(50.0));
    }
}
