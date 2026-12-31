//! Fixed-capacity, allocation-free frame trace buffer and timing statistics.
//!
//! Records per-frame monotonic timestamps (`frame_id`, [`TraceStage`], `timestamp_us`, `arg`)
//! without heap allocation or host dependencies. The buffer can be disabled at runtime and
//! exported out-of-frame as CSV via [`core::fmt::Write`].

use core::fmt;

/// Pipeline stage recorded in a [`TraceEvent`].
///
/// Explicitly separates software submission (`Submit`), bus/DMA completion (`TransferComplete`),
/// and physical display visibility (`PanelVisible`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum TraceStage {
    InputStart,
    InputEnd,
    DrawStart,
    DrawEnd,
    DmaWaitStart,
    DmaWaitEnd,
    /// Software handed pixels/commands to the display sink or DMA controller.
    Submit,
    /// DMA or bus transfer completed.
    TransferComplete,
    /// Frame became physically visible on the panel (e.g. TE/vsync or optical sensor marker).
    PanelVisible,
}

impl TraceStage {
    /// Returns a stable CSV stage name.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InputStart => "input_start",
            Self::InputEnd => "input_end",
            Self::DrawStart => "draw_start",
            Self::DrawEnd => "draw_end",
            Self::DmaWaitStart => "dma_wait_start",
            Self::DmaWaitEnd => "dma_wait_end",
            Self::Submit => "submit",
            Self::TransferComplete => "transfer_complete",
            Self::PanelVisible => "panel_visible",
        }
    }
}

/// A single monotonic trace sample bound to a `frame_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct TraceEvent {
    pub frame_id: u32,
    pub stage: TraceStage,
    pub timestamp_us: u64,
    pub arg: u32,
}

impl TraceEvent {
    /// Creates a new trace event.
    #[inline]
    pub const fn new(frame_id: u32, stage: TraceStage, timestamp_us: u64, arg: u32) -> Self {
        Self {
            frame_id,
            stage,
            timestamp_us,
            arg,
        }
    }
}

/// Fixed-capacity frame trace buffer with enable toggle and drop counter.
pub struct FrameTraceBuffer<const N: usize> {
    events: [Option<TraceEvent>; N],
    len: usize,
    dropped: u32,
    enabled: bool,
}

impl<const N: usize> Default for FrameTraceBuffer<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> FrameTraceBuffer<N> {
    /// Creates an enabled empty trace buffer.
    pub const fn new() -> Self {
        Self {
            events: [None; N],
            len: 0,
            dropped: 0,
            enabled: true,
        }
    }

    /// Creates a disabled empty trace buffer (zero-cost when inactive).
    pub const fn disabled() -> Self {
        Self {
            events: [None; N],
            len: 0,
            dropped: 0,
            enabled: false,
        }
    }

    /// Enables or disables event recording.
    #[inline]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Returns whether recording is currently enabled.
    #[inline]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Clears recorded events and resets the drop counter.
    pub fn clear(&mut self) {
        self.len = 0;
        self.dropped = 0;
    }

    /// Number of recorded events currently stored.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if no events are currently stored.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of events dropped because the fixed-capacity buffer was full.
    #[inline]
    pub const fn dropped(&self) -> u32 {
        self.dropped
    }

    /// Records a single trace event if enabled.
    ///
    /// When the buffer is full, increments [`Self::dropped`] and returns `false`.
    #[inline]
    pub fn record(&mut self, event: TraceEvent) -> bool {
        if !self.enabled {
            return false;
        }
        if self.len >= N {
            self.dropped = self.dropped.saturating_add(1);
            return false;
        }
        self.events[self.len] = Some(event);
        self.len += 1;
        true
    }

    /// Convenience helper to record a stage timestamp without extra payload.
    #[inline]
    pub fn mark(&mut self, frame_id: u32, stage: TraceStage, timestamp_us: u64) -> bool {
        self.record(TraceEvent::new(frame_id, stage, timestamp_us, 0))
    }

    /// Returns the event at index `idx` if present.
    #[inline]
    pub fn get(&self, idx: usize) -> Option<TraceEvent> {
        if idx < self.len {
            self.events[idx]
        } else {
            None
        }
    }

    /// Copies recorded events into `out` and returns the number copied.
    pub fn copy_into(&self, out: &mut [TraceEvent]) -> usize {
        let count = self.len.min(out.len());
        for (dst, slot) in out.iter_mut().zip(self.events.iter().take(count)) {
            if let Some(ev) = slot {
                *dst = *ev;
            }
        }
        count
    }

    /// Exports buffered events as CSV (header + rows) to any [`core::fmt::Write`] sink.
    pub fn export_csv<W: fmt::Write>(&self, out: &mut W) -> fmt::Result {
        writeln!(out, "frame_id,stage,timestamp_us,arg")?;
        for ev in self.events.iter().take(self.len).flatten() {
            writeln!(
                out,
                "{},{},{},{}",
                ev.frame_id,
                ev.stage.as_str(),
                ev.timestamp_us,
                ev.arg
            )?;
        }
        Ok(())
    }
}

/// Non-overlapping timing breakdown for a single `frame_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FrameTiming {
    pub frame_id: u32,
    pub input_us: u64,
    pub draw_us: u64,
    pub dma_wait_us: u64,
    /// Elapsed microseconds from frame start to [`TraceStage::Submit`].
    pub submit_us: u64,
    /// Elapsed microseconds from frame start to [`TraceStage::TransferComplete`].
    pub transfer_complete_us: u64,
    /// Elapsed microseconds from frame start to [`TraceStage::PanelVisible`].
    pub panel_visible_us: u64,
    /// Overlap between CPU draw interval and DMA wait interval (never double-counted).
    pub cpu_dma_overlap_us: u64,
    /// Total non-double-counted wall time from earliest to latest event in this frame.
    pub total_wall_us: u64,
}

#[inline]
fn interval_overlap(a0: u64, a1: u64, b0: u64, b1: u64) -> u64 {
    let start = if a0 > b0 { a0 } else { b0 };
    let end = if a1 < b1 { a1 } else { b1 };
    end.saturating_sub(start)
}

/// Summarizes timing intervals for a single `frame_id` from a slice of events.
///
/// Explicitly tracks CPU/DMA overlap via [`FrameTiming::cpu_dma_overlap_us`] and computes
/// [`FrameTiming::total_wall_us`] as the frame span rather than summing overlapping stages.
pub fn summarize_frame(events: &[TraceEvent], frame_id: u32) -> Option<FrameTiming> {
    let mut min_ts: Option<u64> = None;
    let mut max_ts: Option<u64> = None;

    let mut input_start: Option<u64> = None;
    let mut input_end: Option<u64> = None;
    let mut draw_start: Option<u64> = None;
    let mut draw_end: Option<u64> = None;
    let mut dma_start: Option<u64> = None;
    let mut dma_end: Option<u64> = None;
    let mut submit_ts: Option<u64> = None;
    let mut transfer_ts: Option<u64> = None;
    let mut visible_ts: Option<u64> = None;

    for ev in events {
        if ev.frame_id != frame_id {
            continue;
        }
        let ts = ev.timestamp_us;
        min_ts = Some(match min_ts {
            Some(m) if m < ts => m,
            _ => ts,
        });
        max_ts = Some(match max_ts {
            Some(m) if m > ts => m,
            _ => ts,
        });
        match ev.stage {
            TraceStage::InputStart => input_start = Some(ts),
            TraceStage::InputEnd => input_end = Some(ts),
            TraceStage::DrawStart => draw_start = Some(ts),
            TraceStage::DrawEnd => draw_end = Some(ts),
            TraceStage::DmaWaitStart => dma_start = Some(ts),
            TraceStage::DmaWaitEnd => dma_end = Some(ts),
            TraceStage::Submit => submit_ts = Some(ts),
            TraceStage::TransferComplete => transfer_ts = Some(ts),
            TraceStage::PanelVisible => visible_ts = Some(ts),
        }
    }

    let start = min_ts?;
    let end = max_ts?;

    let input_us = match (input_start, input_end) {
        (Some(a), Some(b)) => b.saturating_sub(a),
        _ => 0,
    };
    let draw_us = match (draw_start, draw_end) {
        (Some(a), Some(b)) => b.saturating_sub(a),
        _ => 0,
    };
    let dma_wait_us = match (dma_start, dma_end) {
        (Some(a), Some(b)) => b.saturating_sub(a),
        _ => 0,
    };
    let cpu_dma_overlap_us = match (draw_start, draw_end, dma_start, dma_end) {
        (Some(d0), Some(d1), Some(m0), Some(m1)) => interval_overlap(d0, d1, m0, m1),
        _ => 0,
    };

    Some(FrameTiming {
        frame_id,
        input_us,
        draw_us,
        dma_wait_us,
        submit_us: submit_ts.map_or(0, |t| t.saturating_sub(start)),
        transfer_complete_us: transfer_ts.map_or(0, |t| t.saturating_sub(start)),
        panel_visible_us: visible_ts.map_or(0, |t| t.saturating_sub(start)),
        cpu_dma_overlap_us,
        total_wall_us: end.saturating_sub(start),
    })
}

/// Summary percentiles and budget adherence for a collection of latency samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LatencySummary {
    pub sample_count: usize,
    pub dropped_count: u32,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub over_budget_count: usize,
    pub budget_us: u64,
}

impl LatencySummary {
    /// Returns the fraction of samples exceeding `budget_us` in basis points (`0..=10000`).
    #[inline]
    pub const fn over_budget_ratio_bps(&self) -> u32 {
        if self.sample_count == 0 {
            return 0;
        }
        ((self.over_budget_count as u64 * 10_000) / self.sample_count as u64) as u32
    }
}

/// Sorts `samples_us` in place and computes nearest-rank P50/P95/P99 and over-budget count.
pub fn compute_latency_summary(
    samples_us: &mut [u64],
    budget_us: u64,
    dropped_count: u32,
) -> LatencySummary {
    let n = samples_us.len();
    if n == 0 {
        return LatencySummary {
            sample_count: 0,
            dropped_count,
            p50_us: 0,
            p95_us: 0,
            p99_us: 0,
            over_budget_count: 0,
            budget_us,
        };
    }

    // Simple allocation-free insertion sort suitable for small fixed sample buffers.
    for i in 1..n {
        let key = samples_us[i];
        let mut j = i;
        while j > 0 && samples_us[j - 1] > key {
            samples_us[j] = samples_us[j - 1];
            j -= 1;
        }
        samples_us[j] = key;
    }

    let over_budget_count = samples_us.iter().filter(|&&v| v > budget_us).count();
    let pct = |p: usize| -> u64 {
        let idx = ((n.saturating_mul(p)).div_ceil(100)).saturating_sub(1);
        samples_us[idx.min(n - 1)]
    };

    LatencySummary {
        sample_count: n,
        dropped_count,
        p50_us: pct(50),
        p95_us: pct(95),
        p99_us: pct(99),
        over_budget_count,
        budget_us,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_toggle_drop_and_csv_export() {
        let mut buf: FrameTraceBuffer<3> = FrameTraceBuffer::new();
        assert!(buf.is_enabled());
        assert!(buf.mark(1, TraceStage::InputStart, 100));
        assert!(buf.mark(1, TraceStage::DrawStart, 200));
        assert!(buf.mark(1, TraceStage::Submit, 500));
        // Fourth event drops.
        assert!(!buf.mark(1, TraceStage::PanelVisible, 900));
        assert_eq!(buf.len(), 3);
        assert_eq!(buf.dropped(), 1);

        let mut csv = String::new();
        buf.export_csv(&mut csv).unwrap();
        assert!(csv.starts_with("frame_id,stage,timestamp_us,arg\n"));
        assert!(csv.contains("1,input_start,100,0\n"));
        assert!(csv.contains("1,draw_start,200,0\n"));
        assert!(csv.contains("1,submit,500,0\n"));

        buf.set_enabled(false);
        buf.clear();
        assert!(!buf.mark(2, TraceStage::InputStart, 1000));
        assert_eq!(buf.len(), 0);
        assert_eq!(buf.dropped(), 0);
    }

    #[test]
    fn synthetic_cpu_dma_overlap_does_not_double_count() {
        // Frame 7:
        //   input:   0..100  (100 us)
        //   draw:  100..600  (500 us)
        //   dma:   400..900  (500 us) -> overlaps draw on 400..600 (200 us)
        //   submit:       650 (650 us from frame start)
        //   transfer:     900 (900 us from frame start)
        //   panel_visible: 1200 (1200 us from frame start)
        let events = [
            TraceEvent::new(7, TraceStage::InputStart, 0, 0),
            TraceEvent::new(7, TraceStage::InputEnd, 100, 0),
            TraceEvent::new(7, TraceStage::DrawStart, 100, 0),
            TraceEvent::new(7, TraceStage::DmaWaitStart, 400, 0),
            TraceEvent::new(7, TraceStage::DrawEnd, 600, 0),
            TraceEvent::new(7, TraceStage::Submit, 650, 0),
            TraceEvent::new(7, TraceStage::DmaWaitEnd, 900, 0),
            TraceEvent::new(7, TraceStage::TransferComplete, 900, 0),
            TraceEvent::new(7, TraceStage::PanelVisible, 1200, 0),
        ];

        let t = summarize_frame(&events, 7).expect("frame 7 exists");
        assert_eq!(t.input_us, 100);
        assert_eq!(t.draw_us, 500);
        assert_eq!(t.dma_wait_us, 500);
        assert_eq!(t.cpu_dma_overlap_us, 200);
        // Distinct from naive sum (100 + 500 + 500 = 1100 for active work, wall span = 1200).
        assert_eq!(t.submit_us, 650);
        assert_eq!(t.transfer_complete_us, 900);
        assert_eq!(t.panel_visible_us, 1200);
        assert_eq!(t.total_wall_us, 1200);
    }

    #[test]
    fn latency_summary_percentiles_and_over_budget_ratio() {
        let mut samples = [100, 50, 200, 150, 300, 250, 400, 350, 500, 450];
        let s = compute_latency_summary(&mut samples, 300, 2);
        assert_eq!(s.sample_count, 10);
        assert_eq!(s.dropped_count, 2);
        assert_eq!(s.p50_us, 250);
        assert_eq!(s.p95_us, 500);
        assert_eq!(s.p99_us, 500);
        assert_eq!(s.over_budget_count, 4);
        assert_eq!(s.over_budget_ratio_bps(), 4000);
    }
}
