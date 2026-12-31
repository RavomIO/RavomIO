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

    /// Expands, clips, and re-merges recorded dirty rectangles to satisfy `granularity`
    /// within `bounds` *before* rendering starts, so the render buffer always contains
    /// every pixel the display controller will flush.
    ///
    /// Returns the planned [`DamageList`] together with [`GranularityStats`] recording
    /// extra pixels introduced by alignment and the merged window count. When a
    /// constraint cannot be satisfied inside `bounds` and `granularity.allow_edge_clip`
    /// is `false`, returns [`GranularityError::CannotSatisfy`].
    pub fn plan_for_panel<const M: usize>(
        &self,
        bounds: IRect,
        granularity: PanelGranularity,
    ) -> Result<(DamageList<M>, GranularityStats), GranularityError> {
        if bounds.is_empty() {
            return Err(GranularityError::EmptyBounds);
        }

        let mut planned = DamageList::<M>::with_bounds(bounds);
        let mut stats = GranularityStats {
            input_windows: self.len,
            ..GranularityStats::default()
        };

        for &raw in self.as_slice() {
            let clipped = raw.intersect(bounds);
            if clipped.is_empty() {
                continue;
            }
            let (expanded, edge_clipped) = expand_rect_for_panel(clipped, bounds, granularity)?;
            let orig_area = rect_area(clipped);
            let exp_area = rect_area(expanded);
            stats.extra_pixels = stats.extra_pixels.saturating_add(exp_area.saturating_sub(orig_area));
            if edge_clipped {
                stats.edge_clipped_windows += 1;
            }
            planned.push(expanded);
        }

        stats.merged_windows = planned.len();
        Ok((planned, stats))
    }
}

/// Display-controller write-window alignment and size constraints for color panels.
///
/// Separate from e-paper plane protection (#96): this models RGB/SPI/parallel TFT
/// controllers that require aligned origins or multiple-pixel widths/heights.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PanelGranularity {
    /// Horizontal origin (`x0`) alignment step in pixels (relative to panel `x0`).
    pub x_align: i32,
    /// Vertical origin (`y0`) alignment step in pixels (relative to panel `y0`).
    pub y_align: i32,
    /// Width multiple in pixels.
    pub w_multiple: i32,
    /// Height multiple in pixels.
    pub h_multiple: i32,
    /// Whether edge rectangles may be clipped to `bounds` when the full aligned
    /// multiple cannot fit inside the panel.
    pub allow_edge_clip: bool,
}

impl Default for PanelGranularity {
    fn default() -> Self {
        Self::NONE
    }
}

impl PanelGranularity {
    /// No alignment or size-multiple constraint (1×1 pixel writes).
    pub const NONE: Self = Self {
        x_align: 1,
        y_align: 1,
        w_multiple: 1,
        h_multiple: 1,
        allow_edge_clip: true,
    };

    /// Creates a granularity constraint, clamping any non-positive step to `1`.
    pub const fn new(
        x_align: i32,
        y_align: i32,
        w_multiple: i32,
        h_multiple: i32,
        allow_edge_clip: bool,
    ) -> Self {
        Self {
            x_align: if x_align < 1 { 1 } else { x_align },
            y_align: if y_align < 1 { 1 } else { y_align },
            w_multiple: if w_multiple < 1 { 1 } else { w_multiple },
            h_multiple: if h_multiple < 1 { 1 } else { h_multiple },
            allow_edge_clip,
        }
    }

    /// Even `x0` origin (`x_align = 2`) with 4-pixel-wide writes (`w_multiple = 4`).
    pub const fn even_x_quad_w(allow_edge_clip: bool) -> Self {
        Self {
            x_align: 2,
            y_align: 1,
            w_multiple: 4,
            h_multiple: 1,
            allow_edge_clip,
        }
    }

    /// Swaps horizontal and vertical constraints for 90° / 270° rotated panels.
    pub const fn rotated(self) -> Self {
        Self {
            x_align: self.y_align,
            y_align: self.x_align,
            w_multiple: self.h_multiple,
            h_multiple: self.w_multiple,
            allow_edge_clip: self.allow_edge_clip,
        }
    }
}

/// Error returned when a dirty rectangle cannot satisfy [`PanelGranularity`] within bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum GranularityError {
    /// The target panel bounds are empty.
    EmptyBounds,
    /// Alignment/size expansion exceeds `bounds` and `allow_edge_clip` is `false`.
    CannotSatisfy { rect: IRect, bounds: IRect },
}

/// Metrics produced by [`DamageList::plan_for_panel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct GranularityStats {
    /// Number of dirty rectangles before granularity expansion.
    pub input_windows: usize,
    /// Number of dirty rectangles after expansion, clipping, and re-merge.
    pub merged_windows: usize,
    /// Extra pixels added by alignment/multiple expansion (after clipping to bounds).
    pub extra_pixels: u64,
    /// Number of rectangles that used the `allow_edge_clip` edge exception.
    pub edge_clipped_windows: usize,
}

#[inline]
fn rect_area(r: IRect) -> u64 {
    (r.width() as u64).saturating_mul(r.height() as u64)
}

#[inline]
fn align_span_to_bounds(
    start: i32,
    end: i32,
    bound_start: i32,
    bound_end: i32,
    align: i32,
    multiple: i32,
    allow_edge_clip: bool,
) -> Option<(i32, i32, bool)> {
    let align = align.max(1);
    let multiple = multiple.max(1);

    let rel_start = start - bound_start;
    let aligned_start = bound_start + (rel_start / align) * align;
    let needed = end - aligned_start;
    let rounded_len = ((needed + multiple - 1) / multiple) * multiple;
    let aligned_end = aligned_start.saturating_add(rounded_len);

    if aligned_end <= bound_end {
        return Some((aligned_start, aligned_end, false));
    }

    // Shift start backward (keeping `align`) to try fitting `rounded_len` inside bounds.
    let overflow = aligned_end - bound_end;
    let shift_steps = (overflow + align - 1) / align;
    let shifted_start = aligned_start - shift_steps * align;
    if shifted_start >= bound_start {
        let shifted_end = shifted_start.saturating_add(rounded_len);
        if shifted_end <= bound_end {
            return Some((shifted_start, shifted_end, false));
        }
    }

    // Could not satisfy both `align` and `multiple` without overflowing bounds.
    if allow_edge_clip {
        Some((aligned_start.max(bound_start), bound_end, true))
    } else {
        None
    }
}

fn expand_rect_for_panel(
    rect: IRect,
    bounds: IRect,
    granularity: PanelGranularity,
) -> Result<(IRect, bool), GranularityError> {
    let (x0, x1, x_edge) = align_span_to_bounds(
        rect.x0,
        rect.x1,
        bounds.x0,
        bounds.x1,
        granularity.x_align,
        granularity.w_multiple,
        granularity.allow_edge_clip,
    )
    .ok_or(GranularityError::CannotSatisfy { rect, bounds })?;

    let (y0, y1, y_edge) = align_span_to_bounds(
        rect.y0,
        rect.y1,
        bounds.y0,
        bounds.y1,
        granularity.y_align,
        granularity.h_multiple,
        granularity.allow_edge_clip,
    )
    .ok_or(GranularityError::CannotSatisfy { rect, bounds })?;

    Ok((IRect { x0, y0, x1, y1 }, x_edge || y_edge))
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

    #[test]
    fn even_x_quad_w_single_rect_expansion() {
        let bounds = IRect::new(0, 0, 100, 50);
        let mut dmg = DamageList::<4>::with_bounds(bounds);
        dmg.push(IRect::new(3, 10, 2, 5)); // x: 3..5 -> align x0 down to 2, w=3 -> round up to 4 -> x: 2..6

        let (planned, stats) = dmg
            .plan_for_panel::<4>(bounds, PanelGranularity::even_x_quad_w(false))
            .unwrap();
        assert_eq!(planned.as_slice(), &[IRect::new(2, 10, 4, 5)]);
        assert_eq!(stats.input_windows, 1);
        assert_eq!(stats.merged_windows, 1);
        assert_eq!(stats.extra_pixels, (4 * 5) - (2 * 5));
        assert_eq!(stats.edge_clipped_windows, 0);
    }

    #[test]
    fn composite_regions_remerge_after_expansion() {
        let bounds = IRect::new(0, 0, 100, 50);
        let mut dmg = DamageList::<4>::with_bounds(bounds);
        // Initially disjoint (1..3 and 5..7), but after even-x + quad-w expansion:
        // 1..3 -> 0..4, 5..7 -> 4..8, which touch at x=4 and re-merge into 0..8.
        dmg.push(IRect::new(1, 0, 2, 4));
        dmg.push(IRect::new(5, 0, 2, 4));
        assert_eq!(dmg.len(), 2);

        let (planned, stats) = dmg
            .plan_for_panel::<4>(bounds, PanelGranularity::even_x_quad_w(false))
            .unwrap();
        assert_eq!(planned.as_slice(), &[IRect::new(0, 0, 8, 4)]);
        assert_eq!(stats.input_windows, 2);
        assert_eq!(stats.merged_windows, 1);
        assert_eq!(stats.extra_pixels, 16); // 2 windows * (16 - 8)
    }

    #[test]
    fn last_column_shifts_or_clips_or_errors() {
        let bounds = IRect::new(0, 0, 100, 20);
        let mut dmg = DamageList::<4>::with_bounds(bounds);
        dmg.push(IRect::new(99, 2, 1, 3)); // last column

        // Panel width 100 >= 4, so shifting left to 96..100 satisfies even x0 + w_multiple=4.
        let (planned, stats) = dmg
            .plan_for_panel::<4>(bounds, PanelGranularity::even_x_quad_w(false))
            .unwrap();
        assert_eq!(planned.as_slice(), &[IRect::new(96, 2, 4, 3)]);
        assert_eq!(stats.edge_clipped_windows, 0);
        assert_eq!(stats.extra_pixels, (4 * 3) - 3);

        // Tiny panel of width 3 cannot fit w_multiple=4:
        let narrow = IRect::new(0, 0, 3, 20);
        let mut narrow_dmg = DamageList::<4>::with_bounds(narrow);
        narrow_dmg.push(IRect::new(2, 0, 1, 2));

        let err = narrow_dmg.plan_for_panel::<4>(narrow, PanelGranularity::even_x_quad_w(false));
        assert_eq!(
            err,
            Err(GranularityError::CannotSatisfy {
                rect: IRect::new(2, 0, 1, 2),
                bounds: narrow,
            })
        );

        let (clipped, clip_stats) = narrow_dmg
            .plan_for_panel::<4>(narrow, PanelGranularity::even_x_quad_w(true))
            .unwrap();
        assert_eq!(clipped.as_slice(), &[IRect::new(2, 0, 1, 2)]);
        assert_eq!(clip_stats.edge_clipped_windows, 1);
    }

    #[test]
    fn rotated_panel_granularity_applies_on_y_axis() {
        let bounds = IRect::new(0, 0, 40, 100);
        let mut dmg = DamageList::<4>::with_bounds(bounds);
        dmg.push(IRect::new(5, 99, 3, 1)); // last row after 90-degree rotation

        let rotated = PanelGranularity::even_x_quad_w(false).rotated();
        let (planned, stats) = dmg.plan_for_panel::<4>(bounds, rotated).unwrap();
        assert_eq!(planned.as_slice(), &[IRect::new(5, 96, 3, 4)]);
        assert_eq!(stats.edge_clipped_windows, 0);
        assert_eq!(stats.extra_pixels, 9);
    }

    #[test]
    fn empty_bounds_returns_error() {
        let dmg = DamageList::<4>::new();
        assert_eq!(
            dmg.plan_for_panel::<4>(IRect::EMPTY, PanelGranularity::NONE),
            Err(GranularityError::EmptyBounds)
        );
    }
}
