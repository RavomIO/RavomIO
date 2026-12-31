//! Host-side damage heatmap and per-frame overdraw statistics.
//!
//! Accumulates pixel write counts from [`OsFramebuffer::flushed_rects`] without
//! mutating the underlying emulated panel buffer.
//!
//! Note on semantics: `logical_windows` counts host-side clipped `flush` /
//! `flush_page` rectangles recorded on [`OsFramebuffer`]. These are **host
//! logical flush windows**, not physical SPI `CASET`/`RASET` transactions
//! (which on real hardware may be coalesced, split by strip/DMA budgets, or
//! page-aligned on monochrome OLED controllers).

use std::io;
use std::path::Path;

use ravomio_ui::IRect;

use crate::{OsFramebuffer, write_png_xrgb};

/// Summary statistics for a frame's recorded host flush rectangles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverdrawStats {
    /// Virtual panel width in physical pixels.
    pub width: i32,
    /// Virtual panel height in physical pixels.
    pub height: i32,
    /// Number of non-empty clipped host flush rectangles recorded.
    pub logical_windows: usize,
    /// Number of unique pixels written at least once.
    pub unique_pixels: u64,
    /// Total pixel writes across all recorded rectangles.
    pub total_writes: u64,
    /// Redundant pixel writes (`total_writes - unique_pixels`).
    pub duplicate_writes: u64,
    /// Maximum write count observed on any single pixel.
    pub max_writes: u16,
    /// Ratio of `total_writes / unique_pixels` (`0.0` on an empty frame).
    pub overdraw_ratio: f32,
}

/// Per-pixel write-count heatmap and frame freeze/export helper for [`OsFramebuffer`].
#[derive(Debug, Clone)]
pub struct DamageHeatmap {
    width: i32,
    height: i32,
    counts: Vec<u16>,
    logical_windows: usize,
    frozen: bool,
}

impl DamageHeatmap {
    /// Creates an empty heatmap matching `width × height` panel pixels.
    pub fn new(width: i32, height: i32) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        Self {
            width: w,
            height: h,
            counts: vec![0u16; (w as usize) * (h as usize)],
            logical_windows: 0,
            frozen: false,
        }
    }

    /// Creates a heatmap initialized to the dimensions of `fb`.
    pub fn for_framebuffer(fb: &OsFramebuffer) -> Self {
        Self::new(fb.width(), fb.height())
    }

    /// Panel bounds (`0..width × 0..height`).
    #[inline]
    pub const fn bounds(&self) -> IRect {
        IRect::new(0, 0, self.width, self.height)
    }

    /// Clears all accumulated pixel counts and the logical window counter.
    pub fn reset(&mut self) {
        self.counts.fill(0);
        self.logical_windows = 0;
    }

    /// Resizes the heatmap if needed and clears accumulated counts.
    pub fn resize(&mut self, width: i32, height: i32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h {
            self.reset();
        } else {
            self.width = w;
            self.height = h;
            self.counts.clear();
            self.counts.resize((w as usize) * (h as usize), 0);
            self.logical_windows = 0;
        }
    }

    /// Freezes the current frame so further `record_*` calls are ignored.
    #[inline]
    pub fn freeze(&mut self) {
        self.frozen = true;
    }

    /// Unfreezes the heatmap so new `record_*` calls accumulate again.
    #[inline]
    pub fn unfreeze(&mut self) {
        self.frozen = false;
    }

    /// Returns whether the heatmap is currently frozen on a single frame.
    #[inline]
    pub const fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// Records a single host flush rectangle, clipped to panel bounds.
    ///
    /// Empty or fully out-of-bounds rectangles are ignored and do not increment
    /// `logical_windows`. Ignored while frozen.
    pub fn record_rect(&mut self, rect: IRect) {
        if self.frozen {
            return;
        }
        let clipped = rect.intersect(self.bounds());
        if clipped.is_empty() {
            return;
        }
        let w = self.width as usize;
        for y in clipped.y0..clipped.y1 {
            let row = (y as usize) * w;
            for x in clipped.x0..clipped.x1 {
                let idx = row + (x as usize);
                self.counts[idx] = self.counts[idx].saturating_add(1);
            }
        }
        self.logical_windows += 1;
    }

    /// Records all rectangles currently present in `fb.flushed_rects()`.
    ///
    /// If `fb` has been resized since this heatmap was created, the heatmap is
    /// resized before recording.
    pub fn record_from(&mut self, fb: &OsFramebuffer) {
        if self.frozen {
            return;
        }
        if self.width != fb.width() || self.height != fb.height() {
            self.resize(fb.width(), fb.height());
        }
        for &rect in fb.flushed_rects() {
            self.record_rect(rect);
        }
    }

    /// Returns the write count at panel coordinate `(x, y)`, or `0` if out of bounds.
    #[inline]
    pub fn count_at(&self, x: i32, y: i32) -> u16 {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return 0;
        }
        self.counts[(y as usize) * (self.width as usize) + (x as usize)]
    }

    /// Computes overdraw summary statistics for the currently recorded frame.
    pub fn stats(&self) -> OverdrawStats {
        let mut unique_pixels: u64 = 0;
        let mut total_writes: u64 = 0;
        let mut max_writes: u16 = 0;
        for &c in &self.counts {
            if c > 0 {
                unique_pixels += 1;
                total_writes += c as u64;
                if c > max_writes {
                    max_writes = c;
                }
            }
        }
        let duplicate_writes = total_writes.saturating_sub(unique_pixels);
        let overdraw_ratio = if unique_pixels == 0 {
            0.0
        } else {
            total_writes as f32 / unique_pixels as f32
        };
        OverdrawStats {
            width: self.width,
            height: self.height,
            logical_windows: self.logical_windows,
            unique_pixels,
            total_writes,
            duplicate_writes,
            max_writes,
            overdraw_ratio,
        }
    }

    /// Formats the current statistics as a JSON object string suitable for export.
    pub fn to_json(&self) -> String {
        let s = self.stats();
        format!(
            concat!(
                "{{",
                "\"width\":{},",
                "\"height\":{},",
                "\"logical_windows\":{},",
                "\"unique_pixels\":{},",
                "\"total_writes\":{},",
                "\"duplicate_writes\":{},",
                "\"max_writes\":{},",
                "\"overdraw_ratio\":{:.4},",
                "\"frozen\":{},",
                "\"scope\":\"host_logical_flush\"",
                "}}"
            ),
            s.width,
            s.height,
            s.logical_windows,
            s.unique_pixels,
            s.total_writes,
            s.duplicate_writes,
            s.max_writes,
            s.overdraw_ratio,
            self.frozen,
        )
    }

    /// Blits `fb` into `dst` and composites the heatmap overlay onto `dst`
    /// without mutating `fb`.
    pub fn blit_overlay(&self, fb: &OsFramebuffer, dst: &mut [u32], win_w: u32, win_h: u32) {
        fb.blit_to_window(dst, win_w, win_h, false);
        let ww = win_w as usize;
        let wh = win_h as usize;
        if dst.len() < ww * wh || ww == 0 || wh == 0 {
            return;
        }
        let (off_x, off_y, scale) = fb.viewport_in_window(win_w, win_h);
        let s = scale as i32;
        let pw = self.width.min(fb.width());
        let ph = self.height.min(fb.height());

        for py in 0..ph {
            for px in 0..pw {
                let Some(tint) = heatmap_color(self.count_at(px, py)) else {
                    continue;
                };
                for sy in 0..s {
                    let wy = off_y + py * s + sy;
                    if wy < 0 || wy >= (win_h as i32) {
                        continue;
                    }
                    let row = (wy as usize) * ww;
                    let wx0 = (off_x + px * s).max(0);
                    let wx1 = (off_x + (px + 1) * s).min(win_w as i32);
                    for wx in wx0..wx1 {
                        let idx = row + (wx as usize);
                        dst[idx] = blend_half(dst[idx], tint);
                    }
                }
            }
        }
    }

    /// Exports the panel image with the heatmap overlay composited into a PNG file.
    /// Does not modify `fb`.
    pub fn save_png(
        &self,
        fb: &OsFramebuffer,
        path: impl AsRef<Path>,
        scale: u32,
    ) -> io::Result<()> {
        let s = scale.max(1);
        let out_w = (fb.width() as u32) * s;
        let out_h = (fb.height() as u32) * s;
        let mut buf = vec![0u32; (out_w * out_h) as usize];
        self.blit_overlay(fb, &mut buf, out_w, out_h);
        write_png_xrgb(path.as_ref(), out_w, out_h, &buf)
    }
}

/// Maps a pixel write count to a heatmap RGB tint (`None` for untouched pixels).
#[inline]
pub const fn heatmap_color(count: u16) -> Option<u32> {
    match count {
        0 => None,
        1 => Some(0x0022_C55E), // green: written once
        2 => Some(0x00FA_CC15), // yellow: 2x overdraw
        3 => Some(0x00F9_7316), // orange: 3x overdraw
        _ => Some(0x00EF_4444), // red: 4x+ overdraw
    }
}

#[inline]
fn blend_half(base: u32, tint: u32) -> u32 {
    let br = (base >> 16) & 0xFF;
    let bg = (base >> 8) & 0xFF;
    let bb = base & 0xFF;
    let tr = (tint >> 16) & 0xFF;
    let tg = (tint >> 8) & 0xFF;
    let tb = tint & 0xFF;
    let r = (br + tr) / 2;
    let g = (bg + tg) / 2;
    let b = (bb + tb) / 2;
    (r << 16) | (g << 8) | b
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravomio_ui::pixel::Xrgb8888;
    use ravomio_ui::render::DisplaySink;

    #[test]
    fn empty_frame_has_zero_stats() {
        let fb = OsFramebuffer::new(16, 12);
        let mut hm = DamageHeatmap::for_framebuffer(&fb);
        hm.record_from(&fb);
        let s = hm.stats();
        assert_eq!(s.logical_windows, 0);
        assert_eq!(s.unique_pixels, 0);
        assert_eq!(s.total_writes, 0);
        assert_eq!(s.duplicate_writes, 0);
        assert_eq!(s.max_writes, 0);
        assert_eq!(s.overdraw_ratio, 0.0);
    }

    #[test]
    fn overlapping_rects_count_unique_total_and_duplicate_writes() {
        let mut fb = OsFramebuffer::new(10, 10);
        let r1 = IRect::new(1, 1, 4, 4); // 16 px: x in 1..5, y in 1..5
        let r2 = IRect::new(3, 3, 4, 4); // 16 px: x in 3..7, y in 3..7
        // Overlap is x in 3..5, y in 3..5 => 2x2 = 4 px
        let px = vec![Xrgb8888(0x0011_2233); 16];
        fb.flush(r1, &px).unwrap();
        fb.flush(r2, &px).unwrap();

        let mut hm = DamageHeatmap::for_framebuffer(&fb);
        hm.record_from(&fb);
        let s = hm.stats();
        assert_eq!(s.logical_windows, 2);
        assert_eq!(s.unique_pixels, 28);
        assert_eq!(s.total_writes, 32);
        assert_eq!(s.duplicate_writes, 4);
        assert_eq!(s.max_writes, 2);
        assert!((s.overdraw_ratio - (32.0 / 28.0)).abs() < 1e-4);
        assert_eq!(hm.count_at(2, 2), 1);
        assert_eq!(hm.count_at(3, 3), 2);
        assert_eq!(hm.count_at(0, 0), 0);
    }

    #[test]
    fn clips_out_of_bounds_and_ignores_empty_rects() {
        let mut hm = DamageHeatmap::new(8, 8);
        hm.record_rect(IRect::new(-2, -2, 4, 4)); // clipped to 0..2 x 0..2 = 4 px
        hm.record_rect(IRect::new(10, 10, 4, 4)); // fully outside -> ignored
        hm.record_rect(IRect::new(0, 0, 0, 5)); // empty -> ignored
        let s = hm.stats();
        assert_eq!(s.logical_windows, 1);
        assert_eq!(s.unique_pixels, 4);
        assert_eq!(s.total_writes, 4);
        assert_eq!(s.duplicate_writes, 0);
    }

    #[test]
    fn freeze_prevents_further_updates_until_unfrozen() {
        let mut hm = DamageHeatmap::new(8, 8);
        hm.record_rect(IRect::new(0, 0, 2, 2));
        hm.freeze();
        assert!(hm.is_frozen());
        hm.record_rect(IRect::new(0, 0, 4, 4));
        assert_eq!(hm.stats().logical_windows, 1);
        assert_eq!(hm.stats().total_writes, 4);

        hm.unfreeze();
        hm.record_rect(IRect::new(0, 0, 2, 2));
        assert_eq!(hm.stats().logical_windows, 2);
        assert_eq!(hm.stats().duplicate_writes, 4);
    }

    #[test]
    fn overlay_does_not_mutate_framebuffer_and_scales_cleanly() {
        let mut fb = OsFramebuffer::new(4, 4);
        let px = vec![Xrgb8888(0x0040_6080); 4];
        fb.flush(IRect::new(1, 1, 2, 2), &px).unwrap();
        let before = fb.pixels().to_vec();

        let mut hm = DamageHeatmap::for_framebuffer(&fb);
        hm.record_from(&fb);

        let scale = 2u32;
        let out_w = (fb.width() as u32) * scale;
        let out_h = (fb.height() as u32) * scale;
        let mut plain = vec![0u32; (out_w * out_h) as usize];
        let mut overlay = vec![0u32; (out_w * out_h) as usize];
        fb.blit_to_window(&mut plain, out_w, out_h, false);
        hm.blit_overlay(&fb, &mut overlay, out_w, out_h);

        // Underlying framebuffer pixels are identical before and after overlay.
        assert_eq!(fb.pixels(), before.as_slice());
        // Overlay actually changed the covered 2x2 * scale pixels, leaving corner unchanged.
        assert_eq!(overlay[0], plain[0]);
        let covered_idx = (scale as usize) * (out_w as usize) + (scale as usize);
        assert_ne!(overlay[covered_idx], plain[covered_idx]);

        let json = hm.to_json();
        assert!(json.contains("\"scope\":\"host_logical_flush\""));
        assert!(json.contains("\"logical_windows\":1"));
    }
}
