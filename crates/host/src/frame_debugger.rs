//! Fixed-capacity host frame-timing debugger and anomaly context recorder.
//!
//! Tracks recent frame stage timings (`layout`, `draw`, `dma`), distinguishes
//! missing telemetry (`StageTiming::Unknown`) from explicitly skipped stages
//! (`StageTiming::Skipped`), classifies frames into four categories, and
//! captures before/after context when a frame exceeds its budget.

use std::fmt;

/// Timing measurement for a single frame pipeline stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageTiming {
    /// Telemetry sample was missing or dropped.
    Unknown,
    /// The stage was explicitly skipped for this frame.
    Skipped,
    /// Measured duration in microseconds.
    Measured(u64),
}

impl StageTiming {
    /// Returns the measured duration in microseconds, if present.
    #[inline]
    pub const fn as_us(self) -> Option<u64> {
        match self {
            Self::Measured(us) => Some(us),
            Self::Unknown | Self::Skipped => None,
        }
    }

    /// Returns `true` when the sample is missing.
    #[inline]
    pub const fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown)
    }

    /// Returns `true` when the stage was explicitly skipped.
    #[inline]
    pub const fn is_skipped(self) -> bool {
        matches!(self, Self::Skipped)
    }
}

impl fmt::Display for StageTiming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown => f.write_str("unknown"),
            Self::Skipped => f.write_str("skipped"),
            Self::Measured(us) => write!(f, "{us}us"),
        }
    }
}

/// Per-frame stage timings consumed by [`FrameDebugger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStages {
    /// Layout calculation stage.
    pub layout: StageTiming,
    /// Rasterization / draw stage.
    pub draw: StageTiming,
    /// Display transfer / DMA flush stage.
    pub dma: StageTiming,
}

impl FrameStages {
    /// Returns `true` if any stage sample is missing.
    #[inline]
    pub const fn has_unknown(self) -> bool {
        self.layout.is_unknown() || self.draw.is_unknown() || self.dma.is_unknown()
    }

    /// Sum of all measured stage durations in microseconds.
    #[inline]
    pub const fn total_measured_us(self) -> u64 {
        let mut total = 0u64;
        if let StageTiming::Measured(us) = self.layout {
            total = total.saturating_add(us);
        }
        if let StageTiming::Measured(us) = self.draw {
            total = total.saturating_add(us);
        }
        if let StageTiming::Measured(us) = self.dma {
            total = total.saturating_add(us);
        }
        total
    }
}

/// High-level classification of a recorded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameClass {
    /// At least one stage sample was missing (`unknown`).
    Missing,
    /// Draw-only frame (layout skipped or 0 us) without long DMA.
    DrawOnly,
    /// Frame performed non-zero layout work without long DMA.
    Layout,
    /// DMA stage reached or exceeded the configured long-DMA threshold.
    LongDma,
}

impl FrameClass {
    /// Classifies `stages` using `long_dma_threshold_us`.
    pub const fn classify(stages: FrameStages, long_dma_threshold_us: u64) -> Self {
        if stages.has_unknown() {
            return Self::Missing;
        }
        if let StageTiming::Measured(dma_us) = stages.dma
            && dma_us >= long_dma_threshold_us
        {
            return Self::LongDma;
        }
        if let StageTiming::Measured(layout_us) = stages.layout
            && layout_us > 0
        {
            return Self::Layout;
        }
        Self::DrawOnly
    }
}

impl fmt::Display for FrameClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("missing"),
            Self::DrawOnly => f.write_str("draw-only"),
            Self::Layout => f.write_str("layout"),
            Self::LongDma => f.write_str("long-dma"),
        }
    }
}

/// A single frame entry stored in the debugger ring buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRecord {
    /// Monotonic frame sequence identifier.
    pub frame_id: u64,
    /// Application clock timestamp (microseconds) when the frame was recorded.
    pub app_time_us: u64,
    /// Stage timings for this frame.
    pub stages: FrameStages,
    /// Derived frame classification.
    pub class: FrameClass,
    /// Whether `total_measured_us()` exceeded the debugger budget.
    pub over_budget: bool,
}

impl FrameRecord {
    /// Formats a compact human-readable summary for the host debugger.
    pub fn format_summary(&self) -> String {
        format!(
            "#{} t={}us [{}] layout={} draw={} dma={} total={}us{}",
            self.frame_id,
            self.app_time_us,
            self.class,
            self.stages.layout,
            self.stages.draw,
            self.stages.dma,
            self.stages.total_measured_us(),
            if self.over_budget { " OVER" } else { "" },
        )
    }
}

/// Captured context around an over-budget anomaly frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnomalyContext {
    /// Frame immediately preceding the trigger frame, if available.
    pub before: Option<FrameRecord>,
    /// The over-budget frame that triggered capture.
    pub trigger: FrameRecord,
    /// Frame immediately following the trigger frame, once observed.
    pub after: Option<FrameRecord>,
}

/// Fixed-capacity ring buffer debugger for recent frame timings and anomalies.
pub struct FrameDebugger {
    history: Vec<Option<FrameRecord>>,
    head: usize,
    len: usize,
    budget_us: u64,
    long_dma_threshold_us: u64,
    paused: bool,
    anomaly: Option<AnomalyContext>,
    awaiting_after: bool,
}

impl FrameDebugger {
    /// Creates a new debugger with fixed ring `capacity` (clamped to at least 1).
    pub fn new(capacity: usize, budget_us: u64, long_dma_threshold_us: u64) -> Self {
        let cap = capacity.max(1);
        Self {
            history: vec![None; cap],
            head: 0,
            len: 0,
            budget_us,
            long_dma_threshold_us,
            paused: false,
            anomaly: None,
            awaiting_after: false,
        }
    }

    /// Fixed maximum number of frames retained in memory.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.history.len()
    }

    /// Number of valid frames currently stored in the ring buffer.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if no frames have been recorded yet.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Pauses anomaly inspection without modifying the application clock.
    #[inline]
    pub fn pause_inspection(&mut self) {
        self.paused = true;
    }

    /// Resumes anomaly inspection.
    #[inline]
    pub fn resume_inspection(&mut self) {
        self.paused = false;
    }

    /// Returns `true` while inspection is paused.
    #[inline]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Returns the currently captured anomaly context, if any.
    #[inline]
    pub fn anomaly(&self) -> Option<&AnomalyContext> {
        self.anomaly.as_ref()
    }

    /// Returns the most recently recorded frame, if any.
    pub fn last(&self) -> Option<&FrameRecord> {
        if self.len == 0 {
            return None;
        }
        let cap = self.history.len();
        let idx = (self.head + cap - 1) % cap;
        self.history[idx].as_ref()
    }

    /// Records a frame into the fixed ring buffer and updates anomaly context.
    ///
    /// While inspection is paused, the existing [`AnomalyContext`] snapshot is
    /// preserved so inspecting it does not race with new frames. The caller's
    /// `app_time_us` is stored verbatim and never mutated.
    pub fn record(&mut self, frame_id: u64, app_time_us: u64, stages: FrameStages) -> FrameRecord {
        let class = FrameClass::classify(stages, self.long_dma_threshold_us);
        let over_budget = stages.total_measured_us() > self.budget_us;
        let record = FrameRecord {
            frame_id,
            app_time_us,
            stages,
            class,
            over_budget,
        };

        let before = self.last().copied();
        let cap = self.history.len();
        self.history[self.head] = Some(record);
        self.head = (self.head + 1) % cap;
        if self.len < cap {
            self.len += 1;
        }

        if !self.paused {
            if self.awaiting_after {
                if let Some(ctx) = self.anomaly.as_mut() {
                    ctx.after = Some(record);
                }
                self.awaiting_after = false;
            }
            if over_budget {
                self.anomaly = Some(AnomalyContext {
                    before,
                    trigger: record,
                    after: None,
                });
                self.awaiting_after = true;
            }
        }

        record
    }

    /// Iterates over retained frames from oldest to newest.
    pub fn recent(&self) -> Vec<&FrameRecord> {
        let cap = self.history.len();
        let start = if self.len < cap { 0 } else { self.head };
        let mut out = Vec::with_capacity(self.len);
        for i in 0..self.len {
            if let Some(rec) = self.history[(start + i) % cap].as_ref() {
                out.push(rec);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_four_trace_categories() {
        let mut dbg = FrameDebugger::new(8, 16_666, 8_000);

        let missing = dbg.record(
            1,
            1_000,
            FrameStages {
                layout: StageTiming::Unknown,
                draw: StageTiming::Measured(1_200),
                dma: StageTiming::Measured(500),
            },
        );
        assert_eq!(missing.class, FrameClass::Missing);
        assert!(missing.format_summary().contains("layout=unknown"));

        let draw_only = dbg.record(
            2,
            2_000,
            FrameStages {
                layout: StageTiming::Skipped,
                draw: StageTiming::Measured(1_500),
                dma: StageTiming::Measured(600),
            },
        );
        assert_eq!(draw_only.class, FrameClass::DrawOnly);
        assert!(draw_only.format_summary().contains("layout=skipped"));

        let layout = dbg.record(
            3,
            3_000,
            FrameStages {
                layout: StageTiming::Measured(900),
                draw: StageTiming::Measured(1_500),
                dma: StageTiming::Measured(600),
            },
        );
        assert_eq!(layout.class, FrameClass::Layout);

        let long_dma = dbg.record(
            4,
            4_000,
            FrameStages {
                layout: StageTiming::Skipped,
                draw: StageTiming::Measured(1_000),
                dma: StageTiming::Measured(10_000),
            },
        );
        assert_eq!(long_dma.class, FrameClass::LongDma);
    }

    #[test]
    fn captures_anomaly_before_and_after_and_pause_preserves_context() {
        let mut dbg = FrameDebugger::new(4, 10_000, 8_000);
        let app_clock = 50_000u64;

        let f1 = dbg.record(
            1,
            app_clock,
            FrameStages {
                layout: StageTiming::Skipped,
                draw: StageTiming::Measured(2_000),
                dma: StageTiming::Measured(1_000),
            },
        );
        let f2 = dbg.record(
            2,
            app_clock + 16_000,
            FrameStages {
                layout: StageTiming::Measured(4_000),
                draw: StageTiming::Measured(5_000),
                dma: StageTiming::Measured(3_000),
            },
        );
        assert!(f2.over_budget);
        let f3 = dbg.record(
            3,
            app_clock + 32_000,
            FrameStages {
                layout: StageTiming::Skipped,
                draw: StageTiming::Measured(1_500),
                dma: StageTiming::Measured(800),
            },
        );

        let ctx = dbg.anomaly().expect("anomaly should be captured");
        assert_eq!(ctx.before, Some(f1));
        assert_eq!(ctx.trigger, f2);
        assert_eq!(ctx.after, Some(f3));

        // Pausing inspection must not change app_clock or overwrite the snapshot.
        dbg.pause_inspection();
        assert!(dbg.is_paused());
        let app_clock_after_pause = app_clock + 48_000;
        let _f4 = dbg.record(
            4,
            app_clock_after_pause,
            FrameStages {
                layout: StageTiming::Measured(6_000),
                draw: StageTiming::Measured(6_000),
                dma: StageTiming::Measured(2_000),
            },
        );
        let frozen = dbg.anomaly().expect("frozen anomaly should remain");
        assert_eq!(frozen.trigger, f2);
        assert_eq!(app_clock_after_pause, app_clock + 48_000);
    }

    #[test]
    fn ring_buffer_keeps_fixed_capacity_under_continuous_frames() {
        let mut dbg = FrameDebugger::new(4, 16_666, 8_000);
        for i in 0..100u64 {
            dbg.record(
                i,
                i * 1_000,
                FrameStages {
                    layout: StageTiming::Skipped,
                    draw: StageTiming::Measured(500),
                    dma: StageTiming::Measured(500),
                },
            );
            assert_eq!(dbg.capacity(), 4);
            assert!(dbg.len() <= 4);
        }
        let ids: Vec<u64> = dbg.recent().into_iter().map(|r| r.frame_id).collect();
        assert_eq!(ids, vec![96, 97, 98, 99]);
    }
}
