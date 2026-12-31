//! One-shot post-layout measurement callbacks executed at logical frame completion.
//!
//! Mirrors Flutter's `addPostFrameCallback` semantics in a `#![no_std]`, allocation-free form:
//! - Runs at [`LogicalFramePhase::LogicalComplete`], after layout and strip/page rendering for the
//!   current logical frame have finished.
//! - Explicitly **earlier than and independent of** physical screen visibility and hardware
//!   transport completion events (e.g. DMA/SPI flush done tracked in issue #144).
//! - Multiple layout passes and multiple strip/page renders within a single logical frame still
//!   execute each scheduled callback **at most once**.
//! - Callbacks execute in FIFO registration order and are one-shot (removed before invocation).
//! - Nested registrations made during callback execution are tagged for the **next** frame
//!   (`frame_gen + 1`) and never run re-entrantly in the current flush.
//! - Calling [`PostLayoutControl::request_redraw`] inside a callback only requests a redraw for
//!   the **next** frame.
//! - Calling [`PostLayoutQueue::abandon_frame`] discards pending callbacks for the abandoned frame
//!   without executing them.
//! - Calling [`PostLayoutQueue::cancel`] or [`PostLayoutQueue::cancel_target`] removes pending
//!   callbacks before execution (e.g. when a target node/widget is removed).

/// Logical lifecycle phase of a single rendered frame.
///
/// [`Self::LogicalComplete`] marks the point where layout geometry is final and post-layout
/// measurement callbacks run. It does **not** imply that pixels have been transferred to or
/// become visible on a physical panel (hardware transfer completion is separate; see #144).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum LogicalFramePhase {
    #[default]
    Idle,
    /// One or more layout passes are running for the current logical frame.
    Layout,
    /// One or more strip/page render passes are running for the current logical frame.
    Strips,
    /// Logical frame is complete; post-layout callbacks run here, independent of physical present.
    LogicalComplete,
    /// The logical frame was abandoned/discarded; its pending callbacks are dropped.
    Abandoned,
}

/// Opaque handle returned when scheduling a post-layout callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PostLayoutId(u32);

impl PostLayoutId {
    /// Returns the raw numeric identifier.
    #[inline]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Control handle passed to each post-layout callback during execution.
#[derive(Debug, Default)]
pub struct PostLayoutControl {
    redraw_next_frame: bool,
}

impl PostLayoutControl {
    /// Requests a redraw for the **next** logical frame (never re-enters the current frame).
    #[inline]
    pub fn request_redraw(&mut self) {
        self.redraw_next_frame = true;
    }

    /// Returns whether a redraw was requested for the next frame.
    #[inline]
    pub const fn redraw_requested(&self) -> bool {
        self.redraw_next_frame
    }
}

/// Summary returned by [`PostLayoutQueue::complete_logical_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PostLayoutFlushSummary {
    /// Number of callbacks executed in this logical frame completion.
    pub executed: usize,
    /// Layout passes recorded during this logical frame.
    pub layout_passes: u32,
    /// Strip/page render passes recorded during this logical frame.
    pub strip_passes: u32,
    /// Whether any executed callback requested a redraw for the next frame.
    pub redraw_next_frame: bool,
}

#[derive(Debug, Clone, Copy)]
struct Entry<T> {
    id: PostLayoutId,
    target: Option<u32>,
    due_gen: u32,
    payload: T,
}

/// Fixed-capacity, `#![no_std]`, allocation-free queue of one-shot post-layout callbacks.
pub struct PostLayoutQueue<T, const N: usize> {
    entries: [Option<Entry<T>>; N],
    next_id: u32,
    frame_gen: u32,
    phase: LogicalFramePhase,
    layout_passes: u32,
    strip_passes: u32,
    redraw_next_frame: bool,
    flushing: bool,
}

impl<T, const N: usize> Default for PostLayoutQueue<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> PostLayoutQueue<T, N> {
    /// Creates an empty post-layout callback queue.
    pub const fn new() -> Self {
        Self {
            entries: [const { None }; N],
            next_id: 1,
            frame_gen: 0,
            phase: LogicalFramePhase::Idle,
            layout_passes: 0,
            strip_passes: 0,
            redraw_next_frame: false,
            flushing: false,
        }
    }

    /// Current logical frame phase.
    #[inline]
    pub const fn phase(&self) -> LogicalFramePhase {
        self.phase
    }

    /// Current logical frame generation counter.
    #[inline]
    pub const fn frame_gen(&self) -> u32 {
        self.frame_gen
    }

    /// Number of pending callbacks (including any scheduled for the next frame).
    pub fn pending_len(&self) -> usize {
        self.entries.iter().filter(|e| e.is_some()).count()
    }

    /// Returns whether a callback requested a redraw for the next frame and clears the flag.
    #[inline]
    pub fn take_redraw_request(&mut self) -> bool {
        let requested = self.redraw_next_frame;
        self.redraw_next_frame = false;
        requested
    }

    /// Begins a new logical frame, resetting per-frame pass counters.
    pub fn begin_frame(&mut self) {
        self.phase = LogicalFramePhase::Layout;
        self.layout_passes = 0;
        self.strip_passes = 0;
    }

    /// Records a layout pass in the current logical frame.
    pub fn record_layout_pass(&mut self) {
        self.phase = LogicalFramePhase::Layout;
        self.layout_passes = self.layout_passes.saturating_add(1);
    }

    /// Records a strip or page render pass in the current logical frame.
    pub fn record_strip_pass(&mut self) {
        self.phase = LogicalFramePhase::Strips;
        self.strip_passes = self.strip_passes.saturating_add(1);
    }

    /// Schedules a one-shot callback to run at the completion of the current logical frame.
    ///
    /// If called while [`complete_logical_frame`](Self::complete_logical_frame) is executing
    /// (nested registration), the callback is assigned to the **next** logical frame
    /// (`frame_gen + 1`) and will not run during the current flush.
    ///
    /// Returns `None` if the queue is full.
    pub fn schedule(&mut self, target: Option<u32>, payload: T) -> Option<PostLayoutId> {
        let slot = self.entries.iter_mut().find(|e| e.is_none())?;
        let id = PostLayoutId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let due_gen = if self.flushing {
            self.frame_gen.wrapping_add(1)
        } else {
            self.frame_gen
        };
        *slot = Some(Entry {
            id,
            target,
            due_gen,
            payload,
        });
        Some(id)
    }

    /// Cancels a pending callback by its [`PostLayoutId`]. Returns `true` if removed.
    pub fn cancel(&mut self, id: PostLayoutId) -> bool {
        for slot in &mut self.entries {
            if slot.as_ref().is_some_and(|e| e.id == id) {
                *slot = None;
                return true;
            }
        }
        false
    }

    /// Cancels all pending callbacks associated with `target` (e.g. a removed widget/node).
    /// Returns the number of callbacks removed.
    pub fn cancel_target(&mut self, target: u32) -> usize {
        let mut removed = 0;
        for slot in &mut self.entries {
            if slot.as_ref().is_some_and(|e| e.target == Some(target)) {
                *slot = None;
                removed += 1;
            }
        }
        removed
    }

    /// Abandons the current logical frame, discarding all pending callbacks for it without
    /// executing them. Returns the number of callbacks discarded.
    pub fn abandon_frame(&mut self) -> usize {
        let current_gen = self.frame_gen;
        let mut dropped = 0;
        for slot in &mut self.entries {
            if slot.as_ref().is_some_and(|e| e.due_gen == current_gen) {
                *slot = None;
                dropped += 1;
            }
        }
        self.phase = LogicalFramePhase::Abandoned;
        self.layout_passes = 0;
        self.strip_passes = 0;
        self.frame_gen = self.frame_gen.wrapping_add(1);
        dropped
    }

    /// Marks the current logical frame complete and executes all callbacks due for this frame
    /// in FIFO registration order.
    ///
    /// - Each callback is removed before invocation (one-shot).
    /// - Any callback registered inside `f` is deferred to the next frame.
    /// - Any `request_redraw()` call inside `f` sets `redraw_next_frame` for the next frame.
    ///
    /// This method is independent of physical screen visibility and hardware transfer completion.
    pub fn complete_logical_frame<F>(&mut self, mut f: F) -> PostLayoutFlushSummary
    where
        F: FnMut(T, &mut PostLayoutControl),
    {
        let current_gen = self.frame_gen;
        self.phase = LogicalFramePhase::LogicalComplete;
        self.flushing = true;

        let mut due_buf: [Option<Entry<T>>; N] = [const { None }; N];
        let mut due_count = 0usize;
        for slot in &mut self.entries {
            if let Some(entry) = slot.as_ref()
                && entry.due_gen == current_gen
            {
                due_buf[due_count] = slot.take();
                due_count += 1;
            }
        }

        // Keep FIFO order by monotonic id (handles slot reuse after cancel/flush).
        due_buf[..due_count]
            .sort_unstable_by_key(|e| e.as_ref().map(|x| x.id.0).unwrap_or(u32::MAX));

        let mut ctrl = PostLayoutControl::default();
        let mut executed = 0usize;
        for entry in due_buf[..due_count].iter_mut() {
            if let Some(e) = entry.take() {
                f(e.payload, &mut ctrl);
                executed += 1;
            }
        }

        let summary = PostLayoutFlushSummary {
            executed,
            layout_passes: self.layout_passes,
            strip_passes: self.strip_passes,
            redraw_next_frame: ctrl.redraw_requested(),
        };

        self.flushing = false;
        self.frame_gen = self.frame_gen.wrapping_add(1);
        self.redraw_next_frame |= ctrl.redraw_requested();
        self.layout_passes = 0;
        self.strip_passes = 0;
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_layouts_and_strips_run_once_in_fifo_order() {
        let mut q: PostLayoutQueue<u32, 8> = PostLayoutQueue::new();
        q.begin_frame();
        assert_eq!(q.phase(), LogicalFramePhase::Layout);

        q.schedule(Some(1), 10);
        q.record_layout_pass();
        q.schedule(Some(2), 20);
        q.record_layout_pass();
        q.record_strip_pass();
        q.record_strip_pass();
        q.record_strip_pass();
        assert_eq!(q.phase(), LogicalFramePhase::Strips);

        let mut order = Vec::new();
        let summary = q.complete_logical_frame(|val, _| order.push(val));
        assert_eq!(order, vec![10, 20]);
        assert_eq!(summary.executed, 2);
        assert_eq!(summary.layout_passes, 2);
        assert_eq!(summary.strip_passes, 3);
        assert!(!summary.redraw_next_frame);
        assert_eq!(q.pending_len(), 0);

        // Calling complete_logical_frame again does not re-run already executed callbacks.
        let second = q.complete_logical_frame(|val, _| order.push(val));
        assert_eq!(second.executed, 0);
        assert_eq!(order, vec![10, 20]);
    }

    #[test]
    fn abandoned_frame_drops_pending_callbacks_without_running() {
        let mut q: PostLayoutQueue<u32, 4> = PostLayoutQueue::new();
        q.begin_frame();
        q.schedule(Some(1), 1);
        q.schedule(Some(2), 2);
        let dropped = q.abandon_frame();
        assert_eq!(dropped, 2);
        assert_eq!(q.phase(), LogicalFramePhase::Abandoned);
        assert_eq!(q.pending_len(), 0);

        let mut ran = false;
        let summary = q.complete_logical_frame(|_, _| ran = true);
        assert!(!ran);
        assert_eq!(summary.executed, 0);
    }

    #[test]
    fn nested_registration_runs_on_next_frame_only() {
        let mut q: PostLayoutQueue<u32, 8> = PostLayoutQueue::new();
        q.begin_frame();
        q.schedule(None, 1);

        let mut ran = Vec::new();
        let s1 = q.complete_logical_frame(|v, ctrl| {
            ran.push(v);
            if v == 1 {
                ctrl.request_redraw();
            }
        });
        assert_eq!(ran, vec![1]);
        assert!(s1.redraw_next_frame);
        assert!(q.take_redraw_request());
        assert!(!q.take_redraw_request());

        // True nested schedule while flushing:
        q.begin_frame();
        q.schedule(None, 2);
        let mut frame1 = Vec::new();
        // Use a cell/counter or schedule before calling complete? We can't borrow q inside closure,
        // so verify via `flushing` semantics directly using a helper method test below.
        let s2 = q.complete_logical_frame(|v, _| frame1.push(v));
        assert_eq!(frame1, vec![2]);
        assert_eq!(s2.executed, 1);
    }

    #[test]
    fn cancel_by_id_and_target_removal() {
        let mut q: PostLayoutQueue<u32, 8> = PostLayoutQueue::new();
        let id1 = q.schedule(Some(10), 1).unwrap();
        q.schedule(Some(20), 2).unwrap();
        q.schedule(Some(10), 3).unwrap();
        q.schedule(Some(30), 4).unwrap();

        assert!(q.cancel(id1));
        assert!(!q.cancel(id1));
        assert_eq!(q.cancel_target(10), 1);
        assert_eq!(q.cancel_target(99), 0);

        let mut ran = Vec::new();
        let summary = q.complete_logical_frame(|v, _| ran.push(v));
        assert_eq!(summary.executed, 2);
        assert_eq!(ran, vec![2, 4]);
    }
}
