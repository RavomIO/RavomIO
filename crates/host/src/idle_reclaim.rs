//! Idle reclamation for host-side preview spare pixel buffers and scratch workspaces.
//!
//! Preserves the currently visible front buffer while reclaiming reclaimable backup buffers
//! after a configurable idle timeout or when the preview session is hidden. Never reclaims
//! while a DMA / in-flight transfer is active.

use std::mem::size_of;
use std::time::{Duration, Instant};

/// Configuration for idle buffer reclamation in host preview sessions.
#[derive(Debug, Clone, Copy)]
pub struct IdleReclaimConfig {
    /// Duration of inactivity before spare buffers and scratch workspaces are reclaimed.
    pub idle_timeout: Duration,
    /// Whether to reclaim immediately when the preview session is marked hidden.
    pub reclaim_on_hidden: bool,
    /// Keep the currently visible front buffer intact during reclamation.
    pub keep_visible_front: bool,
}

impl Default for IdleReclaimConfig {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(5),
            reclaim_on_hidden: true,
            keep_visible_front: true,
        }
    }
}

/// Snapshot of memory usage and reclamation activity, reported separately for held bytes,
/// process resident memory (RSS), and first-frame rebuild latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleReclaimReport {
    /// Bytes freed by the latest reclamation pass.
    pub reclaimed_bytes: usize,
    /// Bytes currently held by the pool's allocated buffers (`capacity * size_of::<T>()`).
    pub held_bytes: usize,
    /// Best-effort process resident set size (RSS) in bytes (Linux `/proc/self/statm`).
    pub resident_bytes: Option<usize>,
    /// Time in microseconds to rebuild reclaimed buffers for the first frame after wake/show.
    pub first_frame_rebuild_us: Option<u64>,
    /// Whether spare pixels were invalidated and a full redraw is required on next use.
    pub needs_full_redraw: bool,
}

/// Host-side preview buffer pool with a visible front buffer, reclaimable spare pixel buffer,
/// and reclaimable temporary scratch workspace.
pub struct IdlePreviewPool {
    width: usize,
    height: usize,
    scratch_bytes: usize,
    config: IdleReclaimConfig,
    front_pixels: Vec<u32>,
    spare_pixels: Option<Vec<u32>>,
    scratch_workspace: Option<Vec<u8>>,
    last_active_at: Instant,
    hidden: bool,
    dma_in_flight: bool,
    needs_full_redraw: bool,
}

impl IdlePreviewPool {
    /// Creates a new preview buffer pool with allocated front, spare, and scratch buffers.
    pub fn new(
        width: usize,
        height: usize,
        scratch_bytes: usize,
        config: IdleReclaimConfig,
        now: Instant,
    ) -> Self {
        let len = width.saturating_mul(height);
        Self {
            width,
            height,
            scratch_bytes,
            config,
            front_pixels: vec![0u32; len],
            spare_pixels: Some(vec![0u32; len]),
            scratch_workspace: Some(vec![0u8; scratch_bytes]),
            last_active_at: now,
            hidden: false,
            dma_in_flight: false,
            needs_full_redraw: false,
        }
    }

    /// Marks the session active at `now`.
    pub fn touch(&mut self, now: Instant) {
        self.last_active_at = now;
    }

    /// Updates whether the preview surface is currently hidden.
    pub fn set_hidden(&mut self, hidden: bool, now: Instant) {
        self.hidden = hidden;
        if !hidden {
            self.last_active_at = now;
        }
    }

    /// Marks whether a DMA or in-flight present transfer is using the buffers.
    pub fn set_dma_in_flight(&mut self, in_flight: bool) {
        self.dma_in_flight = in_flight;
    }

    /// Current held buffer bytes (`capacity * size_of::<T>()`).
    pub fn held_bytes(&self) -> usize {
        let front = self.front_pixels.capacity() * size_of::<u32>();
        let spare = self
            .spare_pixels
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<u32>());
        let scratch = self
            .scratch_workspace
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<u8>());
        front + spare + scratch
    }

    /// Immutable access to the visible front buffer.
    pub fn front_pixels(&self) -> &[u32] {
        &self.front_pixels
    }

    /// Mutable access to the visible front buffer.
    pub fn front_pixels_mut(&mut self) -> &mut [u32] {
        &mut self.front_pixels
    }

    /// Returns the spare pixel buffer if it has not been reclaimed.
    pub fn spare_pixels(&self) -> Option<&[u32]> {
        self.spare_pixels.as_deref()
    }

    /// Returns the scratch workspace if it has not been reclaimed.
    pub fn scratch_workspace(&self) -> Option<&[u8]> {
        self.scratch_workspace.as_deref()
    }

    /// Returns `true` if spare buffers were reclaimed and a full redraw is required.
    pub fn needs_full_redraw(&self) -> bool {
        self.needs_full_redraw
    }

    /// Checks whether reclaimable buffers should be freed at `now`.
    ///
    /// Never reclaims while `dma_in_flight` is `true`. Preserves `front_pixels` when
    /// `config.keep_visible_front` is `true`.
    pub fn maybe_reclaim(&mut self, now: Instant) -> IdleReclaimReport {
        let idle_elapsed = now.saturating_duration_since(self.last_active_at);
        let should_reclaim = !self.dma_in_flight
            && ((self.hidden && self.config.reclaim_on_hidden)
                || idle_elapsed >= self.config.idle_timeout);

        let mut reclaimed_bytes = 0usize;
        if should_reclaim {
            if let Some(spare) = self.spare_pixels.take() {
                reclaimed_bytes += spare.capacity() * size_of::<u32>();
                self.needs_full_redraw = true;
            }
            if let Some(scratch) = self.scratch_workspace.take() {
                reclaimed_bytes += scratch.capacity() * size_of::<u8>();
            }
            if !self.config.keep_visible_front && !self.front_pixels.is_empty() {
                reclaimed_bytes += self.front_pixels.capacity() * size_of::<u32>();
                self.front_pixels = Vec::new();
                self.needs_full_redraw = true;
            }
        }

        IdleReclaimReport {
            reclaimed_bytes,
            held_bytes: self.held_bytes(),
            resident_bytes: read_process_rss_bytes(),
            first_frame_rebuild_us: None,
            needs_full_redraw: self.needs_full_redraw,
        }
    }

    /// Ensures buffers are allocated for rendering the next frame.
    ///
    /// Rebuilds any reclaimed spare/scratch/front buffers and reports the rebuild latency in
    /// microseconds.
    pub fn prepare_for_frame(&mut self, now: Instant) -> IdleReclaimReport {
        self.hidden = false;
        self.last_active_at = now;

        let len = self.width.saturating_mul(self.height);
        let need_rebuild = self.spare_pixels.is_none()
            || self.scratch_workspace.is_none()
            || (self.front_pixels.len() != len && len > 0);

        let rebuild_us = if need_rebuild {
            let start = Instant::now();
            if self.front_pixels.len() != len {
                self.front_pixels = vec![0u32; len];
            }
            if self.spare_pixels.is_none() {
                self.spare_pixels = Some(vec![0u32; len]);
            }
            if self.scratch_workspace.is_none() {
                self.scratch_workspace = Some(vec![0u8; self.scratch_bytes]);
            }
            self.needs_full_redraw = false;
            Some(start.elapsed().as_micros() as u64)
        } else {
            None
        };

        IdleReclaimReport {
            reclaimed_bytes: 0,
            held_bytes: self.held_bytes(),
            resident_bytes: read_process_rss_bytes(),
            first_frame_rebuild_us: rebuild_us,
            needs_full_redraw: self.needs_full_redraw,
        }
    }
}

/// Reads the current process resident set size (RSS) in bytes from `/proc/self/statm` on Linux.
#[cfg(target_os = "linux")]
pub fn read_process_rss_bytes() -> Option<usize> {
    let text = std::fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: usize = text.split_whitespace().nth(1)?.parse().ok()?;
    Some(resident_pages.saturating_mul(4096))
}

#[cfg(not(target_os = "linux"))]
pub fn read_process_rss_bytes() -> Option<usize> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_pause_reuses_buffers_without_reclaim() {
        let t0 = Instant::now();
        let cfg = IdleReclaimConfig {
            idle_timeout: Duration::from_secs(5),
            reclaim_on_hidden: true,
            keep_visible_front: true,
        };
        let mut pool = IdlePreviewPool::new(64, 64, 4096, cfg, t0);
        let initial_held = pool.held_bytes();

        let report = pool.maybe_reclaim(t0 + Duration::from_secs(2));
        assert_eq!(report.reclaimed_bytes, 0);
        assert_eq!(report.held_bytes, initial_held);
        assert!(!report.needs_full_redraw);
        assert!(pool.spare_pixels().is_some());
        assert!(pool.scratch_workspace().is_some());

        let prep = pool.prepare_for_frame(t0 + Duration::from_secs(2));
        assert_eq!(prep.first_frame_rebuild_us, None);
    }

    #[test]
    fn long_idle_reclaims_spare_and_scratch_while_keeping_front() {
        let t0 = Instant::now();
        let cfg = IdleReclaimConfig {
            idle_timeout: Duration::from_secs(5),
            reclaim_on_hidden: true,
            keep_visible_front: true,
        };
        let mut pool = IdlePreviewPool::new(64, 64, 4096, cfg, t0);
        pool.front_pixels_mut()[0] = 0x0012_3456;
        let initial_held = pool.held_bytes();

        let report = pool.maybe_reclaim(t0 + Duration::from_secs(6));
        assert!(report.reclaimed_bytes > 0);
        assert!(report.held_bytes < initial_held);
        assert!(report.needs_full_redraw);
        assert!(pool.spare_pixels().is_none());
        assert!(pool.scratch_workspace().is_none());
        // Visible front buffer is preserved.
        assert_eq!(pool.front_pixels()[0], 0x0012_3456);

        let prep = pool.prepare_for_frame(t0 + Duration::from_secs(7));
        assert!(prep.first_frame_rebuild_us.is_some());
        assert!(!prep.needs_full_redraw);
        assert_eq!(prep.held_bytes, initial_held);
        assert!(pool.spare_pixels().is_some());
        assert!(pool.scratch_workspace().is_some());
    }

    #[test]
    fn hidden_reclaims_immediately_and_show_rebuilds() {
        let t0 = Instant::now();
        let cfg = IdleReclaimConfig {
            idle_timeout: Duration::from_secs(60),
            reclaim_on_hidden: true,
            keep_visible_front: true,
        };
        let mut pool = IdlePreviewPool::new(32, 32, 2048, cfg, t0);
        pool.set_hidden(true, t0);

        let report = pool.maybe_reclaim(t0 + Duration::from_millis(10));
        assert!(report.reclaimed_bytes > 0);
        assert!(report.needs_full_redraw);
        assert!(pool.spare_pixels().is_none());

        let prep = pool.prepare_for_frame(t0 + Duration::from_secs(1));
        assert!(prep.first_frame_rebuild_us.is_some());
        assert!(!prep.needs_full_redraw);
        assert!(pool.spare_pixels().is_some());
    }

    #[test]
    fn dma_in_flight_blocks_reclaim() {
        let t0 = Instant::now();
        let cfg = IdleReclaimConfig {
            idle_timeout: Duration::from_secs(1),
            reclaim_on_hidden: true,
            keep_visible_front: true,
        };
        let mut pool = IdlePreviewPool::new(32, 32, 1024, cfg, t0);
        pool.set_hidden(true, t0);
        pool.set_dma_in_flight(true);

        let blocked = pool.maybe_reclaim(t0 + Duration::from_secs(10));
        assert_eq!(blocked.reclaimed_bytes, 0);
        assert!(pool.spare_pixels().is_some());
        assert!(pool.scratch_workspace().is_some());

        pool.set_dma_in_flight(false);
        let reclaimed = pool.maybe_reclaim(t0 + Duration::from_secs(10));
        assert!(reclaimed.reclaimed_bytes > 0);
        assert!(pool.spare_pixels().is_none());
    }
}
