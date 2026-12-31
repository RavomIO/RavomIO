//! 1-bit byte-addressed e-paper (EPD) window alignment and neighbor-pixel preservation.
//!
//! Many EPD controllers (such as SSD1680, IL3820, and UC8151) address horizontal memory in
//! whole bytes (8 pixels per byte, MSB-first) and may also require row/bank alignment. This module
//! projects a logical [`IRect`] damage region onto a controller-aligned [`EpdWindow`], tracks
//! whether edge padding comes from caller redraw or a valid shadow buffer, and updates packed
//! 1bpp memory while strictly preserving untouched neighbor pixels.

use ravomio_ui::IRect;

/// Geometry and controller addressing granularity for a 1bpp byte-addressed EPD panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpdPanelConfig {
    /// Logical panel width in pixels (may be non-multiple of 8, e.g. `122` for 2.13" panels).
    pub width: i32,
    /// Logical panel height in pixels.
    pub height: i32,
    /// Horizontal window alignment granularity in pixels (typically `8`).
    pub x_granularity: i32,
    /// Vertical window alignment granularity in pixels (typically `1`, `2`, `4`, or `8`).
    pub y_granularity: i32,
}

impl EpdPanelConfig {
    /// Creates a panel configuration.
    ///
    /// Invalid (non-positive) granularities are clamped to `1` in [`project_damage`].
    #[must_use]
    pub const fn new(width: i32, height: i32, x_granularity: i32, y_granularity: i32) -> Self {
        Self {
            width,
            height,
            x_granularity,
            y_granularity,
        }
    }

    /// Logical panel bounds rectangle `(0, 0, width, height)`.
    #[must_use]
    pub const fn bounds(self) -> IRect {
        IRect::new(0, 0, self.width, self.height)
    }

    /// Number of bytes per row in a packed 1bpp framebuffer (`ceil(width / 8)`).
    #[must_use]
    pub const fn row_bytes(self) -> usize {
        if self.width <= 0 {
            0
        } else {
            (self.width as usize).div_ceil(8)
        }
    }

    /// Total bytes required for a full-frame 1bpp shadow buffer.
    #[must_use]
    pub const fn framebuffer_bytes(self) -> usize {
        if self.height <= 0 {
            0
        } else {
            self.row_bytes() * (self.height as usize)
        }
    }
}

/// Source of pixels for the expanded margin between `logical` and `aligned` window bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpdPaddingSource {
    /// The caller re-renders the entire aligned window directly.
    Redraw,
    /// Untouched neighbor pixels are preserved from an existing valid shadow framebuffer.
    ShadowBuffer,
}

/// Physical controller-aligned write window projected from a logical damage rectangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpdWindow {
    /// Logical damage rectangle clipped to panel bounds.
    pub logical: IRect,
    /// Expanded rectangle aligned to controller granularity and clamped to panel bounds.
    pub aligned: IRect,
    /// Inclusive starting byte column in controller RAM (`0..row_bytes`).
    pub x_start_byte: u16,
    /// Exclusive ending byte column in controller RAM (`1..=row_bytes`).
    pub x_end_byte_exclusive: u16,
    /// Inclusive starting row in controller RAM.
    pub y_start: u16,
    /// Exclusive ending row in controller RAM.
    pub y_end_exclusive: u16,
    /// Where edge padding pixels outside `logical` come from.
    pub padding_source: EpdPaddingSource,
}

impl EpdWindow {
    /// Width of the controller write window in bytes.
    #[must_use]
    pub const fn x_byte_len(self) -> usize {
        (self.x_end_byte_exclusive - self.x_start_byte) as usize
    }

    /// Height of the controller write window in rows.
    #[must_use]
    pub const fn row_count(self) -> usize {
        (self.y_end_exclusive - self.y_start) as usize
    }

    /// Returns `true` when the aligned window covers pixels outside the logical damage rect.
    #[must_use]
    pub fn has_padding(self) -> bool {
        self.aligned != self.logical
    }
}

/// Projects a logical damage rectangle onto controller-aligned EPD window coordinates.
///
/// Returns `None` if the panel has non-positive dimensions or the damage rect clips to empty.
#[must_use]
pub fn project_damage(
    config: EpdPanelConfig,
    logical: IRect,
    padding_source: EpdPaddingSource,
) -> Option<EpdWindow> {
    if config.width <= 0 || config.height <= 0 {
        return None;
    }
    let clipped = logical.intersect(config.bounds());
    if clipped.is_empty() {
        return None;
    }

    let xg = config.x_granularity.max(1);
    let yg = config.y_granularity.max(1);

    let x0_aligned = (clipped.x0 / xg) * xg;
    let x1_aligned_raw = (clipped.x1 as usize).div_ceil(xg as usize) as i32 * xg;
    let x1_aligned = x1_aligned_raw.min(config.width);

    let y0_aligned = (clipped.y0 / yg) * yg;
    let y1_aligned_raw = (clipped.y1 as usize).div_ceil(yg as usize) as i32 * yg;
    let y1_aligned = y1_aligned_raw.min(config.height);

    let aligned = IRect::new(
        x0_aligned,
        y0_aligned,
        x1_aligned - x0_aligned,
        y1_aligned - y0_aligned,
    );

    let row_bytes = config.row_bytes() as u16;
    let x_start_byte = (x0_aligned / 8) as u16;
    let x_end_byte_exclusive = ((x1_aligned as usize).div_ceil(8) as u16).min(row_bytes);

    Some(EpdWindow {
        logical: clipped,
        aligned,
        x_start_byte,
        x_end_byte_exclusive,
        y_start: y0_aligned as u16,
        y_end_exclusive: y1_aligned as u16,
        padding_source,
    })
}

/// Updates a packed 1bpp MSB-first shadow framebuffer for `window.logical` using `pixel_at(x, y)`
/// while preserving every bit outside `window.logical` (including unused right-edge bits on
/// non-byte-multiple panels).
///
/// Then invokes `emit_row(y, x_start_byte, row_slice)` for each row in the aligned controller
/// window so the caller can transmit only the aligned byte range.
///
/// Returns `false` if `shadow` is too small for `config.framebuffer_bytes()`.
pub fn apply_window_shadow_1bpp(
    config: EpdPanelConfig,
    window: EpdWindow,
    shadow: &mut [u8],
    mut pixel_at: impl FnMut(i32, i32) -> bool,
    mut emit_row: impl FnMut(u16, u16, &[u8]),
) -> bool {
    let row_bytes = config.row_bytes();
    let required = config.framebuffer_bytes();
    if shadow.len() < required {
        return false;
    }

    let logical = window.logical;
    for y in logical.y0..logical.y1 {
        let row_offset = (y as usize) * row_bytes;
        for x in logical.x0..logical.x1 {
            let byte_idx = row_offset + (x as usize) / 8;
            let bit_mask = 0x80u8 >> ((x as u32) % 8);
            if pixel_at(x, y) {
                shadow[byte_idx] |= bit_mask;
            } else {
                shadow[byte_idx] &= !bit_mask;
            }
        }
    }

    let x0 = window.x_start_byte as usize;
    let x1 = window.x_end_byte_exclusive as usize;
    for y in window.y_start..window.y_end_exclusive {
        let row_offset = (y as usize) * row_bytes;
        emit_row(y, window.x_start_byte, &shadow[row_offset + x0..row_offset + x1]);
    }

    true
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec;
    use std::vec::Vec;

    use super::*;

    fn decode_bit(buf: &[u8], row_bytes: usize, x: usize, y: usize) -> bool {
        let byte = buf[y * row_bytes + x / 8];
        let mask = 0x80u8 >> (x % 8);
        (byte & mask) != 0
    }

    fn simulate_flush(
        config: EpdPanelConfig,
        rect: IRect,
        shadow: &mut [u8],
        vram: &mut [u8],
        pixel_at: impl FnMut(i32, i32) -> bool,
    ) -> (EpdWindow, Vec<(u16, u16, usize)>) {
        let row_bytes = config.row_bytes();
        let window =
            project_damage(config, rect, EpdPaddingSource::ShadowBuffer).expect("valid window");
        let mut writes = Vec::new();
        let ok = apply_window_shadow_1bpp(config, window, shadow, pixel_at, |y, x_byte, data| {
            let start = (y as usize) * row_bytes + x_byte as usize;
            vram[start..start + data.len()].copy_from_slice(data);
            writes.push((y, x_byte, data.len()));
        });
        assert!(ok, "shadow buffer too small");
        (window, writes)
    }

    #[test]
    fn one_pixel_vertical_line_preserves_neighbor_bits() {
        let cfg = EpdPanelConfig::new(128, 64, 8, 1);
        let size = cfg.framebuffer_bytes();
        // Alternating bit pattern 0b1010_1010 across the whole screen.
        let mut shadow = vec![0xAA; size];
        let mut vram = shadow.clone();
        let before = vram.clone();

        let rect = IRect::new(3, 10, 1, 20);
        let (window, writes) = simulate_flush(cfg, rect, &mut shadow, &mut vram, |_x, _y| true);

        assert_eq!(window.aligned, IRect::new(0, 10, 8, 20));
        assert_eq!(window.x_start_byte, 0);
        assert_eq!(window.x_end_byte_exclusive, 1);
        assert!(window.has_padding());
        assert_eq!(writes.len(), 20);

        for y in 0..cfg.height as usize {
            for x in 0..cfg.width as usize {
                let expected = if x == 3 && (10..30).contains(&y) {
                    true
                } else {
                    decode_bit(&before, cfg.row_bytes(), x, y)
                };
                assert_eq!(
                    decode_bit(&vram, cfg.row_bytes(), x, y),
                    expected,
                    "pixel mismatch at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn bottom_right_corner_on_byte_aligned_panel() {
        let cfg = EpdPanelConfig::new(128, 64, 8, 4);
        let mut shadow = vec![0x55; cfg.framebuffer_bytes()];
        let mut vram = shadow.clone();
        let before = vram.clone();

        let rect = IRect::new(127, 63, 1, 1);
        let (window, writes) = simulate_flush(cfg, rect, &mut shadow, &mut vram, |_x, _y| true);

        assert_eq!(window.logical, IRect::new(127, 63, 1, 1));
        assert_eq!(window.aligned, IRect::new(120, 60, 8, 4));
        assert_eq!(window.x_start_byte, 15);
        assert_eq!(window.x_end_byte_exclusive, 16);
        assert_eq!(window.y_start, 60);
        assert_eq!(window.y_end_exclusive, 64);
        assert_eq!(writes.len(), 4);

        for y in 0..cfg.height as usize {
            for x in 0..cfg.width as usize {
                let expected = if x == 127 && y == 63 {
                    true
                } else {
                    decode_bit(&before, cfg.row_bytes(), x, y)
                };
                assert_eq!(decode_bit(&vram, cfg.row_bytes(), x, y), expected);
            }
        }
    }

    #[test]
    fn cross_byte_boundary_preserves_outer_pixels() {
        let cfg = EpdPanelConfig::new(64, 16, 8, 1);
        let mut shadow = vec![0xFF; cfg.framebuffer_bytes()];
        let mut vram = shadow.clone();
        let before = vram.clone();

        // Spans byte 0 (x=6,7) and byte 1 (x=8,9).
        let rect = IRect::new(6, 2, 4, 3);
        let (window, _) = simulate_flush(cfg, rect, &mut shadow, &mut vram, |_x, _y| false);

        assert_eq!(window.aligned, IRect::new(0, 2, 16, 3));
        assert_eq!(window.x_start_byte, 0);
        assert_eq!(window.x_end_byte_exclusive, 2);

        for y in 0..cfg.height as usize {
            for x in 0..cfg.width as usize {
                let expected = if (6..10).contains(&x) && (2..5).contains(&y) {
                    false
                } else {
                    decode_bit(&before, cfg.row_bytes(), x, y)
                };
                assert_eq!(decode_bit(&vram, cfg.row_bytes(), x, y), expected);
            }
        }
    }

    #[test]
    fn non_byte_multiple_panel_preserves_partial_tail_byte() {
        // 2.13" EPD typical width: 122px -> 16 bytes/row (last byte has 2 live bits + 6 pad bits).
        let cfg = EpdPanelConfig::new(122, 32, 8, 1);
        assert_eq!(cfg.row_bytes(), 16);

        // Pre-fill including pad bits (low 6 bits of byte 15).
        let mut shadow = vec![0x3C; cfg.framebuffer_bytes()];
        let mut vram = shadow.clone();
        let before = vram.clone();

        let rect = IRect::new(120, 5, 2, 1);
        let (window, writes) = simulate_flush(cfg, rect, &mut shadow, &mut vram, |x, _y| x == 121);

        assert_eq!(window.logical, IRect::new(120, 5, 2, 1));
        assert_eq!(window.aligned, IRect::new(120, 5, 2, 1));
        assert_eq!(window.x_start_byte, 15);
        assert_eq!(window.x_end_byte_exclusive, 16);
        assert_eq!(writes, vec![(5, 15, 1)]);

        // Bits 7..6 updated (x=120 -> 0, x=121 -> 1); pad bits 5..0 remain untouched (0x3C & 0x3F).
        let byte_idx = 5 * cfg.row_bytes() + 15;
        assert_eq!(vram[byte_idx] & 0x3F, before[byte_idx] & 0x3F);
        assert!(!decode_bit(&vram, cfg.row_bytes(), 120, 5));
        assert!(decode_bit(&vram, cfg.row_bytes(), 121, 5));
    }

    #[test]
    fn redraw_padding_source_is_preserved_in_window() {
        let cfg = EpdPanelConfig::new(122, 250, 8, 1);
        let window =
            project_damage(cfg, IRect::new(1, 1, 2, 2), EpdPaddingSource::Redraw).unwrap();
        assert_eq!(window.padding_source, EpdPaddingSource::Redraw);
        assert_eq!(window.aligned, IRect::new(0, 1, 8, 2));
        assert!(window.has_padding());
    }
}
