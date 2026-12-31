//! Fixed-capacity `no_std` damage tracking and strip/page slicers.
//!
//! Supports:
//! - u8g2-style 8-pixel vertical pages (`PageIter`) for 1-bit OLEDs (e.g. 128 bytes for 128x64)
//! - horizontal row strips (`StripIter`) for SPI TFTs (e.g. 4 rows = 2272 bytes for 284x240 RGB565)
//! - direct dirty rectangles for Linux `/dev/fb0`, DRM/KMS, and desktop surfaces

use crate::IRect;

/// Fixed-capacity list of physical-pixel dirty rectangles, with zero heap allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DamageList<const N: usize> {
    rects: [IRect; N],
    len: usize,
    bounds: Option<IRect>,
}

impl<const N: usize> Default for DamageList<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> DamageList<N> {
    /// Creates an empty damage list with no clipping bounds.
    pub const fn new() -> Self {
        Self {
            rects: [IRect::EMPTY; N],
            len: 0,
            bounds: None,
        }
    }

    /// Creates an empty damage list clipped to `bounds`.
    pub const fn with_bounds(bounds: IRect) -> Self {
        Self {
            rects: [IRect::EMPTY; N],
            len: 0,
            bounds: Some(bounds),
        }
    }

    /// Removes all recorded damage rectangles.
    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Returns `true` if no dirty pixels are recorded.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of stored dirty rectangles.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Recorded dirty rectangles.
    #[inline]
    pub fn as_slice(&self) -> &[IRect] {
        &self.rects[..self.len]
    }

    /// Bounding box covering all recorded dirty rectangles.
    pub fn union_bounds(&self) -> Option<IRect> {
        let mut iter = self.as_slice().iter().copied();
        let first = iter.next()?;
        Some(iter.fold(first, IRect::union))
    }

    /// Records a dirty rectangle.
    ///
    /// Empty rectangles (and those outside `bounds`) are ignored. If the new rectangle
    /// overlaps or touches an existing one, they are merged. If the list is full, it
    /// collapses into a single bounding rectangle so no damaged pixel is ever lost.
    pub fn push(&mut self, rect: IRect) {
        if N == 0 {
            return;
        }
        let mut r = match self.bounds {
            Some(b) => rect.intersect(b),
            None => rect,
        };
        if r.is_empty() {
            return;
        }

        // Iteratively absorb any existing rectangles that overlap or touch `r`.
        let mut i = 0;
        while i < self.len {
            if self.rects[i].intersects_or_touches(r) {
                r = r.union(self.rects[i]);
                self.len -= 1;
                self.rects[i] = self.rects[self.len];
                // Restart scan because the expanded `r` may now touch earlier entries.
                i = 0;
            } else {
                i += 1;
            }
        }

        if self.len < N {
            self.rects[self.len] = r;
            self.len += 1;
        } else {
            // Capacity exhausted: collapse all entries + `r` into one bounding box.
            let mut merged = r;
            for existing in &self.rects[..self.len] {
                merged = merged.union(*existing);
            }
            self.rects[0] = merged;
            self.len = 1;
        }
    }
}

/// Splits an `IRect` into horizontal strips that fit inside a fixed pixel buffer.
#[derive(Debug, Clone, Copy)]
pub struct StripIter {
    x0: i32,
    x1: i32,
    next_y: i32,
    y1: i32,
    max_rows: i32,
}

impl StripIter {
    /// Creates a strip iterator with at most `max_rows` rows per strip.
    pub fn by_rows(rect: IRect, max_rows: u32) -> Self {
        if rect.is_empty() || max_rows == 0 {
            return Self {
                x0: 0,
                x1: 0,
                next_y: 0,
                y1: 0,
                max_rows: 1,
            };
        }
        let max_rows = max_rows.min(i32::MAX as u32) as i32;
        Self {
            x0: rect.x0,
            x1: rect.x1,
            next_y: rect.y0,
            y1: rect.y1,
            max_rows,
        }
    }

    /// Creates a strip iterator sized so each strip has at most `max_pixels` pixels.
    ///
    /// If `rect.width() > max_pixels`, returns an empty iterator (the caller's buffer
    /// cannot hold even a single scanline of `rect`).
    pub fn by_pixel_budget(rect: IRect, max_pixels: usize) -> Self {
        let w = rect.width() as usize;
        if rect.is_empty() || w == 0 || max_pixels < w {
            return Self::by_rows(IRect::EMPTY, 1);
        }
        let rows = (max_pixels / w).min(u32::MAX as usize) as u32;
        Self::by_rows(rect, rows)
    }
}

impl Iterator for StripIter {
    type Item = IRect;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_y >= self.y1 || self.x0 >= self.x1 {
            return None;
        }
        let y0 = self.next_y;
        let y1 = y0.saturating_add(self.max_rows).min(self.y1);
        self.next_y = y1;
        Some(IRect {
            x0: self.x0,
            y0,
            x1: self.x1,
            y1,
        })
    }
}

/// A single u8g2/SSD1306 8-pixel-tall horizontal page slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct MonoPage {
    /// Page index (`y0 / 8`).
    pub page: u8,
    /// Physical pixel bounds of this page slice (`y0 = page * 8`, `y1 <= y0 + 8`).
    pub rect: IRect,
}

/// Splits an `IRect` into 8-pixel-aligned vertical-byte pages (u8g2 / SSD1306 format).
///
/// Each yielded page covers `x0..x1` and `(page * 8)..min((page + 1) * 8, screen_height)`.
#[derive(Debug, Clone, Copy)]
pub struct PageIter {
    x0: i32,
    x1: i32,
    next_page: i32,
    end_page: i32,
    screen_height: i32,
}

impl PageIter {
    /// Creates a page iterator for `rect` clamped to `x >= 0` and `0..screen_height`.
    pub fn new(rect: IRect, screen_height: i32) -> Self {
        let clamped = rect.intersect(IRect {
            x0: 0,
            y0: 0,
            x1: rect.x1.max(0),
            y1: screen_height.max(0),
        });
        if clamped.is_empty() {
            return Self {
                x0: 0,
                x1: 0,
                next_page: 0,
                end_page: 0,
                screen_height: 0,
            };
        }
        let first_page = clamped.y0 / 8;
        let last_page_excl = (clamped.y1 + 7) / 8;
        Self {
            x0: clamped.x0,
            x1: clamped.x1,
            next_page: first_page,
            end_page: last_page_excl.min(256),
            screen_height,
        }
    }
}

impl Iterator for PageIter {
    type Item = MonoPage;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_page >= self.end_page || self.x0 >= self.x1 {
            return None;
        }
        let page = self.next_page;
        self.next_page += 1;
        let y0 = page * 8;
        let y1 = (y0 + 8).min(self.screen_height);
        Some(MonoPage {
            page: page as u8,
            rect: IRect {
                x0: self.x0,
                y0,
                x1: self.x1,
                y1,
            },
        })
    }
}

/// Per-frame damage split between logical image changes and back-buffer repair regions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameDamage<const N: usize> {
    /// Monotonically increasing logical frame number (starts at `1`).
    pub frame_id: u64,
    /// Changes between the previous visible frame and this visible frame.
    ///
    /// Empty on a pure back-buffer repair frame so external texture consumers
    /// can upload zero bytes.
    pub logical: DamageList<N>,
    /// Regions that the target back buffer must redraw to match this frame.
    ///
    /// Contains `logical` plus any prior frames' changes missed by the rotated
    /// back buffer.
    pub repair: DamageList<N>,
    /// `true` on the first frame, after resize, or when buffer history is insufficient.
    pub full_redraw: bool,
}

/// Action an external texture consumer should take to stay in sync with the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumerDamage<'a> {
    /// Consumer already holds this `frame_id`.
    UpToDate,
    /// Consumer holds `frame_id - 1` and only needs these logical regions (may be empty).
    Delta(&'a [IRect]),
    /// Consumer missed one or more frames, has no prior frame, or the surface resized.
    Resync(IRect),
}

/// Fixed-capacity tracker separating logical frame changes from back-buffer repair damage.
///
/// `N` is the max number of rectangles per `DamageList`.
/// `H` is the number of historical logical frames retained for rotated buffers.
#[derive(Debug, Clone)]
pub struct BufferDamageTracker<const N: usize, const H: usize> {
    width: i32,
    height: i32,
    frame_id: u64,
    initialized: bool,
    history: [DamageList<N>; H],
    history_len: usize,
    write_idx: usize,
}

impl<const N: usize, const H: usize> Default for BufferDamageTracker<N, H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize, const H: usize> BufferDamageTracker<N, H> {
    /// Creates an uninitialized tracker with zero heap allocation.
    pub const fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            frame_id: 0,
            initialized: false,
            history: [const { DamageList::new() }; H],
            history_len: 0,
            write_idx: 0,
        }
    }

    /// Returns the most recently committed frame number (`0` before the first frame).
    #[inline]
    pub const fn frame_id(&self) -> u64 {
        self.frame_id
    }

    /// Returns the current surface bounds.
    #[inline]
    pub const fn bounds(&self) -> IRect {
        IRect::new(0, 0, self.width, self.height)
    }

    /// Records the logical changes for the next frame and computes both `logical`
    /// and back-buffer `repair` regions for a buffer with the given `buffer_age`.
    ///
    /// `buffer_age` follows the swapchain convention:
    /// - `Some(1)`: buffer holds the immediately previous frame (no missed frames).
    /// - `Some(2)`: double-buffer swap (missed the immediately previous frame).
    /// - `Some(k)`: missed the last `k - 1` frames.
    /// - `None`: buffer contents are unknown; triggers a full redraw.
    pub fn next_frame(
        &mut self,
        width: i32,
        height: i32,
        logical_in: &DamageList<N>,
        buffer_age: Option<usize>,
    ) -> FrameDamage<N> {
        let w = width.max(0);
        let h = height.max(0);
        let full = IRect::new(0, 0, w, h);
        let resized = self.initialized && (w != self.width || h != self.height);

        let full_redraw = match buffer_age {
            None => true,
            Some(age) => {
                !self.initialized || resized || age == 0 || age.saturating_sub(1) > self.history_len
            }
        };

        self.frame_id = self.frame_id.wrapping_add(1);
        self.width = w;
        self.height = h;
        self.initialized = true;

        let mut logical = DamageList::with_bounds(full);
        let mut repair = DamageList::with_bounds(full);

        if full_redraw {
            logical.push(full);
            repair.push(full);
            self.history_len = 0;
            self.write_idx = 0;
            if H > 0 {
                self.history[0] = logical.clone();
                self.history_len = 1;
                self.write_idx = 1 % H;
            }
        } else {
            for &r in logical_in.as_slice() {
                logical.push(r);
                repair.push(r);
            }
            let missed = buffer_age.unwrap_or(1).saturating_sub(1);
            for offset in 1..=missed {
                let idx = (self.write_idx + H - (offset % H)) % H;
                for &r in self.history[idx].as_slice() {
                    repair.push(r);
                }
            }
            if H > 0 {
                self.history[self.write_idx] = logical.clone();
                self.write_idx = (self.write_idx + 1) % H;
                if self.history_len < H {
                    self.history_len += 1;
                }
            }
        }

        FrameDamage {
            frame_id: self.frame_id,
            logical,
            repair,
            full_redraw,
        }
    }

    /// Computes what an external texture consumer last updated at `consumer_frame_id`
    /// must upload to match `current`.
    pub fn consumer_update<'a>(
        &self,
        consumer_frame_id: Option<u64>,
        current: &'a FrameDamage<N>,
    ) -> ConsumerDamage<'a> {
        let full = self.bounds();
        if !self.initialized || current.full_redraw {
            return ConsumerDamage::Resync(full);
        }
        match consumer_frame_id {
            Some(id) if id == current.frame_id => ConsumerDamage::UpToDate,
            Some(id) if id.saturating_add(1) == current.frame_id => {
                ConsumerDamage::Delta(current.logical.as_slice())
            }
            _ => ConsumerDamage::Resync(full),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill_rect(buf: &mut [u8], w: usize, h: usize, r: IRect, val: u8) {
        let x0 = r.x0.clamp(0, w as i32) as usize;
        let y0 = r.y0.clamp(0, h as i32) as usize;
        let x1 = r.x1.clamp(0, w as i32) as usize;
        let y1 = r.y1.clamp(0, h as i32) as usize;
        for y in y0..y1 {
            let row = y * w;
            buf[row + x0..row + x1].fill(val);
        }
    }

    fn blit_rect(dst: &mut [u8], src: &[u8], w: usize, h: usize, r: IRect) -> usize {
        let x0 = r.x0.clamp(0, w as i32) as usize;
        let y0 = r.y0.clamp(0, h as i32) as usize;
        let x1 = r.x1.clamp(0, w as i32) as usize;
        let y1 = r.y1.clamp(0, h as i32) as usize;
        let mut bytes = 0;
        for y in y0..y1 {
            let row = y * w;
            dst[row + x0..row + x1].copy_from_slice(&src[row + x0..row + x1]);
            bytes += x1 - x0;
        }
        bytes
    }

    #[test]
    fn double_buffer_repair_and_mirror_consumer_sync() {
        let (mut w, mut h) = (16usize, 12usize);
        let mut tracker: BufferDamageTracker<8, 4> = BufferDamageTracker::new();

        let mut buffers = [vec![0u8; w * h], vec![0u8; w * h]];
        let mut mirror = vec![0u8; w * h];
        let mut mirror_frame: Option<u64> = None;
        let mut full_scene = vec![0u8; w * h];
        let mut front = 0usize;

        // Frame 1: first frame (full redraw, unknown age)
        fill_rect(&mut full_scene, w, h, IRect::new(0, 0, w as i32, h as i32), 1);
        let d1 = tracker.next_frame(w as i32, h as i32, &DamageList::new(), None);
        assert!(d1.full_redraw);
        for &r in d1.repair.as_slice() {
            blit_rect(&mut buffers[front], &full_scene, w, h, r);
        }
        assert_eq!(buffers[front], full_scene);
        match tracker.consumer_update(mirror_frame, &d1) {
            ConsumerDamage::Resync(r) => {
                blit_rect(&mut mirror, &buffers[front], w, h, r);
            }
            other => panic!("expected Resync on first frame, got {other:?}"),
        }
        mirror_frame = Some(d1.frame_id);
        assert_eq!(mirror, full_scene);
        front ^= 1;

        // Frame 2: small logical change; second buffer is still uninitialized/stale (age=None)
        let mut logical = DamageList::<8>::new();
        let patch_a = IRect::new(2, 2, 4, 3);
        logical.push(patch_a);
        fill_rect(&mut full_scene, w, h, patch_a, 2);
        let d2 = tracker.next_frame(w as i32, h as i32, &logical, None);
        assert!(d2.full_redraw);
        for &r in d2.repair.as_slice() {
            blit_rect(&mut buffers[front], &full_scene, w, h, r);
        }
        assert_eq!(buffers[front], full_scene);
        match tracker.consumer_update(mirror_frame, &d2) {
            ConsumerDamage::Resync(r) => {
                blit_rect(&mut mirror, &buffers[front], w, h, r);
            }
            other => panic!("expected Resync when full_redraw, got {other:?}"),
        }
        mirror_frame = Some(d2.frame_id);
        assert_eq!(mirror, full_scene);
        front ^= 1;

        // Frame 3: pure repair frame! Scene does NOT change, logical is empty,
        // but buffers[front] missed patch_a from frame 2 (age = 2).
        let empty = DamageList::<8>::new();
        let d3 = tracker.next_frame(w as i32, h as i32, &empty, Some(2));
        assert!(!d3.full_redraw);
        assert!(d3.logical.is_empty());
        assert!(!d3.repair.is_empty());
        for &r in d3.repair.as_slice() {
            blit_rect(&mut buffers[front], &full_scene, w, h, r);
        }
        assert_eq!(buffers[front], full_scene);
        let mut uploaded = 0usize;
        match tracker.consumer_update(mirror_frame, &d3) {
            ConsumerDamage::Delta(rects) => {
                for &r in rects {
                    uploaded += blit_rect(&mut mirror, &buffers[front], w, h, r);
                }
            }
            other => panic!("expected Delta([]) on pure repair frame, got {other:?}"),
        }
        assert_eq!(uploaded, 0, "pure repair frame must upload 0 bytes");
        mirror_frame = Some(d3.frame_id);
        assert_eq!(mirror, full_scene);
        front ^= 1;

        // Frame 4: consumer misses a frame; frame 5 forces Resync.
        let patch_b = IRect::new(8, 4, 3, 4);
        let mut logical4 = DamageList::<8>::new();
        logical4.push(patch_b);
        fill_rect(&mut full_scene, w, h, patch_b, 4);
        let d4 = tracker.next_frame(w as i32, h as i32, &logical4, Some(2));
        for &r in d4.repair.as_slice() {
            blit_rect(&mut buffers[front], &full_scene, w, h, r);
        }
        assert_eq!(buffers[front], full_scene);
        // Intentionally skip updating mirror_frame on frame 4!
        front ^= 1;

        let d5 = tracker.next_frame(w as i32, h as i32, &empty, Some(2));
        assert!(!d5.full_redraw);
        assert!(d5.logical.is_empty());
        for &r in d5.repair.as_slice() {
            blit_rect(&mut buffers[front], &full_scene, w, h, r);
        }
        assert_eq!(buffers[front], full_scene);
        match tracker.consumer_update(mirror_frame, &d5) {
            ConsumerDamage::Resync(r) => {
                blit_rect(&mut mirror, &buffers[front], w, h, r);
            }
            other => panic!("expected Resync after missed frame, got {other:?}"),
        }
        mirror_frame = Some(d5.frame_id);
        assert_eq!(mirror, full_scene);
        front ^= 1;

        // Frame 6: resize triggers full redraw and Resync.
        w = 20;
        h = 14;
        buffers = [vec![0u8; w * h], vec![0u8; w * h]];
        mirror = vec![0u8; w * h];
        full_scene = vec![9u8; w * h];
        let d6 = tracker.next_frame(w as i32, h as i32, &empty, Some(2));
        assert!(d6.full_redraw);
        for &r in d6.repair.as_slice() {
            blit_rect(&mut buffers[front], &full_scene, w, h, r);
        }
        assert_eq!(buffers[front], full_scene);
        match tracker.consumer_update(mirror_frame, &d6) {
            ConsumerDamage::Resync(r) => {
                blit_rect(&mut mirror, &buffers[front], w, h, r);
            }
            other => panic!("expected Resync on resize, got {other:?}"),
        }
        assert_eq!(mirror, full_scene);
    }
}
