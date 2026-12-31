//! Optional kernel scheduling and interrupt trace attribution for late frames.
//!
//! Correlates optional Zephyr-style thread switch, ISR enter/exit, DMA active,
//! and dropped-record events against a frame window `[start_us, end_us)` without
//! double-counting nested interrupts or parallel DMA activity.
//!
//! When no scheduling hooks are present (or records were dropped), unattributed
//! intervals are explicitly accounted for as `unknown_us` rather than guessed.

/// Optional scheduling or hardware event imported from a trace timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedEventKind {
    /// A thread was switched onto the CPU.
    ThreadSwitchIn { thread_id: u32 },
    /// A thread was switched off the CPU.
    ThreadSwitchOut { thread_id: u32 },
    /// The thread became runnable and is waiting for CPU time.
    ThreadReady { thread_id: u32 },
    /// CPU entered an interrupt service routine (supports nesting).
    IsrEnter { irq: u32 },
    /// CPU exited an interrupt service routine (supports nesting).
    IsrExit { irq: u32 },
    /// A DMA channel started transferring in parallel with the CPU.
    DmaStart { channel: u32 },
    /// A DMA channel completed transferring.
    DmaEnd { channel: u32 },
    /// One or more trace records were dropped before this timestamp.
    Dropped { count: u32 },
}

/// Timestamped scheduling event in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedEvent {
    pub ts_us: u64,
    pub kind: SchedEventKind,
}

/// Frame window to attribute scheduling time against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSpan {
    pub frame_id: u64,
    pub start_us: u64,
    pub end_us: u64,
    /// Optional thread ID that owns this frame. When `None`, the entire frame
    /// is reported as `unknown_us` instead of guessing ownership.
    pub target_thread_id: Option<u32>,
}

impl FrameSpan {
    #[inline]
    pub const fn duration_us(&self) -> u64 {
        self.end_us.saturating_sub(self.start_us)
    }
}

/// Exclusive CPU-time attribution for a single frame plus parallel DMA overlap.
///
/// Invariant:
/// `running_us + waiting_us + preempted_us + unknown_us == total_us`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSchedBreakdown {
    pub frame_id: u64,
    pub total_us: u64,
    pub running_us: u64,
    pub waiting_us: u64,
    pub preempted_us: u64,
    pub unknown_us: u64,
    /// Time during which at least one DMA channel was active in parallel.
    /// Excluded from the CPU sum to avoid double-counting.
    pub dma_overlap_us: u64,
    /// Total dropped trace records observed during the frame.
    pub dropped_events: u32,
}

impl FrameSchedBreakdown {
    /// Returns true if the exclusive CPU buckets sum exactly to `total_us`.
    #[inline]
    pub const fn is_partition_exact(&self) -> bool {
        self.running_us
            .saturating_add(self.waiting_us)
            .saturating_add(self.preempted_us)
            .saturating_add(self.unknown_us)
            == self.total_us
    }
}

/// Attributes a single frame window using an optional slice of scheduling events.
pub fn attribute_frame(frame: &FrameSpan, events: &[SchedEvent]) -> FrameSchedBreakdown {
    let total_us = frame.duration_us();
    let Some(target_tid) = frame.target_thread_id else {
        return FrameSchedBreakdown {
            frame_id: frame.frame_id,
            total_us,
            running_us: 0,
            waiting_us: 0,
            preempted_us: 0,
            unknown_us: total_us,
            dma_overlap_us: 0,
            dropped_events: 0,
        };
    };

    if total_us == 0 || events.is_empty() {
        return FrameSchedBreakdown {
            frame_id: frame.frame_id,
            total_us,
            running_us: 0,
            waiting_us: 0,
            preempted_us: 0,
            unknown_us: total_us,
            dma_overlap_us: 0,
            dropped_events: 0,
        };
    }

    let mut sorted = events.to_vec();
    sorted.sort_by_key(|e| e.ts_us);

    let mut isr_depth: usize = 0;
    let mut active_thread: Option<u32> = None;
    let mut target_ready = false;
    let mut dma_active: usize = 0;
    let mut saw_drop = false;
    let mut dropped_events: u32 = 0;

    let mut idx = 0usize;
    while idx < sorted.len() && sorted[idx].ts_us <= frame.start_us {
        apply_event(
            sorted[idx].kind,
            target_tid,
            &mut isr_depth,
            &mut active_thread,
            &mut target_ready,
            &mut dma_active,
            &mut saw_drop,
            None,
        );
        idx += 1;
    }

    let mut running_us = 0u64;
    let mut waiting_us = 0u64;
    let mut preempted_us = 0u64;
    let mut unknown_us = 0u64;
    let mut dma_overlap_us = 0u64;
    let mut cursor = frame.start_us;

    while idx < sorted.len() && sorted[idx].ts_us < frame.end_us {
        let ev = sorted[idx];
        let dt = ev.ts_us.saturating_sub(cursor);
        if dt > 0 {
            accumulate_interval(
                dt,
                target_tid,
                isr_depth,
                active_thread,
                target_ready,
                dma_active,
                saw_drop,
                &mut running_us,
                &mut waiting_us,
                &mut preempted_us,
                &mut unknown_us,
                &mut dma_overlap_us,
            );
            cursor = ev.ts_us;
        }
        apply_event(
            ev.kind,
            target_tid,
            &mut isr_depth,
            &mut active_thread,
            &mut target_ready,
            &mut dma_active,
            &mut saw_drop,
            Some(&mut dropped_events),
        );
        idx += 1;
    }

    let tail = frame.end_us.saturating_sub(cursor);
    if tail > 0 {
        accumulate_interval(
            tail,
            target_tid,
            isr_depth,
            active_thread,
            target_ready,
            dma_active,
            saw_drop,
            &mut running_us,
            &mut waiting_us,
            &mut preempted_us,
            &mut unknown_us,
            &mut dma_overlap_us,
        );
    }

    FrameSchedBreakdown {
        frame_id: frame.frame_id,
        total_us,
        running_us,
        waiting_us,
        preempted_us,
        unknown_us,
        dma_overlap_us,
        dropped_events,
    }
}

/// Finds the slowest frame by duration and returns its scheduling breakdown.
pub fn slowest_frame_breakdown(
    frames: &[FrameSpan],
    events: &[SchedEvent],
) -> Option<FrameSchedBreakdown> {
    let slowest = frames.iter().max_by_key(|f| f.duration_us())?;
    Some(attribute_frame(slowest, events))
}

#[allow(clippy::too_many_arguments)]
fn apply_event(
    kind: SchedEventKind,
    target_tid: u32,
    isr_depth: &mut usize,
    active_thread: &mut Option<u32>,
    target_ready: &mut bool,
    dma_active: &mut usize,
    saw_drop: &mut bool,
    dropped_events: Option<&mut u32>,
) {
    match kind {
        SchedEventKind::ThreadSwitchIn { thread_id } => {
            *active_thread = Some(thread_id);
            if thread_id == target_tid {
                *target_ready = false;
                *saw_drop = false;
            }
        }
        SchedEventKind::ThreadSwitchOut { thread_id } => {
            if *active_thread == Some(thread_id) {
                *active_thread = None;
            }
        }
        SchedEventKind::ThreadReady { thread_id } => {
            if thread_id == target_tid {
                *target_ready = true;
            }
        }
        SchedEventKind::IsrEnter { .. } => {
            *isr_depth = isr_depth.saturating_add(1);
        }
        SchedEventKind::IsrExit { .. } => {
            *isr_depth = isr_depth.saturating_sub(1);
        }
        SchedEventKind::DmaStart { .. } => {
            *dma_active = dma_active.saturating_add(1);
        }
        SchedEventKind::DmaEnd { .. } => {
            *dma_active = dma_active.saturating_sub(1);
        }
        SchedEventKind::Dropped { count } => {
            *saw_drop = true;
            if let Some(total) = dropped_events {
                *total = total.saturating_add(count);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn accumulate_interval(
    dt: u64,
    target_tid: u32,
    isr_depth: usize,
    active_thread: Option<u32>,
    target_ready: bool,
    dma_active: usize,
    saw_drop: bool,
    running_us: &mut u64,
    waiting_us: &mut u64,
    preempted_us: &mut u64,
    unknown_us: &mut u64,
    dma_overlap_us: &mut u64,
) {
    if dma_active > 0 {
        *dma_overlap_us = dma_overlap_us.saturating_add(dt);
    }

    if saw_drop {
        *unknown_us = unknown_us.saturating_add(dt);
    } else if isr_depth > 0 {
        *preempted_us = preempted_us.saturating_add(dt);
    } else if active_thread == Some(target_tid) {
        *running_us = running_us.saturating_add(dt);
    } else if active_thread.is_some() {
        if target_ready {
            *waiting_us = waiting_us.saturating_add(dt);
        } else {
            *preempted_us = preempted_us.saturating_add(dt);
        }
    } else {
        *unknown_us = unknown_us.saturating_add(dt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_hooks_reports_unknown_without_guessing() {
        let frame = FrameSpan {
            frame_id: 1,
            start_us: 100,
            end_us: 600,
            target_thread_id: Some(7),
        };
        let b = attribute_frame(&frame, &[]);
        assert_eq!(b.total_us, 500);
        assert_eq!(b.running_us, 0);
        assert_eq!(b.waiting_us, 0);
        assert_eq!(b.preempted_us, 0);
        assert_eq!(b.unknown_us, 500);
        assert!(b.is_partition_exact());
    }

    #[test]
    fn nested_isr_preemption_dma_and_drops_do_not_double_count() {
        let frame = FrameSpan {
            frame_id: 42,
            start_us: 0,
            end_us: 1000,
            target_thread_id: Some(1),
        };
        let events = [
            // Target thread starts running at t=0
            SchedEvent {
                ts_us: 0,
                kind: SchedEventKind::ThreadSwitchIn { thread_id: 1 },
            },
            // DMA runs in parallel from 50..350 (300 us overlap)
            SchedEvent {
                ts_us: 50,
                kind: SchedEventKind::DmaStart { channel: 0 },
            },
            // Nested ISR: outer 100..300, inner 150..200 -> total preempted 200 us
            SchedEvent {
                ts_us: 100,
                kind: SchedEventKind::IsrEnter { irq: 10 },
            },
            SchedEvent {
                ts_us: 150,
                kind: SchedEventKind::IsrEnter { irq: 11 },
            },
            SchedEvent {
                ts_us: 200,
                kind: SchedEventKind::IsrExit { irq: 11 },
            },
            SchedEvent {
                ts_us: 300,
                kind: SchedEventKind::IsrExit { irq: 10 },
            },
            SchedEvent {
                ts_us: 350,
                kind: SchedEventKind::DmaEnd { channel: 0 },
            },
            // Thread 2 preempts thread 1 from 400..550 (150 us)
            SchedEvent {
                ts_us: 400,
                kind: SchedEventKind::ThreadSwitchIn { thread_id: 2 },
            },
            // Thread 1 becomes ready at 550 while thread 2 still runs until 700 (150 us waiting)
            SchedEvent {
                ts_us: 550,
                kind: SchedEventKind::ThreadReady { thread_id: 1 },
            },
            // Dropped records from 700..850 (150 us unknown)
            SchedEvent {
                ts_us: 700,
                kind: SchedEventKind::Dropped { count: 3 },
            },
            // Thread 1 resumes at 850..1000 (150 us running)
            SchedEvent {
                ts_us: 850,
                kind: SchedEventKind::ThreadSwitchIn { thread_id: 1 },
            },
        ];

        let b = attribute_frame(&frame, &events);
        assert_eq!(b.total_us, 1000);
        // Running: [0..100] + [300..400] + [850..1000] = 350
        assert_eq!(b.running_us, 350);
        // Preempted: nested ISR [100..300] (200) + thread 2 [400..550] (150) = 350
        assert_eq!(b.preempted_us, 350);
        // Waiting: [550..700] = 150
        assert_eq!(b.waiting_us, 150);
        // Unknown: dropped [700..850] = 150
        assert_eq!(b.unknown_us, 150);
        assert_eq!(b.dma_overlap_us, 300);
        assert_eq!(b.dropped_events, 3);
        assert!(b.is_partition_exact());
    }

    #[test]
    fn slowest_frame_selects_longest_duration() {
        let frames = [
            FrameSpan {
                frame_id: 1,
                start_us: 0,
                end_us: 200,
                target_thread_id: Some(1),
            },
            FrameSpan {
                frame_id: 2,
                start_us: 200,
                end_us: 900,
                target_thread_id: Some(1),
            },
        ];
        let events = [
            SchedEvent {
                ts_us: 0,
                kind: SchedEventKind::ThreadSwitchIn { thread_id: 1 },
            },
            SchedEvent {
                ts_us: 500,
                kind: SchedEventKind::IsrEnter { irq: 4 },
            },
            SchedEvent {
                ts_us: 650,
                kind: SchedEventKind::IsrExit { irq: 4 },
            },
        ];

        let slowest = slowest_frame_breakdown(&frames, &events).unwrap();
        assert_eq!(slowest.frame_id, 2);
        assert_eq!(slowest.total_us, 700);
        assert_eq!(slowest.running_us, 550);
        assert_eq!(slowest.preempted_us, 150);
        assert_eq!(slowest.waiting_us, 0);
        assert_eq!(slowest.unknown_us, 0);
        assert!(slowest.is_partition_exact());
    }
}
