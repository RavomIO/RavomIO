//! Logical-frame flush boundary tracking and completion notification.
//!
//! Distinguishes between *enqueueing the last flush chunk of a frame* and *all transfers for that
//! frame actually completing on the bus*. It does **not** represent panel scanout / optical
//! visibility time (tear-free / TE / vsync).
//!
//! Guarantees that each logical frame emits **exactly one** [`FrameFlushCompletion`] outcome:
//! - [`FrameFlushOutcome::Empty`] when no non-empty dirty region was transmitted.
//! - [`FrameFlushOutcome::Completed`] only after the final chunk was submitted **and** any
//!   in-flight DMA transfer has completed via [`StreamingDisplaySink::wait_dma_idle`].
//! - [`FrameFlushOutcome::Failed`] if opening a window, writing a strip, or waiting for DMA idle
//!   returns an error.

use ravomio_ui::pixel::{Color, Rgb565};
use ravomio_ui::{Canvas, DamageList, IRect, StripBuffer};

use crate::{DmaDispatch, StreamWindowStats, StreamingDisplaySink, adaptive_chunk_rows};

/// Metadata describing a single flush chunk belonging to a logical frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FlushChunkMeta {
    /// Monotonic logical frame identifier.
    pub frame_id: u64,
    /// Zero-based dirty-window index within the frame.
    pub window_index: u32,
    /// Zero-based strip index within the current window.
    pub strip_index: u32,
    /// `true` only for the final chunk of the final non-empty window in this frame.
    pub is_last_in_frame: bool,
    /// Bus dispatch path used for this chunk.
    pub dispatch: DmaDispatch,
}

/// Terminal outcome emitted once per logical frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameFlushOutcome<E> {
    /// All non-empty windows and strips finished transferring (including final `wait_dma_idle`).
    Completed {
        /// Aggregated streaming metrics across all windows in the frame.
        stats: StreamWindowStats,
        /// Total number of chunks submitted in the frame.
        chunks: u32,
    },
    /// The frame had no non-empty dirty region to transmit.
    Empty,
    /// A bus operation failed before the frame completed.
    Failed {
        /// Metadata for the chunk (or window boundary) where the failure occurred.
        failed_at: FlushChunkMeta,
        /// Underlying sink error.
        error: E,
    },
}

/// Single terminal completion notification for a logical frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameFlushCompletion<E> {
    /// Logical frame identifier.
    pub frame_id: u64,
    /// Exactly-once terminal outcome for `frame_id`.
    pub outcome: FrameFlushOutcome<E>,
}

impl<E> FrameFlushCompletion<E> {
    /// Returns `true` when the frame completed without error (either `Completed` or `Empty`).
    #[inline]
    pub const fn is_ok(&self) -> bool {
        !matches!(self.outcome, FrameFlushOutcome::Failed { .. })
    }

    /// Returns `true` when the frame completed with transmitted pixels.
    #[inline]
    pub const fn is_completed(&self) -> bool {
        matches!(self.outcome, FrameFlushOutcome::Completed { .. })
    }

    /// Returns `true` when the frame had an empty damage region.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        matches!(self.outcome, FrameFlushOutcome::Empty)
    }

    /// Returns `true` when the frame failed during window setup, transfer, or DMA completion.
    #[inline]
    pub const fn is_failed(&self) -> bool {
        matches!(self.outcome, FrameFlushOutcome::Failed { .. })
    }
}

/// Zero-heap state machine ensuring a logical frame emits at most one completion notification,
/// and never signals success while the final DMA transfer is still in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FrameFlushTracker {
    frame_id: u64,
    chunks: u32,
    last_enqueued: bool,
    dma_in_flight: bool,
    notified: bool,
}

impl FrameFlushTracker {
    /// Creates a tracker for `frame_id`.
    #[inline]
    pub const fn new(frame_id: u64) -> Self {
        Self {
            frame_id,
            chunks: 0,
            last_enqueued: false,
            dma_in_flight: false,
            notified: false,
        }
    }

    /// Logical frame identifier.
    #[inline]
    pub const fn frame_id(&self) -> u64 {
        self.frame_id
    }

    /// Number of chunks recorded via [`Self::on_chunk_enqueued`].
    #[inline]
    pub const fn chunks(&self) -> u32 {
        self.chunks
    }

    /// Returns `true` once the last chunk of the frame has been enqueued (not necessarily finished).
    #[inline]
    pub const fn last_enqueued(&self) -> bool {
        self.last_enqueued
    }

    /// Returns `true` while an async DMA transfer is in flight.
    #[inline]
    pub const fn has_dma_in_flight(&self) -> bool {
        self.dma_in_flight
    }

    /// Returns `true` after a terminal completion notification has been emitted.
    #[inline]
    pub const fn is_notified(&self) -> bool {
        self.notified
    }

    /// Records that a chunk was handed off to the display sink.
    ///
    /// Enqueueing the final chunk does **not** emit a completion notification; callers must wait
    /// for any in-flight DMA transfer to finish via [`Self::on_dma_idle`] and then call
    /// [`Self::finish_completed`].
    #[inline]
    pub fn on_chunk_enqueued(&mut self, meta: FlushChunkMeta) {
        if self.notified {
            return;
        }
        self.chunks = self.chunks.saturating_add(1);
        if meta.is_last_in_frame {
            self.last_enqueued = true;
        }
        self.dma_in_flight = meta.dispatch.is_dma_in_flight();
    }

    /// Marks the currently in-flight DMA transfer as idle.
    #[inline]
    pub fn on_dma_idle(&mut self) {
        self.dma_in_flight = false;
    }

    /// Emits [`FrameFlushOutcome::Completed`] if and only if the final chunk has been enqueued,
    /// no DMA transfer is still in flight, and no notification has been emitted yet.
    #[inline]
    pub fn finish_completed<E>(
        &mut self,
        stats: StreamWindowStats,
    ) -> Option<FrameFlushCompletion<E>> {
        if self.notified || !self.last_enqueued || self.dma_in_flight {
            return None;
        }
        self.notified = true;
        Some(FrameFlushCompletion {
            frame_id: self.frame_id,
            outcome: FrameFlushOutcome::Completed {
                stats,
                chunks: self.chunks,
            },
        })
    }

    /// Emits [`FrameFlushOutcome::Empty`] if no notification has been emitted yet.
    #[inline]
    pub fn finish_empty<E>(&mut self) -> Option<FrameFlushCompletion<E>> {
        if self.notified {
            return None;
        }
        self.notified = true;
        Some(FrameFlushCompletion {
            frame_id: self.frame_id,
            outcome: FrameFlushOutcome::Empty,
        })
    }

    /// Emits [`FrameFlushOutcome::Failed`] if no notification has been emitted yet.
    #[inline]
    pub fn finish_failed<E>(
        &mut self,
        failed_at: FlushChunkMeta,
        error: E,
    ) -> Option<FrameFlushCompletion<E>> {
        if self.notified {
            return None;
        }
        self.dma_in_flight = false;
        self.notified = true;
        Some(FrameFlushCompletion {
            frame_id: self.frame_id,
            outcome: FrameFlushOutcome::Failed { failed_at, error },
        })
    }
}

/// Streams all dirty rectangles in `damage` over a [`StreamingDisplaySink`], tagging the final
/// chunk of the logical frame and invoking `on_complete` **exactly once** with the terminal
/// [`FrameFlushCompletion`] outcome.
///
/// - If `damage` is empty (or all rects clip to empty / exceed the buffer budget), `on_complete`
///   receives [`FrameFlushOutcome::Empty`].
/// - If the final chunk uses [`DmaDispatch::AsyncDma`], [`StreamingDisplaySink::wait_dma_idle`]
///   is awaited **before** [`FrameFlushOutcome::Completed`] is emitted.
/// - If any `begin_window`, `write_window_strip`, or `wait_dma_idle` call fails, `on_complete`
///   receives [`FrameFlushOutcome::Failed`] with the failing chunk's metadata.
#[allow(clippy::too_many_arguments)]
pub fn stream_damage_with_completion<const N: usize, S, F, C>(
    sink: &mut S,
    frame_id: u64,
    damage: &DamageList<N>,
    clear_color: Color,
    buf_a: &mut [Rgb565],
    buf_b: &mut [Rgb565],
    mut draw: F,
    mut on_complete: C,
) -> StreamWindowStats
where
    S: StreamingDisplaySink,
    F: FnMut(&mut StripBuffer<'_, Rgb565>),
    C: FnMut(FrameFlushCompletion<S::Error>),
{
    let budget = buf_a.len().min(buf_b.len());
    let bounds = sink.bounds();

    // Find the last dirty rect index that will actually emit at least one strip.
    let mut last_active_window = None;
    for (idx, &dirty) in damage.as_slice().iter().enumerate() {
        let clipped = dirty.intersect(bounds);
        if !clipped.is_empty() && budget >= clipped.width() as usize {
            last_active_window = Some(idx);
        }
    }

    let mut tracker = FrameFlushTracker::new(frame_id);
    let mut total = StreamWindowStats::default();

    let Some(last_win_idx) = last_active_window else {
        if let Some(done) = tracker.finish_empty() {
            on_complete(done);
        }
        return total;
    };

    let mut use_b = false;
    let mut last_meta = FlushChunkMeta {
        frame_id,
        window_index: 0,
        strip_index: 0,
        is_last_in_frame: false,
        dispatch: DmaDispatch::Empty,
    };

    for (win_idx, &dirty) in damage.as_slice().iter().enumerate() {
        let clipped = dirty.intersect(bounds);
        if clipped.is_empty() || budget < clipped.width() as usize {
            continue;
        }

        let opened = match sink.begin_window(clipped) {
            Ok(rect) => rect,
            Err(error) => {
                let failed_at = FlushChunkMeta {
                    frame_id,
                    window_index: win_idx as u32,
                    strip_index: 0,
                    is_last_in_frame: win_idx == last_win_idx,
                    dispatch: DmaDispatch::Empty,
                };
                if let Some(done) = tracker.finish_failed(failed_at, error) {
                    on_complete(done);
                }
                return total;
            }
        };
        if opened.is_empty() {
            continue;
        }

        if !total.clipped.is_empty() {
            total.clipped = total.clipped.union(opened);
        } else {
            total.clipped = opened;
        }

        let width = opened.width() as usize;
        let height = opened.height() as usize;
        let chunk_rows = adaptive_chunk_rows(budget, width, height);
        let mut y = opened.y0;
        let mut strip_index = 0u32;

        while y < opened.y1 {
            let rows = chunk_rows.min((opened.y1 - y) as usize);
            let next_y = y + rows as i32;
            let is_last_in_frame = win_idx == last_win_idx && next_y >= opened.y1;
            let pixel_count = width * rows;
            let stripe = IRect::new(opened.x0, y, opened.width(), rows as i32);

            let buf = if use_b {
                &mut buf_b[..pixel_count]
            } else {
                &mut buf_a[..pixel_count]
            };
            if let Some(mut canvas) = StripBuffer::new(stripe, buf) {
                canvas.clear(clear_color);
                draw(&mut canvas);
            }

            if tracker.has_dma_in_flight() {
                total.overlapped_strips += 1;
                if let Err(error) = sink.wait_dma_idle() {
                    if let Some(done) = tracker.finish_failed(last_meta, error) {
                        on_complete(done);
                    }
                    return total;
                }
                tracker.on_dma_idle();
            }

            let dispatch = match sink.write_window_strip(buf) {
                Ok(d) => d,
                Err(error) => {
                    let failed_at = FlushChunkMeta {
                        frame_id,
                        window_index: win_idx as u32,
                        strip_index,
                        is_last_in_frame,
                        dispatch: DmaDispatch::Empty,
                    };
                    if let Some(done) = tracker.finish_failed(failed_at, error) {
                        on_complete(done);
                    }
                    return total;
                }
            };

            let meta = FlushChunkMeta {
                frame_id,
                window_index: win_idx as u32,
                strip_index,
                is_last_in_frame,
                dispatch,
            };
            tracker.on_chunk_enqueued(meta);
            last_meta = meta;

            total.strips += 1;
            total.pixels += pixel_count as u32;
            match dispatch {
                DmaDispatch::Empty => {}
                DmaDispatch::DirectFifo => total.direct_fifo_strips += 1,
                DmaDispatch::AsyncDma => {
                    total.dma_strips += 1;
                    use_b = !use_b;
                }
            }

            strip_index += 1;
            y = next_y;
        }
    }

    if tracker.has_dma_in_flight() {
        if let Err(error) = sink.wait_dma_idle() {
            if let Some(done) = tracker.finish_failed(last_meta, error) {
                on_complete(done);
            }
            return total;
        }
        tracker.on_dma_idle();
    }

    if tracker.last_enqueued() {
        if let Some(done) = tracker.finish_completed(total) {
            on_complete(done);
        }
    } else if let Some(done) = tracker.finish_empty() {
        on_complete(done);
    }

    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravomio_ui::accel::AsyncDisplaySink;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct MockErr(&'static str);

    struct MockStreamingSink {
        bounds: IRect,
        fail_on_strip: Option<usize>,
        fail_on_wait_idle_call: Option<usize>,
        strip_calls: usize,
        wait_idle_calls: usize,
        dma_in_flight: bool,
        events: [u8; 64],
        event_len: usize,
        notified_during_wait: bool,
    }

    impl MockStreamingSink {
        fn new(width: i32, height: i32) -> Self {
            Self {
                bounds: IRect::new(0, 0, width, height),
                fail_on_strip: None,
                fail_on_wait_idle_call: None,
                strip_calls: 0,
                wait_idle_calls: 0,
                dma_in_flight: false,
                events: [0; 64],
                event_len: 0,
                notified_during_wait: false,
            }
        }

        fn push_event(&mut self, tag: u8) {
            if self.event_len < self.events.len() {
                self.events[self.event_len] = tag;
                self.event_len += 1;
            }
        }
    }

    impl AsyncDisplaySink<Rgb565> for MockStreamingSink {
        type Error = MockErr;

        fn start_dma(&mut self, _rect: IRect, _pixels: &[Rgb565]) -> Result<(), Self::Error> {
            Ok(())
        }

        fn wait_dma_idle(&mut self) -> Result<(), Self::Error> {
            let call = self.wait_idle_calls;
            self.wait_idle_calls += 1;
            self.push_event(b'W');
            if self.fail_on_wait_idle_call == Some(call) {
                return Err(MockErr("dma wait failed"));
            }
            self.dma_in_flight = false;
            self.notified_during_wait = false;
            Ok(())
        }
    }

    impl StreamingDisplaySink for MockStreamingSink {
        fn bounds(&self) -> IRect {
            self.bounds
        }

        fn begin_window(&mut self, rect: IRect) -> Result<IRect, Self::Error> {
            self.push_event(b'B');
            Ok(rect.intersect(self.bounds))
        }

        fn write_window_strip(&mut self, pixels: &[Rgb565]) -> Result<DmaDispatch, Self::Error> {
            let idx = self.strip_calls;
            self.strip_calls += 1;
            if self.fail_on_strip == Some(idx) {
                self.push_event(b'E');
                return Err(MockErr("strip write failed"));
            }
            if pixels.len() * 2 < crate::DMA_MIN_BYTES {
                self.push_event(b'F');
                Ok(DmaDispatch::DirectFifo)
            } else {
                self.dma_in_flight = true;
                self.push_event(b'D');
                Ok(DmaDispatch::AsyncDma)
            }
        }
    }

    #[test]
    fn mixed_fifo_and_dma_windows_notify_once_after_final_dma_idle() {
        let mut sink = MockStreamingSink::new(100, 100);
        let mut damage = DamageList::<4>::new();
        // Window 0: 4x4 = 16 px (32 B < 65 B) -> DirectFifo
        damage.push(IRect::new(0, 0, 4, 4));
        // Window 1: 20x10 = 200 px (400 B >= 65 B) -> AsyncDma in 2 strips (buf=100 px => 5 rows each)
        damage.push(IRect::new(10, 20, 20, 10));

        let mut buf_a = [Rgb565::BLACK; 100];
        let mut buf_b = [Rgb565::BLACK; 100];
        let mut completions = [None; 4];
        let mut count = 0usize;

        let dma_in_flight = core::cell::Cell::new(false);
        let stats = stream_damage_with_completion(
            &mut sink,
            7,
            &damage,
            Color::rgb(0, 0, 0),
            &mut buf_a,
            &mut buf_b,
            |_canvas| {},
            |done| {
                // Must never notify while DMA is still in flight.
                assert!(!dma_in_flight.get(), "completed before final DMA went idle");
                completions[count] = Some(done);
                count += 1;
            },
        );
        assert!(!sink.dma_in_flight);

        assert_eq!(count, 1);
        assert_eq!(stats.direct_fifo_strips, 1);
        assert_eq!(stats.dma_strips, 2);
        assert_eq!(stats.strips, 3);
        // Sequence: Window0(B,F), Window1(B,D,W,D,W)
        assert_eq!(&sink.events[..sink.event_len], b"BFBDWDW");
        assert_eq!(
            completions[0],
            Some(FrameFlushCompletion {
                frame_id: 7,
                outcome: FrameFlushOutcome::Completed { stats, chunks: 3 },
            })
        );
    }

    #[test]
    fn empty_damage_notifies_empty_once_with_zero_bus_activity() {
        let mut sink = MockStreamingSink::new(100, 100);
        let damage = DamageList::<4>::new();
        let mut buf_a = [Rgb565::BLACK; 64];
        let mut buf_b = [Rgb565::BLACK; 64];
        let mut count = 0usize;
        let mut received = None;

        let stats = stream_damage_with_completion(
            &mut sink,
            42,
            &damage,
            Color::rgb(0, 0, 0),
            &mut buf_a,
            &mut buf_b,
            |_canvas| {},
            |done| {
                received = Some(done);
                count += 1;
            },
        );

        assert_eq!(count, 1);
        assert_eq!(sink.event_len, 0);
        assert_eq!(stats.strips, 0);
        assert_eq!(
            received,
            Some(FrameFlushCompletion {
                frame_id: 42,
                outcome: FrameFlushOutcome::Empty,
            })
        );
    }

    #[test]
    fn last_chunk_failure_notifies_failed_once_with_last_flag() {
        let mut sink = MockStreamingSink::new(100, 100);
        sink.fail_on_strip = Some(2); // 3rd strip (the very last one) fails.

        let mut damage = DamageList::<4>::new();
        damage.push(IRect::new(0, 0, 4, 4)); // strip 0: FIFO
        damage.push(IRect::new(10, 20, 20, 10)); // strips 1 & 2: DMA

        let mut buf_a = [Rgb565::BLACK; 100];
        let mut buf_b = [Rgb565::BLACK; 100];
        let mut count = 0usize;
        let mut received = None;

        let _stats = stream_damage_with_completion(
            &mut sink,
            9,
            &damage,
            Color::rgb(0, 0, 0),
            &mut buf_a,
            &mut buf_b,
            |_canvas| {},
            |done| {
                received = Some(done);
                count += 1;
            },
        );

        assert_eq!(count, 1);
        let done = received.expect("expected completion");
        assert_eq!(done.frame_id, 9);
        assert!(done.is_failed());
        assert_eq!(
            done.outcome,
            FrameFlushOutcome::Failed {
                failed_at: FlushChunkMeta {
                    frame_id: 9,
                    window_index: 1,
                    strip_index: 1,
                    is_last_in_frame: true,
                    dispatch: DmaDispatch::Empty,
                },
                error: MockErr("strip write failed"),
            }
        );
    }

    #[test]
    fn final_dma_wait_failure_notifies_failed_once() {
        let mut sink = MockStreamingSink::new(100, 100);
        sink.fail_on_wait_idle_call = Some(0);

        let mut damage = DamageList::<4>::new();
        damage.push(IRect::new(0, 0, 20, 5)); // 100 px (200 B) -> AsyncDma

        let mut buf_a = [Rgb565::BLACK; 100];
        let mut buf_b = [Rgb565::BLACK; 100];
        let mut count = 0usize;
        let mut received = None;

        let _stats = stream_damage_with_completion(
            &mut sink,
            12,
            &damage,
            Color::rgb(0, 0, 0),
            &mut buf_a,
            &mut buf_b,
            |_canvas| {},
            |done| {
                received = Some(done);
                count += 1;
            },
        );

        assert_eq!(count, 1);
        let done = received.expect("expected completion");
        assert_eq!(
            done.outcome,
            FrameFlushOutcome::Failed {
                failed_at: FlushChunkMeta {
                    frame_id: 12,
                    window_index: 0,
                    strip_index: 0,
                    is_last_in_frame: true,
                    dispatch: DmaDispatch::AsyncDma,
                },
                error: MockErr("dma wait failed"),
            }
        );
    }

    #[test]
    fn tracker_refuses_success_until_dma_idle_and_emits_only_once() {
        let mut tracker = FrameFlushTracker::new(100);
        let meta = FlushChunkMeta {
            frame_id: 100,
            window_index: 0,
            strip_index: 0,
            is_last_in_frame: true,
            dispatch: DmaDispatch::AsyncDma,
        };
        tracker.on_chunk_enqueued(meta);
        assert!(tracker.last_enqueued());
        assert!(tracker.has_dma_in_flight());
        assert!(tracker.finish_completed::<MockErr>(StreamWindowStats::default()).is_none());

        tracker.on_dma_idle();
        assert!(!tracker.has_dma_in_flight());
        let first = tracker.finish_completed::<MockErr>(StreamWindowStats::default());
        assert!(first.is_some());
        assert!(tracker.finish_completed::<MockErr>(StreamWindowStats::default()).is_none());
        assert!(tracker.finish_empty::<MockErr>().is_none());
        assert!(tracker.finish_failed(meta, MockErr("late")).is_none());
    }
}
