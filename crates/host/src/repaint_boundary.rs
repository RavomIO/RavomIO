//! Host-side repaint boundary effectiveness tracker for the desktop simulator.
//!
//! Inspired by Flutter's `RenderRepaintBoundary.debugAsymmetricPaintCount`, this module
//! measures whether isolating a subtree behind a repaint/recording boundary pays off:
//! - parent-only repaints (`parent_only_paints`)
//! - child-only repaints (`child_only_paints`)
//! - symmetric repaints where both parent and child changed (`symmetric_paints`)
//! - completely idle frames (`idle_frames`)
//! - recording buffer occupancy (`buffer_bytes`, `peak_buffer_bytes`)
//! - deduplication of repeated strip replays within the same frame (`strip_replays_ignored`)

use std::time::Duration;

/// Aggregated repaint boundary counters across finalized frames.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepaintBoundaryMetrics {
    pub parent_only_paints: u64,
    pub child_only_paints: u64,
    pub symmetric_paints: u64,
    pub idle_frames: u64,
    pub recorded_frames: u64,
    pub strip_replays_ignored: u64,
    pub parent_recordings: u64,
    pub child_recordings: u64,
    pub buffer_bytes: usize,
    pub peak_buffer_bytes: usize,
    pub total_elapsed_ns: u64,
}

impl RepaintBoundaryMetrics {
    /// Number of frames where only one side (parent or child) repainted.
    #[inline]
    pub const fn asymmetric_paints(&self) -> u64 {
        self.parent_only_paints.saturating_add(self.child_only_paints)
    }

    /// Number of frames with at least one repaint sample (excludes idle frames).
    #[inline]
    pub const fn active_samples(&self) -> u64 {
        self.asymmetric_paints().saturating_add(self.symmetric_paints)
    }

    /// Total subtree recordings executed (parent + child).
    #[inline]
    pub const fn total_recordings(&self) -> u64 {
        self.parent_recordings.saturating_add(self.child_recordings)
    }

    /// Asymmetric repaint hit rate in `[0.0, 1.0]`, or `None` when no active samples exist.
    #[inline]
    pub fn asymmetric_hit_rate(&self) -> Option<f64> {
        let samples = self.active_samples();
        if samples == 0 {
            None
        } else {
            Some(self.asymmetric_paints() as f64 / samples as f64)
        }
    }

    /// Simple heuristic indicating whether the boundary isolated more frames than it synchronized.
    ///
    /// Returns `None` when there are no active samples.
    #[inline]
    pub fn is_worth_keeping(&self) -> Option<bool> {
        if self.active_samples() == 0 {
            None
        } else {
            Some(self.asymmetric_paints() > self.symmetric_paints)
        }
    }
}

/// Per-frame tracker that deduplicates strip replays before updating [`RepaintBoundaryMetrics`].
#[derive(Debug, Clone)]
pub struct RepaintBoundaryTracker {
    enabled: bool,
    active_frame: Option<u64>,
    parent_dirty_in_frame: bool,
    child_dirty_in_frame: bool,
    parent_recorded_in_frame: bool,
    child_recorded_in_frame: bool,
    metrics: RepaintBoundaryMetrics,
}

impl RepaintBoundaryTracker {
    /// Creates a new tracker with boundary isolation enabled or disabled.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            active_frame: None,
            parent_dirty_in_frame: false,
            child_dirty_in_frame: false,
            parent_recorded_in_frame: false,
            child_recorded_in_frame: false,
            metrics: RepaintBoundaryMetrics::default(),
        }
    }

    /// Returns whether boundary isolation is enabled for this tracker.
    #[inline]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Begins tracking `frame_id`. Repeated calls for the same `frame_id` are ignored as strip replays.
    pub fn begin_frame(&mut self, frame_id: u64) {
        if self.active_frame == Some(frame_id) {
            self.metrics.strip_replays_ignored = self.metrics.strip_replays_ignored.saturating_add(1);
            return;
        }
        self.active_frame = Some(frame_id);
        self.parent_dirty_in_frame = false;
        self.child_dirty_in_frame = false;
        self.parent_recorded_in_frame = false;
        self.child_recorded_in_frame = false;
    }

    /// Records a parent repaint event for `frame_id`.
    ///
    /// Multiple calls for the same `frame_id` are treated as strip replays and deduplicated.
    pub fn record_parent(&mut self, frame_id: u64, buffer_bytes: usize, elapsed: Duration) {
        if self.active_frame != Some(frame_id) {
            self.begin_frame(frame_id);
        }
        if self.parent_recorded_in_frame {
            self.metrics.strip_replays_ignored = self.metrics.strip_replays_ignored.saturating_add(1);
            return;
        }
        self.parent_dirty_in_frame = true;
        self.parent_recorded_in_frame = true;
        self.metrics.parent_recordings = self.metrics.parent_recordings.saturating_add(1);
        self.metrics.total_elapsed_ns = self
            .metrics
            .total_elapsed_ns
            .saturating_add(elapsed.as_nanos().min(u64::MAX as u128) as u64);
        self.update_buffer_bytes(buffer_bytes);
    }

    /// Records a child repaint event for `frame_id`.
    ///
    /// Multiple calls for the same `frame_id` are treated as strip replays and deduplicated.
    pub fn record_child(&mut self, frame_id: u64, buffer_bytes: usize, elapsed: Duration) {
        if self.active_frame != Some(frame_id) {
            self.begin_frame(frame_id);
        }
        if self.child_recorded_in_frame {
            self.metrics.strip_replays_ignored = self.metrics.strip_replays_ignored.saturating_add(1);
            return;
        }
        self.child_dirty_in_frame = true;
        self.child_recorded_in_frame = true;
        self.metrics.child_recordings = self.metrics.child_recordings.saturating_add(1);
        self.metrics.total_elapsed_ns = self
            .metrics
            .total_elapsed_ns
            .saturating_add(elapsed.as_nanos().min(u64::MAX as u128) as u64);
        self.update_buffer_bytes(buffer_bytes);
    }

    /// Finalizes the active frame and classifies it into parent-only, child-only, symmetric, or idle.
    pub fn end_frame(&mut self) {
        if self.active_frame.is_none() {
            return;
        }
        match (self.parent_dirty_in_frame, self.child_dirty_in_frame) {
            (true, false) => {
                self.metrics.parent_only_paints = self.metrics.parent_only_paints.saturating_add(1);
            }
            (false, true) => {
                self.metrics.child_only_paints = self.metrics.child_only_paints.saturating_add(1);
            }
            (true, true) => {
                self.metrics.symmetric_paints = self.metrics.symmetric_paints.saturating_add(1);
            }
            (false, false) => {
                self.metrics.idle_frames = self.metrics.idle_frames.saturating_add(1);
            }
        }
        self.metrics.recorded_frames = self.metrics.recorded_frames.saturating_add(1);
        self.active_frame = None;
        self.parent_dirty_in_frame = false;
        self.child_dirty_in_frame = false;
        self.parent_recorded_in_frame = false;
        self.child_recorded_in_frame = false;
    }

    /// Returns the accumulated metrics snapshot.
    #[inline]
    pub fn metrics(&self) -> &RepaintBoundaryMetrics {
        &self.metrics
    }

    /// Resets all counters and per-frame state.
    pub fn reset(&mut self) {
        self.active_frame = None;
        self.parent_dirty_in_frame = false;
        self.child_dirty_in_frame = false;
        self.parent_recorded_in_frame = false;
        self.child_recorded_in_frame = false;
        self.metrics = RepaintBoundaryMetrics::default();
    }

    fn update_buffer_bytes(&mut self, bytes: usize) {
        if !self.enabled {
            self.metrics.buffer_bytes = 0;
            return;
        }
        self.metrics.buffer_bytes = bytes;
        if bytes > self.metrics.peak_buffer_bytes {
            self.metrics.peak_buffer_bytes = bytes;
        }
    }
}

/// Side-by-side comparison of metrics with boundary isolation enabled vs disabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundaryComparison {
    pub enabled: RepaintBoundaryMetrics,
    pub disabled: RepaintBoundaryMetrics,
}

impl BoundaryComparison {
    /// Difference in total recordings (`enabled - disabled`). Negative means the boundary saved recordings.
    #[inline]
    pub fn recording_delta(&self) -> i64 {
        self.enabled.total_recordings() as i64 - self.disabled.total_recordings() as i64
    }

    /// Difference in cumulative recording time in nanoseconds (`enabled - disabled`).
    #[inline]
    pub fn elapsed_ns_delta(&self) -> i64 {
        self.enabled.total_elapsed_ns as i64 - self.disabled.total_elapsed_ns as i64
    }

    /// Formats a concise human-readable summary. Displays `N/A` when there are no active samples.
    pub fn format_report(&self) -> String {
        let hit_rate = match self.enabled.asymmetric_hit_rate() {
            Some(rate) => format!("{:.1}%", rate * 100.0),
            None => String::from("N/A"),
        };
        format!(
            "hit_rate={hit_rate}, parent_only={}, child_only={}, symmetric={}, idle={}, \
recordings_enabled={}, recordings_disabled={}, recording_delta={}, \
elapsed_ns_enabled={}, elapsed_ns_disabled={}, elapsed_ns_delta={}, \
peak_buffer_bytes={}, strip_replays_ignored={}",
            self.enabled.parent_only_paints,
            self.enabled.child_only_paints,
            self.enabled.symmetric_paints,
            self.enabled.idle_frames,
            self.enabled.total_recordings(),
            self.disabled.total_recordings(),
            self.recording_delta(),
            self.enabled.total_elapsed_ns,
            self.disabled.total_elapsed_ns,
            self.elapsed_ns_delta(),
            self.enabled.peak_buffer_bytes,
            self.enabled.strip_replays_ignored,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_background_with_dynamic_gauge_is_asymmetric() {
        let mut enabled = RepaintBoundaryTracker::new(true);
        let mut disabled = RepaintBoundaryTracker::new(false);

        // Initial frame: both parent (static background) and child (gauge) paint.
        enabled.begin_frame(0);
        enabled.record_parent(0, 4096, Duration::from_micros(200));
        enabled.record_child(0, 1024, Duration::from_micros(80));
        enabled.end_frame();

        disabled.begin_frame(0);
        disabled.record_parent(0, 0, Duration::from_micros(200));
        disabled.record_child(0, 0, Duration::from_micros(80));
        disabled.end_frame();

        // Next 9 frames: only the dynamic gauge updates.
        for frame in 1..10 {
            enabled.begin_frame(frame);
            enabled.record_child(frame, 1024, Duration::from_micros(80));
            enabled.end_frame();

            // Without a boundary, both parent and child are re-recorded.
            disabled.begin_frame(frame);
            disabled.record_parent(frame, 0, Duration::from_micros(200));
            disabled.record_child(frame, 0, Duration::from_micros(80));
            disabled.end_frame();
        }

        let m = enabled.metrics();
        assert_eq!(m.parent_only_paints, 0);
        assert_eq!(m.child_only_paints, 9);
        assert_eq!(m.symmetric_paints, 1);
        assert_eq!(m.idle_frames, 0);
        assert_eq!(m.asymmetric_paints(), 9);
        assert_eq!(m.asymmetric_hit_rate(), Some(0.9));
        assert_eq!(m.is_worth_keeping(), Some(true));
        assert_eq!(m.peak_buffer_bytes, 4096);

        let cmp = BoundaryComparison {
            enabled: m.clone(),
            disabled: disabled.metrics().clone(),
        };
        assert_eq!(cmp.recording_delta(), -9);
        assert!(cmp.elapsed_ns_delta() < 0);
        assert!(cmp.format_report().contains("hit_rate=90.0%"));
    }

    #[test]
    fn symmetric_updates_show_boundary_overhead() {
        let mut enabled = RepaintBoundaryTracker::new(true);
        let mut disabled = RepaintBoundaryTracker::new(false);

        for frame in 0..5 {
            enabled.begin_frame(frame);
            enabled.record_parent(frame, 2048, Duration::from_micros(150));
            enabled.record_child(frame, 1024, Duration::from_micros(90));
            enabled.end_frame();

            disabled.begin_frame(frame);
            disabled.record_parent(frame, 0, Duration::from_micros(120));
            disabled.record_child(frame, 0, Duration::from_micros(80));
            disabled.end_frame();
        }

        let m = enabled.metrics();
        assert_eq!(m.parent_only_paints, 0);
        assert_eq!(m.child_only_paints, 0);
        assert_eq!(m.symmetric_paints, 5);
        assert_eq!(m.asymmetric_hit_rate(), Some(0.0));
        assert_eq!(m.is_worth_keeping(), Some(false));

        let cmp = BoundaryComparison {
            enabled: m.clone(),
            disabled: disabled.metrics().clone(),
        };
        assert_eq!(cmp.recording_delta(), 0);
        assert!(cmp.elapsed_ns_delta() > 0);
        assert!(cmp.format_report().contains("hit_rate=0.0%"));
    }

    #[test]
    fn idle_frames_do_not_report_fake_hit_rate() {
        let mut enabled = RepaintBoundaryTracker::new(true);
        let mut disabled = RepaintBoundaryTracker::new(false);

        for frame in 0..4 {
            enabled.begin_frame(frame);
            enabled.end_frame();

            disabled.begin_frame(frame);
            disabled.end_frame();
        }

        let m = enabled.metrics();
        assert_eq!(m.idle_frames, 4);
        assert_eq!(m.active_samples(), 0);
        assert_eq!(m.asymmetric_hit_rate(), None);
        assert_eq!(m.is_worth_keeping(), None);

        let cmp = BoundaryComparison {
            enabled: m.clone(),
            disabled: disabled.metrics().clone(),
        };
        assert!(cmp.format_report().contains("hit_rate=N/A"));
    }

    #[test]
    fn strip_replays_in_same_frame_are_ignored() {
        let mut tracker = RepaintBoundaryTracker::new(true);
        tracker.begin_frame(7);
        tracker.begin_frame(7);
        tracker.record_child(7, 512, Duration::from_micros(50));
        tracker.record_child(7, 512, Duration::from_micros(50));
        tracker.record_child(7, 512, Duration::from_micros(50));
        tracker.end_frame();

        let m = tracker.metrics();
        assert_eq!(m.recorded_frames, 1);
        assert_eq!(m.child_only_paints, 1);
        assert_eq!(m.child_recordings, 1);
        assert_eq!(m.strip_replays_ignored, 3);
        assert_eq!(m.total_elapsed_ns, 50_000);
    }
}
