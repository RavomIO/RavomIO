//! Copy-on-write shared pixel buffer and bounded snapshot ring for host consumers.
//!
//! Inspired by Slint's `SharedPixelBuffer`: multiple read-only consumers (screenshot,
//! analysis, export) can clone a [`SharedPixelBuffer`] in O(1) with zero pixel copying.
//! Only when the producer mutates a buffer that still has external readers does a copy
//! happen, and the actual copied byte count is reported.
//!
//! Host-only: default MCU borrowed display interfaces remain unchanged.

use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::{Arc, Weak};

/// Immutable-by-default, copy-on-write shared `0x00RRGGBB` pixel buffer for host snapshots.
#[derive(Debug)]
pub struct SharedPixelBuffer {
    width: i32,
    height: i32,
    generation: u64,
    pixels: Arc<Vec<u32>>,
}

impl Clone for SharedPixelBuffer {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            generation: self.generation,
            pixels: Arc::clone(&self.pixels),
        }
    }
}

impl SharedPixelBuffer {
    /// Creates a new uniquely owned buffer filled with `fill_pixel`.
    pub fn new(width: i32, height: i32, fill_pixel: u32) -> Self {
        let w = width.max(1) as usize;
        let h = height.max(1) as usize;
        Self {
            width: w as i32,
            height: h as i32,
            generation: 0,
            pixels: Arc::new(vec![fill_pixel; w * h]),
        }
    }

    /// Creates a buffer wrapping an existing pixel allocation.
    pub fn from_pixels(width: i32, height: i32, generation: u64, pixels: Vec<u32>) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
            generation,
            pixels: Arc::new(pixels),
        }
    }

    /// Panel width in pixels.
    #[inline]
    pub const fn width(&self) -> i32 {
        self.width
    }

    /// Panel height in pixels.
    #[inline]
    pub const fn height(&self) -> i32 {
        self.height
    }

    /// Monotonic frame generation number.
    #[inline]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Read-only view of the `0x00RRGGBB` pixel slice.
    #[inline]
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    /// Size of the underlying pixel storage in bytes.
    #[inline]
    pub fn byte_len(&self) -> usize {
        self.pixels.len() * size_of::<u32>()
    }

    /// Number of live strong references sharing this pixel storage.
    #[inline]
    pub fn ref_count(&self) -> usize {
        Arc::strong_count(&self.pixels)
    }

    /// Returns `true` if `self` and `other` share the exact same underlying allocation.
    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pixels, &other.pixels)
    }

    /// Ensures unique mutable access to the pixel buffer, copying only if shared.
    ///
    /// Returns `(mutable_slice, copied_bytes)`.
    pub fn make_mut_with_metrics(&mut self) -> (&mut [u32], usize) {
        let copied_bytes = if Arc::strong_count(&self.pixels) > 1 {
            let bytes = self.byte_len();
            let cloned = (*self.pixels).clone();
            self.pixels = Arc::new(cloned);
            bytes
        } else {
            0
        };
        let slice = Arc::get_mut(&mut self.pixels)
            .expect("buffer must be uniquely owned after CoW check")
            .as_mut_slice();
        (slice, copied_bytes)
    }
}

/// Metrics emitted when committing a frame into [`SharedFramePool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBacklogReport {
    /// Generation number assigned to the committed frame.
    pub generation: u64,
    /// Actual pixel bytes copied due to copy-on-write during this frame.
    pub copied_bytes: usize,
    /// Cumulative pixel bytes copied since pool creation.
    pub total_copied_bytes: u64,
    /// Number of frame generations currently retained in the bounded ring.
    pub retained_generations: usize,
    /// Total number of old generations evicted from the ring so far.
    pub evicted_generations: u64,
    /// Number of live slow consumers still holding evicted generations.
    pub slow_consumer_backlog: usize,
    /// Total bytes held in the retained ring (bounded by `max_retained * frame_bytes`).
    pub retained_bytes: usize,
}

/// Bounded copy-on-write frame snapshot pool for multiple host consumers.
#[derive(Debug)]
pub struct SharedFramePool {
    current: SharedPixelBuffer,
    max_retained: usize,
    retained: VecDeque<SharedPixelBuffer>,
    evicted_readers: Vec<Weak<Vec<u32>>>,
    pending_copied_bytes: usize,
    total_copied_bytes: u64,
    evicted_generations: u64,
}

impl SharedFramePool {
    /// Creates a new pool with a single initial buffer and bounded generation history.
    pub fn new(width: i32, height: i32, max_retained: usize) -> Self {
        let max_retained = max_retained.max(1);
        let current = SharedPixelBuffer::new(width, height, 0x0010_131A);
        let mut retained = VecDeque::with_capacity(max_retained);
        retained.push_back(current.clone());
        Self {
            current,
            max_retained,
            retained,
            evicted_readers: Vec::new(),
            pending_copied_bytes: 0,
            total_copied_bytes: 0,
            evicted_generations: 0,
        }
    }

    /// Maximum number of retained generations in the ring.
    #[inline]
    pub const fn max_retained(&self) -> usize {
        self.max_retained
    }

    /// Number of generations currently retained in the ring.
    #[inline]
    pub fn retained_len(&self) -> usize {
        self.retained.len()
    }

    /// Current generation number.
    #[inline]
    pub const fn current_generation(&self) -> u64 {
        self.current.generation()
    }

    /// Cumulative bytes copied by copy-on-write operations.
    #[inline]
    pub const fn total_copied_bytes(&self) -> u64 {
        self.total_copied_bytes
    }

    /// Total generations evicted from the bounded ring.
    #[inline]
    pub const fn evicted_generations(&self) -> u64 {
        self.evicted_generations
    }

    /// Returns a zero-copy read-only snapshot of the current frame.
    #[inline]
    pub fn snapshot(&self) -> SharedPixelBuffer {
        self.current.clone()
    }

    /// Acquires mutable access to the current frame buffer, triggering CoW if shared.
    pub fn begin_write(&mut self) -> (&mut [u32], usize) {
        let (slice, copied) = self.current.make_mut_with_metrics();
        self.pending_copied_bytes += copied;
        self.total_copied_bytes += copied as u64;
        (slice, copied)
    }

    /// Commits the current frame into the bounded snapshot ring and reports backlog metrics.
    pub fn commit_frame(&mut self) -> FrameBacklogReport {
        self.current.generation += 1;
        self.retained.push_back(self.current.clone());

        while self.retained.len() > self.max_retained {
            if let Some(old) = self.retained.pop_front() {
                self.evicted_generations += 1;
                if Arc::strong_count(&old.pixels) > 1 {
                    self.evicted_readers.push(Arc::downgrade(&old.pixels));
                }
            }
        }

        self.evicted_readers.retain(|w| w.strong_count() > 0);
        let copied_bytes = self.pending_copied_bytes;
        self.pending_copied_bytes = 0;

        let retained_bytes = self.retained.iter().map(SharedPixelBuffer::byte_len).sum();
        FrameBacklogReport {
            generation: self.current.generation,
            copied_bytes,
            total_copied_bytes: self.total_copied_bytes,
            retained_generations: self.retained.len(),
            evicted_generations: self.evicted_generations,
            slow_consumer_backlog: self.evicted_readers.len(),
            retained_bytes,
        }
    }

    /// Convenience helper: acquires CoW write access, applies `write`, and commits.
    pub fn commit_pixels(&mut self, write: impl FnOnce(&mut [u32])) -> FrameBacklogReport {
        let (slice, _) = self.begin_write();
        write(slice);
        self.commit_frame()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_readonly_consumers_share_allocation_without_copy() {
        let pool = SharedFramePool::new(16, 16, 3);
        let snap_a = pool.snapshot();
        let snap_b = pool.snapshot();

        assert!(snap_a.ptr_eq(&snap_b));
        assert_eq!(snap_a.pixels(), snap_b.pixels());
        assert_eq!(pool.total_copied_bytes(), 0);
        // current + retained[0] + snap_a + snap_b
        assert_eq!(snap_a.ref_count(), 4);
    }

    #[test]
    fn next_frame_write_preserves_old_snapshot_and_reports_copied_bytes() {
        let mut pool = SharedFramePool::new(8, 4, 2);
        let old_snap = pool.snapshot();
        let expected_bytes = 8 * 4 * size_of::<u32>();

        let report = pool.commit_pixels(|px| {
            px[0] = 0x00FF_0000;
            px[31] = 0x0000_FF00;
        });

        assert_eq!(report.generation, 1);
        assert_eq!(report.copied_bytes, expected_bytes);
        assert_eq!(report.total_copied_bytes, expected_bytes as u64);

        let new_snap = pool.snapshot();
        assert!(!old_snap.ptr_eq(&new_snap));
        assert_eq!(old_snap.pixels()[0], 0x0010_131A);
        assert_eq!(old_snap.pixels()[31], 0x0010_131A);
        assert_eq!(new_snap.pixels()[0], 0x00FF_0000);
        assert_eq!(new_snap.pixels()[31], 0x0000_FF00);
    }

    #[test]
    fn sustained_slow_consumer_keeps_retained_ring_bounded_and_reports_backlog() {
        let mut pool = SharedFramePool::new(4, 4, 2);
        let frame_bytes = 4 * 4 * size_of::<u32>();

        // Slow exporter holds onto generation 0 indefinitely.
        let slow_snap = pool.snapshot();

        let r1 = pool.commit_pixels(|px| px[0] = 1);
        assert_eq!(r1.retained_generations, 2);
        assert_eq!(r1.evicted_generations, 0);
        assert_eq!(r1.slow_consumer_backlog, 0);

        let r2 = pool.commit_pixels(|px| px[0] = 2);
        assert_eq!(r2.retained_generations, 2);
        assert_eq!(r2.evicted_generations, 1);
        assert_eq!(r2.slow_consumer_backlog, 1);
        assert_eq!(r2.retained_bytes, 2 * frame_bytes);

        let r3 = pool.commit_pixels(|px| px[0] = 3);
        assert_eq!(r3.retained_generations, 2);
        assert_eq!(r3.evicted_generations, 2);
        assert_eq!(r3.slow_consumer_backlog, 1);
        assert_eq!(r3.retained_bytes, 2 * frame_bytes);

        // Once the slow exporter drops its snapshot, backlog clears on next commit.
        drop(slow_snap);
        let r4 = pool.commit_pixels(|px| px[0] = 4);
        assert_eq!(r4.slow_consumer_backlog, 0);
        assert_eq!(r4.retained_generations, 2);
        assert_eq!(r4.retained_bytes, 2 * frame_bytes);
    }
}
