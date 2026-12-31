//! Fixed-capacity `no_std` damage tracking and strip/page slicers.
//!
//! Supports:
//! - u8g2-style 8-pixel vertical pages (`PageIter`) for 1-bit OLEDs (e.g. 128 bytes for 128x64)
//! - horizontal row strips (`StripIter`) for SPI TFTs (e.g. 4 rows = 2272 bytes for 284x240 RGB565)
//! - direct dirty rectangles for Linux `/dev/fb0`, DRM/KMS, and desktop surfaces
//! - framebuffer repaint history tracking (`RepaintBufferType`, `DamageHistory`) for
//!   new, reused, and swapped full framebuffers without heap allocation

use crate::IRect;

/// Describes what image contents a target framebuffer retains before a frame is rendered,
/// analogous to Slint's `RepaintBufferType`.
///
/// SPI temporary strip buffers do not retain a full frame and must use [`Self::NewBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum RepaintBufferType {
    /// Fresh, uninitialized, or temporary strip buffer with no full-frame history.
    /// Every frame requires a full redraw.
    #[default]
    NewBuffer,
    /// Single persistent full framebuffer reused across frames.
    ReusedBuffer,
    /// Double-buffered alternating full framebuffers (ping-pong swap).
    /// Tracks committed damage per buffer so the returning back buffer repairs stale pixels.
    SwappedBuffers,
}

/// Fixed-capacity, allocation-free damage history tracker for full framebuffers.
///
/// For [`RepaintBufferType::NewBuffer`] (including temporary SPI strips), no history is
/// tracked and every frame requests a full redraw.
///
/// For [`RepaintBufferType::ReusedBuffer`], the buffer retains the previous committed frame,
/// so only the current frame's damage (plus any unpresented skipped damage) is needed.
///
/// For [`RepaintBufferType::SwappedBuffers`], two slots track the damage committed since
/// each buffer was last presented. On commit failure, do not call [`Self::commit_frame`];
/// instead call [`Self::abort_frame`] so pending damage is retained for the next attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DamageHistory<const N: usize> {
    buffer_type: RepaintBufferType,
    size: (i32, i32),
    /// Index of the current back buffer (`0` or `1` for `SwappedBuffers`, always `0` otherwise).
    back: usize,
    /// Per-buffer damage accumulated since that buffer was last successfully committed.
    pending: [DamageList<N>; 2],
    /// Whether each buffer slot has unknown/invalid contents requiring a full redraw.
    invalidated: [bool; 2],
}

impl<const N: usize> DamageHistory<N> {
    /// Creates a new damage history tracker for the given `buffer_type`.
    ///
    /// All buffer slots start invalidated so the first frame rendered into each buffer
    /// performs a full redraw.
    pub const fn new(buffer_type: RepaintBufferType) -> Self {
        Self {
            buffer_type,
            size: (0, 0),
            back: 0,
            pending: [DamageList::new(), DamageList::new()],
            invalidated: [true, true],
        }
    }

    /// Returns the configured buffer retention strategy.
    #[inline]
    pub const fn buffer_type(&self) -> RepaintBufferType {
        self.buffer_type
    }

    /// Returns `true` if this tracker maintains full-frame history (`ReusedBuffer` or
    /// `SwappedBuffers`). Temporary SPI strips use `NewBuffer` and return `false`.
    #[inline]
    pub const fn uses_full_frame_history(&self) -> bool {
        !matches!(self.buffer_type, RepaintBufferType::NewBuffer)
    }

    /// Returns the index of the current back buffer (`0` or `1`).
    #[inline]
    pub const fn back_buffer_index(&self) -> usize {
        self.back
    }

    /// Marks all buffer slots invalid so the next frame into each buffer does a full redraw.
    pub fn invalidate(&mut self) {
        self.invalidated = [true, true];
        self.pending[0].clear();
        self.pending[1].clear();
    }

    /// Computes the dirty regions that must be repainted into the current back buffer for a
    /// frame of size `(width, height)` with `frame_damage` since the last rendered scene state.
    ///
    /// If the framebuffer dimensions changed, the back buffer is invalidated, or the buffer
    /// type is [`RepaintBufferType::NewBuffer`], returns the full frame rectangle.
    pub fn begin_frame(
        &mut self,
        width: i32,
        height: i32,
        frame_damage: &DamageList<N>,
    ) -> DamageList<N> {
        let full = IRect::new(0, 0, width, height);
        let mut out = DamageList::with_bounds(full);
        if full.is_empty() {
            return out;
        }

        if self.size != (width, height) {
            self.size = (width, height);
            self.invalidate();
        }

        match self.buffer_type {
            RepaintBufferType::NewBuffer => {
                out.push(full);
                out
            }
            RepaintBufferType::ReusedBuffer => {
                if self.invalidated[0] {
                    out.push(full);
                } else {
                    for &r in self.pending[0].as_slice() {
                        out.push(r);
                    }
                    for &r in frame_damage.as_slice() {
                        out.push(r);
                    }
                }
                out
            }
            RepaintBufferType::SwappedBuffers => {
                if self.invalidated[self.back] {
                    out.push(full);
                } else {
                    for &r in self.pending[self.back].as_slice() {
                        out.push(r);
                    }
                    for &r in frame_damage.as_slice() {
                        out.push(r);
                    }
                }
                out
            }
        }
    }

    /// Records that the current back buffer was successfully presented with `frame_damage`
    /// representing the scene changes since the previous scene state.
    ///
    /// For [`RepaintBufferType::SwappedBuffers`], this marks the back buffer clean, adds
    /// `frame_damage` to the other buffer's pending history, and swaps the back buffer index.
    pub fn commit_frame(&mut self, width: i32, height: i32, frame_damage: &DamageList<N>) {
        if width <= 0 || height <= 0 {
            return;
        }
        if self.size != (width, height) {
            self.size = (width, height);
            self.invalidate();
        }

        match self.buffer_type {
            RepaintBufferType::NewBuffer => {}
            RepaintBufferType::ReusedBuffer => {
                self.pending[0].clear();
                self.invalidated[0] = false;
            }
            RepaintBufferType::SwappedBuffers => {
                let current = self.back;
                let other = 1 - current;
                self.pending[current].clear();
                self.invalidated[current] = false;
                if !self.invalidated[other] {
                    for &r in frame_damage.as_slice() {
                        self.pending[other].push(r);
                    }
                }
                self.back = other;
            }
        }
    }

    /// Records that a frame with `frame_damage` was skipped or failed to commit.
    ///
    /// Does not swap buffers and preserves all pending history by accumulating `frame_damage`
    /// into every valid buffer slot.
    pub fn abort_frame(&mut self, frame_damage: &DamageList<N>) {
        match self.buffer_type {
            RepaintBufferType::NewBuffer => {}
            RepaintBufferType::ReusedBuffer => {
                if !self.invalidated[0] {
                    for &r in frame_damage.as_slice() {
                        self.pending[0].push(r);
                    }
                }
            }
            RepaintBufferType::SwappedBuffers => {
                for slot in 0..2 {
                    if !self.invalidated[slot] {
                        for &r in frame_damage.as_slice() {
                            self.pending[slot].push(r);
                        }
                    }
                }
            }
        }
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn scene_pixel(frame: usize, x: i32, y: i32) -> u8 {
        // Simple deterministic scene with a moving sprite and a toggleable box.
        let bg = ((frame % 3) as u8) + 1;
        let mover_x = ((frame * 3) % 40) as i32;
        let mover_y = ((frame * 2) % 24) as i32;
        if IRect::new(mover_x, mover_y, 8, 6).contains(x, y) {
            return 200;
        }
        // Box present on most frames, deleted between frames 30..45 and 80..95.
        let show_box = !((30..45).contains(&frame) || (80..95).contains(&frame));
        if show_box && IRect::new(12, 8, 10, 10).contains(x, y) {
            return 120;
        }
        bg
    }

    fn scene_rect_diff(prev: usize, curr: usize, w: i32, h: i32) -> DamageList<8> {
        let mut d = DamageList::with_bounds(IRect::new(0, 0, w, h));
        // Compute tight bounding boxes of moving sprite and toggleable box.
        let mx0 = ((prev * 3) % 40) as i32;
        let my0 = ((prev * 2) % 24) as i32;
        let mx1 = ((curr * 3) % 40) as i32;
        let my1 = ((curr * 2) % 24) as i32;
        d.push(IRect::new(mx0, my0, 8, 6));
        d.push(IRect::new(mx1, my1, 8, 6));
        if prev % 3 != curr % 3 {
            // Background color changed across the whole frame.
            d.push(IRect::new(0, 0, w, h));
        } else {
            let b0 = !((30..45).contains(&prev) || (80..95).contains(&prev));
            let b1 = !((30..45).contains(&curr) || (80..95).contains(&curr));
            if b0 != b1 {
                d.push(IRect::new(12, 8, 10, 10));
            }
        }
        d
    }

    #[test]
    fn new_buffer_always_full_redraw_and_no_history() {
        let mut hist = DamageHistory::<8>::new(RepaintBufferType::NewBuffer);
        assert!(!hist.uses_full_frame_history());
        let mut small = DamageList::new();
        small.push(IRect::new(2, 2, 4, 4));
        let req = hist.begin_frame(32, 24, &small);
        assert_eq!(req.as_slice(), &[IRect::new(0, 0, 32, 24)]);
        hist.commit_frame(32, 24, &small);
        let req2 = hist.begin_frame(32, 24, &small);
        assert_eq!(req2.as_slice(), &[IRect::new(0, 0, 32, 24)]);
    }

    #[test]
    fn swapped_buffers_120_frames_match_full_redraw() {
        let mut hist = DamageHistory::<8>::new(RepaintBufferType::SwappedBuffers);
        assert!(hist.uses_full_frame_history());

        let mut w = 64i32;
        let mut h = 40i32;
        let mut bufs: [std::vec::Vec<u8>; 2] = [
            std::vec![0u8; (w * h) as usize],
            std::vec![0u8; (w * h) as usize],
        ];
        let mut last_scene = 0usize;
        let mut total_painted_pixels: u64 = 0;
        let mut total_full_pixels: u64 = 0;

        for frame in 1..=120usize {
            // Dimension change at frame 60.
            if frame == 60 {
                w = 80;
                h = 48;
                bufs[0] = std::vec![0u8; (w * h) as usize];
                bufs[1] = std::vec![0u8; (w * h) as usize];
            }

            let delta = scene_rect_diff(last_scene, frame, w, h);

            // Simulate skipped frames (no present).
            if matches!(frame, 17 | 18 | 50 | 91) {
                hist.abort_frame(&delta);
                last_scene = frame;
                continue;
            }

            let repaint = hist.begin_frame(w, h, &delta);
            let back = hist.back_buffer_index();
            for r in repaint.as_slice() {
                for y in r.y0..r.y1 {
                    for x in r.x0..r.x1 {
                        bufs[back][(y * w + x) as usize] = scene_pixel(frame, x, y);
                        total_painted_pixels += 1;
                    }
                }
            }
            total_full_pixels += (w * h) as u64;

            // Simulate commit failure.
            if matches!(frame, 25 | 73 | 105) {
                hist.abort_frame(&delta);
                last_scene = frame;
                continue;
            }

            hist.commit_frame(w, h, &delta);
            last_scene = frame;

            // Verify presented front buffer matches full redraw pixel-for-pixel.
            for y in 0..h {
                for x in 0..w {
                    assert_eq!(
                        bufs[back][(y * w + x) as usize],
                        scene_pixel(frame, x, y),
                        "mismatch at frame {frame} ({x}, {y})"
                    );
                }
            }
        }

        assert!(total_painted_pixels <= total_full_pixels);
        let history_bytes = core::mem::size_of::<DamageHistory<8>>();
        assert!(history_bytes > 0);
    }

    #[test]
    fn reused_buffer_retains_pending_on_abort() {
        let mut hist = DamageHistory::<8>::new(RepaintBufferType::ReusedBuffer);
        assert!(hist.uses_full_frame_history());

        let mut d1 = DamageList::new();
        d1.push(IRect::new(0, 0, 10, 10));
        let r1 = hist.begin_frame(32, 32, &d1);
        assert_eq!(r1.as_slice(), &[IRect::new(0, 0, 32, 32)]);
        hist.commit_frame(32, 32, &d1);

        let mut d2 = DamageList::new();
        d2.push(IRect::new(4, 4, 6, 6));
        hist.abort_frame(&d2);

        let mut d3 = DamageList::new();
        d3.push(IRect::new(20, 20, 4, 4));
        let r3 = hist.begin_frame(32, 32, &d3);
        assert_eq!(r3.len(), 2);
        assert!(r3.as_slice().contains(&IRect::new(4, 4, 6, 6)));
        assert!(r3.as_slice().contains(&IRect::new(20, 20, 4, 4)));
    }
}
