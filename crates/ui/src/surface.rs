//! Pure-CPU drawing surfaces (`StripBuffer`, `MonoPageBuffer`) and unified `Canvas` trait.
//!
//! Both generic pixel strips (for ST7789 RGB565 / Linux fbdev / desktop XRGB8888) and
//! u8g2-style vertical-byte monochrome pages (128 bytes for a 128x64 OLED) implement
//! [`Canvas`], so the exact same drawing code works across all hardware tiers.

use crate::IRect;
use crate::pixel::{Color, Pixel};

/// Unified CPU drawing target clipped to a physical-pixel tile/strip/page.
pub trait Canvas {
    /// Physical-pixel bounds currently backed by this buffer.
    fn clip_rect(&self) -> IRect;

    /// Clears the entire backing buffer to `color`.
    fn clear(&mut self, color: Color);

    /// Plots a single pixel at physical coordinates `(x, y)` if inside `clip_rect()`.
    fn set_pixel(&mut self, x: i32, y: i32, color: Color);

    /// Alpha-blends `fg` (`alpha` in `0..=255`) over the existing pixel at `(x, y)`.
    ///
    /// On color strip buffers (`Rgb565`, `Xrgb8888`), reads the underlying pixel and performs
    /// integer alpha compositing; on 1-bit monochrome pages, thresholds at `alpha >= 112`.
    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, fg: Color, alpha: u8) {
        if alpha >= 112 {
            self.set_pixel(x, y, fg);
        }
    }

    /// Blends a row-major `1 / 2 / 4 / 8 bpp` packed alpha mask (`width × height`) of `fg` at `pos`.
    ///
    /// Row-packed MSB-first per byte (each row padded OR tightly bit-packed across the glyph:
    /// here **tightly bit-packed MSB-first across `width * height` pixels** for minimum MCU Flash,
    /// matching `lv_font_conv` tight bitmap packing!).
    /// Hardware 2D blitters (`AcceleratedStripBuffer` / `DMA2D CM_A4`/`CM_A8`) override this directly!
    #[allow(clippy::too_many_arguments)]
    fn blend_alpha_mask(
        &mut self,
        pos: (i32, i32),
        width: usize,
        height: usize,
        bpp: u8,
        packed: &[u8],
        fg: Color,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) else {
            return;
        };
        let target = IRect::new(pos.0, pos.1, w, h).intersect(self.clip_rect());
        if target.is_empty() {
            return;
        }
        for py in target.y0..target.y1 {
            let row = py.abs_diff(pos.1) as usize;
            let Some(row_base) = row.checked_mul(width) else {
                continue;
            };
            for px in target.x0..target.x1 {
                let col = px.abs_diff(pos.0) as usize;
                let Some(p_idx) = row_base.checked_add(col) else {
                    continue;
                };
                let alpha = unpack_alpha_sample(packed, p_idx, bpp);
                if alpha > 0 {
                    self.blend_pixel(px, py, fg, alpha);
                }
            }
        }
    }

    /// Blends a row-major `1 / 2 / 4 / 8 bpp` packed alpha mask (`width × height`) of `fg` at
    /// `pos`, additionally clipped to `clip` (intersected with [`Self::clip_rect`]).
    ///
    /// [`ClippedCanvas`] forwards through this method so partially clipped masks still hit
    /// byte-unpacking and zero-byte-skipping fast paths on backing buffers such as [`StripBuffer`].
    #[allow(clippy::too_many_arguments)]
    fn blend_alpha_mask_clipped(
        &mut self,
        pos: (i32, i32),
        width: usize,
        height: usize,
        bpp: u8,
        packed: &[u8],
        fg: Color,
        clip: IRect,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) else {
            return;
        };
        let base_target = IRect::new(pos.0, pos.1, w, h).intersect(self.clip_rect());
        let target = base_target.intersect(clip);
        if target.is_empty() {
            return;
        }
        if target == base_target {
            self.blend_alpha_mask(pos, width, height, bpp, packed, fg);
            return;
        }
        for py in target.y0..target.y1 {
            let row = py.abs_diff(pos.1) as usize;
            let Some(row_base) = row.checked_mul(width) else {
                continue;
            };
            for px in target.x0..target.x1 {
                let col = px.abs_diff(pos.0) as usize;
                let Some(p_idx) = row_base.checked_add(col) else {
                    continue;
                };
                let alpha = unpack_alpha_sample(packed, p_idx, bpp);
                if alpha > 0 {
                    self.blend_pixel(px, py, fg, alpha);
                }
            }
        }
    }

    /// Fills an opaque rectangle clipped to `clip_rect()`.
    fn fill_rect(&mut self, rect: IRect, color: Color) {
        let clipped = rect.intersect(self.clip_rect());
        if clipped.is_empty() {
            return;
        }
        for y in clipped.y0..clipped.y1 {
            for x in clipped.x0..clipped.x1 {
                self.set_pixel(x, y, color);
            }
        }
    }

    /// Draws a horizontal line of length `w` starting at `(x, y)`.
    fn draw_hline(&mut self, x: i32, y: i32, w: i32, color: Color) {
        if w > 0 {
            self.fill_rect(IRect::new(x, y, w, 1), color);
        }
    }

    /// Draws a vertical line of length `h` starting at `(x, y)`.
    fn draw_vline(&mut self, x: i32, y: i32, h: i32, color: Color) {
        if h > 0 {
            self.fill_rect(IRect::new(x, y, 1, h), color);
        }
    }

    /// Draws a 1-pixel or `thickness`-pixel rectangle outline inside `rect`.
    fn stroke_rect(&mut self, rect: IRect, thickness: i32, color: Color) {
        if rect.is_empty() || thickness <= 0 {
            return;
        }
        let t = thickness.min(rect.width()).min(rect.height());
        // Top & bottom
        self.fill_rect(IRect::new(rect.x0, rect.y0, rect.width(), t), color);
        self.fill_rect(IRect::new(rect.x0, rect.y1 - t, rect.width(), t), color);
        // Left & right (between top and bottom)
        let inner_h = rect.height() - 2 * t;
        if inner_h > 0 {
            self.fill_rect(IRect::new(rect.x0, rect.y0 + t, t, inner_h), color);
            self.fill_rect(IRect::new(rect.x1 - t, rect.y0 + t, t, inner_h), color);
        }
    }

    /// Draws an opaque horizontal progress bar with `filled_px` filled pixels on the left.
    fn draw_bar(&mut self, rect: IRect, filled_px: u32, fg: Color, bg: Color) {
        if rect.is_empty() {
            return;
        }
        let split = rect.x0.saturating_add_unsigned(filled_px).min(rect.x1);
        if split > rect.x0 {
            self.fill_rect(
                IRect {
                    x0: rect.x0,
                    y0: rect.y0,
                    x1: split,
                    y1: rect.y1,
                },
                fg,
            );
        }
        if split < rect.x1 {
            self.fill_rect(
                IRect {
                    x0: split,
                    y0: rect.y0,
                    x1: rect.x1,
                    y1: rect.y1,
                },
                bg,
            );
        }
    }

    /// Draws a 1-bit row-major monochrome bitmap (`rect.width()` × `rect.height()`, MSB-first per row)
    /// inside `rect` using `fg` for 1-bits and optional `bg` for 0-bits.
    fn draw_bitmap_1bpp(&mut self, rect: IRect, data: &[u8], fg: Color, bg: Option<Color>) {
        let target = rect.intersect(self.clip_rect());
        if target.is_empty() {
            return;
        }
        let stride = (rect.width() as usize).div_ceil(8);
        for py in target.y0..target.y1 {
            let row_idx = (py - rect.y0) as usize;
            let row_start = row_idx * stride;
            for px in target.x0..target.x1 {
                let col_idx = (px - rect.x0) as usize;
                let byte_idx = row_start + (col_idx >> 3);
                if byte_idx >= data.len() {
                    continue;
                }
                let bit = (data[byte_idx] >> (7 - (col_idx & 7))) & 1;
                if bit != 0 {
                    self.set_pixel(px, py, fg);
                } else if let Some(bg_color) = bg {
                    self.set_pixel(px, py, bg_color);
                }
            }
        }
    }
}

/// Row-major CPU pixel strip buffer backed by a caller-owned slice `&mut [P]`.
///
/// Works for `Mono1`, `Rgb565` (e.g. 284x4 = 1136 pixels = 2272 bytes), and `Xrgb8888`.
pub struct StripBuffer<'a, P: Pixel> {
    rect: IRect,
    pixels: &'a mut [P],
}

impl<'a, P: Pixel> StripBuffer<'a, P> {
    /// Binds `rect` to the leading `rect.width() * rect.height()` elements of `buf`.
    ///
    /// Returns `None` if `rect` is empty or `buf` is too small.
    pub fn new(rect: IRect, buf: &'a mut [P]) -> Option<Self> {
        if rect.is_empty() {
            return None;
        }
        let count = (rect.width() as usize).checked_mul(rect.height() as usize)?;
        if buf.len() < count {
            return None;
        }
        Some(Self {
            rect,
            pixels: &mut buf[..count],
        })
    }

    /// Physical pixel bounds of this strip.
    #[inline]
    pub fn rect(&self) -> IRect {
        self.rect
    }

    /// Rendered row-major pixels (`width * height` elements).
    #[inline]
    pub fn pixels(&self) -> &[P] {
        self.pixels
    }

    /// Mutable row-major pixel slice (used by hardware 2D blitters / DMA2D).
    #[inline]
    pub fn pixels_mut(&mut self) -> &mut [P] {
        self.pixels
    }

    /// Blits a row-major `src_w × src_h` pixel image scaled `2×` (integer nearest-neighbor) with
    /// top-left placed at physical coordinates `(origin_x, origin_y)`, clipped to `self.rect()`.
    ///
    /// Each visible source row is horizontally doubled once and reused on the second destination
    /// row of the pair via `copy_from_slice` whenever both rows lie inside this strip. Negative
    /// origins, odd/even clip edges, and empty or truncated `src` slices are handled safely without
    /// panicking.
    pub fn blit_2x(
        &mut self,
        origin_x: i32,
        origin_y: i32,
        src_w: usize,
        src_h: usize,
        src: &[P],
    ) {
        if src_w == 0 || src_h == 0 || src.is_empty() {
            return;
        }
        let dst_x0 = origin_x as i64;
        let dst_y0 = origin_y as i64;
        let dst_w = (src_w as u64).saturating_mul(2).min(i64::MAX as u64) as i64;
        let dst_h = (src_h as u64).saturating_mul(2).min(i64::MAX as u64) as i64;
        let dst_x1 = dst_x0.saturating_add(dst_w);
        let dst_y1 = dst_y0.saturating_add(dst_h);

        let clip_x0 = (self.rect.x0 as i64).max(dst_x0);
        let clip_y0 = (self.rect.y0 as i64).max(dst_y0);
        let clip_x1 = (self.rect.x1 as i64).min(dst_x1);
        let clip_y1 = (self.rect.y1 as i64).min(dst_y1);
        if clip_x0 >= clip_x1 || clip_y0 >= clip_y1 {
            return;
        }

        let stride = self.rect.width() as usize;
        let x_off = (clip_x0 - self.rect.x0 as i64) as usize;
        let start_sx = (clip_x0 - dst_x0) as usize;
        let end_sx = (clip_x1 - dst_x0) as usize;
        let mut prev_written_w = 0usize;

        for j in clip_y0..clip_y1 {
            let rel_y = (j - dst_y0) as usize;
            let dst_row = (j - self.rect.y0 as i64) as usize * stride + x_off;
            if (rel_y & 1) == 1 && j > clip_y0 {
                if prev_written_w > 0 {
                    let prev_row = dst_row - stride;
                    let (head, tail) = self.pixels.split_at_mut(dst_row);
                    tail[..prev_written_w]
                        .copy_from_slice(&head[prev_row..prev_row + prev_written_w]);
                }
                continue;
            }

            let sy = rel_y >> 1;
            let Some(row_start) = sy.checked_mul(src_w) else {
                break;
            };
            if row_start >= src.len() {
                break;
            }
            let row_end = row_start.saturating_add(src_w).min(src.len());
            let src_row = &src[row_start..row_end];
            let row_end_sx = end_sx.min(src_row.len().saturating_mul(2));
            if start_sx >= row_end_sx {
                prev_written_w = 0;
                continue;
            }
            let row_w = row_end_sx - start_sx;
            prev_written_w = row_w;

            let dst_slice = &mut self.pixels[dst_row..dst_row + row_w];
            let mut sx = start_sx;
            let dst_mid = if (sx & 1) == 1 {
                dst_slice[0] = src_row[sx >> 1];
                sx += 1;
                &mut dst_slice[1..]
            } else {
                dst_slice
            };

            let src_start = sx >> 1;
            let (pairs, rem) = dst_mid.as_chunks_mut::<2>();
            let pair_count = pairs.len();
            for (pair, &px) in pairs
                .iter_mut()
                .zip(&src_row[src_start..src_start + pair_count])
            {
                *pair = [px, px];
            }
            if let Some(last) = rem.first_mut() {
                *last = src_row[src_start + pair_count];
            }
        }
    }
}

/// Unpacks sample `p_idx` from a tightly MSB-first bit-packed `1 / 2 / 4 / 8 bpp` alpha slice to `0..=255`.
#[inline]
pub fn unpack_alpha_sample(packed: &[u8], p_idx: usize, bpp: u8) -> u8 {
    match bpp {
        8 => packed.get(p_idx).copied().unwrap_or(0),
        4 => {
            let b = packed.get(p_idx >> 1).copied().unwrap_or(0);
            let nib = if (p_idx & 1) == 0 { b >> 4 } else { b & 0x0F };
            nib * 17 // 0..15 -> 0..255
        }
        2 => {
            let b = packed.get(p_idx >> 2).copied().unwrap_or(0);
            let shift = 6 - ((p_idx & 3) << 1);
            ((b >> shift) & 0x03) * 85 // 0..3 -> 0..255
        }
        1 => {
            let b = packed.get(p_idx >> 3).copied().unwrap_or(0);
            let bit = (b >> (7 - (p_idx & 7))) & 1;
            if bit != 0 { 255 } else { 0 }
        }
        _ => 0,
    }
}

impl<P: Pixel> Canvas for StripBuffer<'_, P> {
    #[inline]
    fn clip_rect(&self) -> IRect {
        self.rect
    }

    #[inline]
    fn clear(&mut self, color: Color) {
        self.pixels.fill(P::from_color(color));
    }

    #[inline]
    fn set_pixel(&mut self, x: i32, y: i32, color: Color) {
        if !self.rect.contains(x, y) {
            return;
        }
        let w = self.rect.width() as usize;
        let idx = (y - self.rect.y0) as usize * w + (x - self.rect.x0) as usize;
        self.pixels[idx] = P::from_color(color);
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, fg: Color, alpha: u8) {
        if alpha == 0 || !self.rect.contains(x, y) {
            return;
        }
        let w = self.rect.width() as usize;
        let idx = (y - self.rect.y0) as usize * w + (x - self.rect.x0) as usize;
        self.pixels[idx].blend_mask(fg, alpha);
    }

    fn blend_alpha_mask(
        &mut self,
        pos: (i32, i32),
        width: usize,
        height: usize,
        bpp: u8,
        packed: &[u8],
        fg: Color,
    ) {
        self.blend_alpha_mask_clipped(pos, width, height, bpp, packed, fg, self.rect);
    }

    fn blend_alpha_mask_clipped(
        &mut self,
        pos: (i32, i32),
        width: usize,
        height: usize,
        bpp: u8,
        packed: &[u8],
        fg: Color,
        clip: IRect,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) else {
            return;
        };
        let clip = IRect::new(pos.0, pos.1, w, h)
            .intersect(self.rect)
            .intersect(clip);
        if clip.is_empty() {
            return;
        }
        let stride = self.rect.width() as usize;
        for y in clip.y0..clip.y1 {
            let start =
                (y.abs_diff(self.rect.y0) as usize) * stride + (clip.x0.abs_diff(self.rect.x0) as usize);
            let row = &mut self.pixels[start..start + clip.width() as usize];
            let Some(src) = (y.abs_diff(pos.1) as usize)
                .checked_mul(width)
                .and_then(|r| r.checked_add(clip.x0.abs_diff(pos.0) as usize))
            else {
                continue;
            };
            match bpp {
                8 => {
                    for (pixel, &alpha) in row.iter_mut().zip(packed.get(src..).unwrap_or_default())
                    {
                        if alpha != 0 {
                            pixel.blend_mask(fg, alpha);
                        }
                    }
                }
                4 => {
                    // A clipped row can start in the low nibble of the previous byte.
                    let (head, rest) = row.split_at_mut(src & 1);
                    if let Some(pixel) = head.first_mut() {
                        pixel.blend_mask(fg, unpack_alpha_sample(packed, src, 4));
                    }
                    let bytes = packed.get(src.div_ceil(2)..).unwrap_or_default();
                    for (pair, &byte) in rest.chunks_mut(2).zip(bytes) {
                        if byte == 0 {
                            continue;
                        }
                        pair[0].blend_mask(fg, (byte >> 4) * 17);
                        if let Some(pixel) = pair.get_mut(1) {
                            pixel.blend_mask(fg, (byte & 15) * 17);
                        }
                    }
                }
                2 => {
                    let head_len = ((4 - (src & 3)) & 3).min(row.len());
                    let (head, rest) = row.split_at_mut(head_len);
                    for (i, pixel) in head.iter_mut().enumerate() {
                        pixel.blend_mask(fg, unpack_alpha_sample(packed, src + i, 2));
                    }
                    let bytes = packed.get(src.div_ceil(4)..).unwrap_or_default();
                    for (chunk, &byte) in rest.chunks_mut(4).zip(bytes) {
                        if byte == 0 {
                            continue;
                        }
                        for (k, pixel) in chunk.iter_mut().enumerate() {
                            let alpha = ((byte >> (6 - (k << 1))) & 0x03) * 85;
                            pixel.blend_mask(fg, alpha);
                        }
                    }
                }
                1 => {
                    let head_len = ((8 - (src & 7)) & 7).min(row.len());
                    let (head, rest) = row.split_at_mut(head_len);
                    for (i, pixel) in head.iter_mut().enumerate() {
                        pixel.blend_mask(fg, unpack_alpha_sample(packed, src + i, 1));
                    }
                    let bytes = packed.get(src.div_ceil(8)..).unwrap_or_default();
                    let fg_px = P::from_color(fg);
                    for (chunk, &byte) in rest.chunks_mut(8).zip(bytes) {
                        if byte == 0 {
                            continue;
                        }
                        if byte == 0xFF {
                            chunk.fill(fg_px);
                            continue;
                        }
                        for (k, pixel) in chunk.iter_mut().enumerate() {
                            if (byte >> (7 - k)) & 1 != 0 {
                                *pixel = fg_px;
                            }
                        }
                    }
                }
                _ => {
                    for (i, pixel) in row.iter_mut().enumerate() {
                        pixel.blend_mask(fg, unpack_alpha_sample(packed, src + i, bpp));
                    }
                }
            }
        }
    }

    fn fill_rect(&mut self, rect: IRect, color: Color) {
        let clipped = rect.intersect(self.rect);
        if clipped.is_empty() {
            return;
        }
        let pixel = P::from_color(color);
        let stride = self.rect.width() as usize;
        let x_start = (clipped.x0 - self.rect.x0) as usize;
        let x_end = (clipped.x1 - self.rect.x0) as usize;
        for y in clipped.y0..clipped.y1 {
            let row_offset = (y - self.rect.y0) as usize * stride;
            self.pixels[row_offset + x_start..row_offset + x_end].fill(pixel);
        }
    }
}

/// u8g2 / SSD1306-compatible 1-bit vertical-byte page buffer.
///
/// Each byte encodes 8 vertical pixels (`bit 0` = `y0`, `bit 7` = `y0 + 7`).
/// For a 128×64 OLED, a full-width page buffer is only **128 bytes** on the stack!
pub struct MonoPageBuffer<'a> {
    page: u8,
    rect: IRect,
    bytes: &'a mut [u8],
}

impl<'a> MonoPageBuffer<'a> {
    /// Binds a page slice (`rect.height() <= 8`, `rect.y0 == page * 8`) to `buf`.
    ///
    /// Returns `None` if `rect` is empty, taller than 8 pixels, or `buf.len() < rect.width()`.
    pub fn new(page: u8, rect: IRect, buf: &'a mut [u8]) -> Option<Self> {
        if rect.is_empty() || rect.height() > 8 || rect.y0 != (page as i32) * 8 {
            return None;
        }
        let w = rect.width() as usize;
        if buf.len() < w {
            return None;
        }
        Some(Self {
            page,
            rect,
            bytes: &mut buf[..w],
        })
    }

    /// Page index (`0..=7` for 64px tall OLEDs).
    #[inline]
    pub fn page(&self) -> u8 {
        self.page
    }

    /// Physical pixel bounds of this page slice.
    #[inline]
    pub fn rect(&self) -> IRect {
        self.rect
    }

    /// Vertical-byte-packed pixels ready to transmit over I2C/SPI to SSD1306/SH1106.
    #[inline]
    pub fn bytes(&self) -> &[u8] {
        self.bytes
    }
}

impl Canvas for MonoPageBuffer<'_> {
    #[inline]
    fn clip_rect(&self) -> IRect {
        self.rect
    }

    #[inline]
    fn clear(&mut self, color: Color) {
        let on = color.to_mono1().0;
        let fill_byte = if on {
            let h = self.rect.height() as u32;
            if h >= 8 { 0xFF } else { ((1u16 << h) - 1) as u8 }
        } else {
            0x00
        };
        self.bytes.fill(fill_byte);
    }

    #[inline]
    fn set_pixel(&mut self, x: i32, y: i32, color: Color) {
        if !self.rect.contains(x, y) {
            return;
        }
        let col = (x - self.rect.x0) as usize;
        let bit = 1u8 << ((y - self.rect.y0) as u8);
        if color.to_mono1().0 {
            self.bytes[col] |= bit;
        } else {
            self.bytes[col] &= !bit;
        }
    }

    fn fill_rect(&mut self, rect: IRect, color: Color) {
        let clipped = rect.intersect(self.rect);
        if clipped.is_empty() {
            return;
        }
        let y_start = (clipped.y0 - self.rect.y0) as u32;
        let y_len = clipped.height() as u32;
        let mask = (((1u16 << y_len) - 1) << y_start) as u8;
        let x_start = (clipped.x0 - self.rect.x0) as usize;
        let x_end = (clipped.x1 - self.rect.x0) as usize;
        if color.to_mono1().0 {
            for b in &mut self.bytes[x_start..x_end] {
                *b |= mask;
            }
        } else {
            for b in &mut self.bytes[x_start..x_end] {
                *b &= !mask;
            }
        }
    }
}

/// Zero-overhead sub-region clipped view over any [`Canvas`].
///
/// Used by animated reveals (`collapsible`, `accordion`) and pixel-gliding viewports (`list_smooth`)
/// so partially revealed children never bleed outside their animated clip box.
pub struct ClippedCanvas<'a, C: Canvas + ?Sized> {
    inner: &'a mut C,
    clip: IRect,
}

impl<'a, C: Canvas + ?Sized> ClippedCanvas<'a, C> {
    /// Intersects `sub_clip` with `inner.clip_rect()`.
    #[inline]
    pub fn new(inner: &'a mut C, sub_clip: IRect) -> Self {
        let clip = inner.clip_rect().intersect(sub_clip);
        Self { inner, clip }
    }
}

impl<C: Canvas + ?Sized> Canvas for ClippedCanvas<'_, C> {
    #[inline]
    fn clip_rect(&self) -> IRect {
        self.clip
    }

    fn clear(&mut self, color: Color) {
        if !self.clip.is_empty() {
            self.inner.fill_rect(self.clip, color);
        }
    }

    #[inline]
    fn set_pixel(&mut self, x: i32, y: i32, color: Color) {
        if self.clip.contains(x, y) {
            self.inner.set_pixel(x, y, color);
        }
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, fg: Color, alpha: u8) {
        if self.clip.contains(x, y) {
            self.inner.blend_pixel(x, y, fg, alpha);
        }
    }

    fn blend_alpha_mask(
        &mut self,
        pos: (i32, i32),
        width: usize,
        height: usize,
        bpp: u8,
        packed: &[u8],
        fg: Color,
    ) {
        self.blend_alpha_mask_clipped(pos, width, height, bpp, packed, fg, self.clip);
    }

    fn blend_alpha_mask_clipped(
        &mut self,
        pos: (i32, i32),
        width: usize,
        height: usize,
        bpp: u8,
        packed: &[u8],
        fg: Color,
        clip: IRect,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let effective = self.clip.intersect(clip);
        if effective.is_empty() {
            return;
        }
        self.inner
            .blend_alpha_mask_clipped(pos, width, height, bpp, packed, fg, effective);
    }

    fn fill_rect(&mut self, rect: IRect, color: Color) {
        let clipped = rect.intersect(self.clip);
        if !clipped.is_empty() {
            self.inner.fill_rect(clipped, color);
        }
    }
}

#[cfg(test)]
mod mask_tests {
    use super::*;
    use crate::Rgb565;

    #[test]
    fn packed_blend_matches_expanded_channels() {
        for value in 0..=u16::MAX {
            let bg = Rgb565(value);
            let fg = Color::rgb(value as u8, 253, (value >> 8) as u8);
            for alpha in [0, 1, 17, 127, 128, 238, 254, 255] {
                let mut actual = bg;
                actual.blend_mask(fg, alpha);
                assert_eq!(
                    actual,
                    Color::blend_over(bg.to_color(), fg, alpha).to_rgb565()
                );
            }
        }
    }

    #[test]
    fn odd_clipped_masks_match_scalar_including_truncated_input() {
        let data = [0x1f, 0x40, 0xac, 0x73, 0x51, 0xe0, 0xb2, 0x6a];
        for bpp in [1, 2, 4, 8] {
            for x in 0..3 {
                for n in 0..=data.len() {
                    let mut buf = [Rgb565(0x3821); 9];
                    let mut strip = StripBuffer::new(IRect::new(x, 0, 3, 3), &mut buf).unwrap();
                    strip.blend_alpha_mask((0, 0), 5, 3, bpp, &data[..n], Color::WHITE);
                    for (i, pixel) in buf.iter().enumerate() {
                        let src = i / 3 * 5 + i % 3 + x as usize;
                        let a = unpack_alpha_sample(&data[..n], src, bpp);
                        assert_eq!(
                            *pixel,
                            Color::blend_over(Rgb565(0x3821).to_color(), Color::WHITE, a)
                                .to_rgb565()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn q16_matches_linear_ramp_in_both_directions() {
        let a = Color::rgba(1, 254, 0, 255);
        let b = Color::rgba(254, 1, 255, 0);
        for t in 0..=65536 {
            assert_eq!(a.lerp_q16(b, t), a.lerp(b, t as f32 / 65536.0));
        }
        assert_eq!(a.lerp_q16(b, u32::MAX), b);
    }

    /// Wrapper that deliberately omits `blend_alpha_mask` to exercise `Canvas::blend_alpha_mask` fallback.
    struct FallbackCanvas<'a, C: Canvas>(&'a mut C);

    impl<C: Canvas> Canvas for FallbackCanvas<'_, C> {
        fn clip_rect(&self) -> IRect {
            self.0.clip_rect()
        }
        fn clear(&mut self, color: Color) {
            self.0.clear(color);
        }
        fn set_pixel(&mut self, x: i32, y: i32, color: Color) {
            self.0.set_pixel(x, y, color);
        }
        fn blend_pixel(&mut self, x: i32, y: i32, fg: Color, alpha: u8) {
            self.0.blend_pixel(x, y, fg, alpha);
        }
        fn fill_rect(&mut self, rect: IRect, color: Color) {
            self.0.fill_rect(rect, color);
        }
    }

    #[test]
    fn rgb565_strip_and_clipped_canvas_match_fallback_across_all_bpps() {
        let mask_data = [
            0x00, 0xff, 0x1f, 0x40, 0xac, 0x73, 0x51, 0xe0, 0xb2, 0x6a, 0x0f, 0xf0, 0x81, 0x3c,
            0x95, 0x27,
        ];
        let colors = [
            Color::WHITE,
            Color::BLACK,
            Color::rgb(0x3a, 0x9f, 0xd4),
            Color::rgb(0xef, 0x44, 0x44),
        ];
        let strip_rect = IRect::new(10, 20, 11, 7);
        let positions = [(10, 20), (11, 21), (7, 18), (15, 23), (20, 26), (0, 0)];

        for bpp in [1u8, 2, 4, 8] {
            for &fg in &colors {
                for &(mx, my) in &positions {
                    for (mw, mh) in [(1, 1), (5, 3), (9, 5), (13, 4)] {
                        let mut fast_buf = [Rgb565(0); 77];
                        let mut ref_buf = [Rgb565(0); 77];
                        for (i, p) in fast_buf.iter_mut().enumerate() {
                            *p = Rgb565(((i as u16).wrapping_mul(0x1357)).wrapping_add(0x2468));
                        }
                        ref_buf.copy_from_slice(&fast_buf);

                        let mut fast_strip = StripBuffer::new(strip_rect, &mut fast_buf).unwrap();
                        let mut ref_strip = StripBuffer::new(strip_rect, &mut ref_buf).unwrap();

                        fast_strip.blend_alpha_mask((mx, my), mw, mh, bpp, &mask_data, fg);
                        FallbackCanvas(&mut ref_strip).blend_alpha_mask(
                            (mx, my),
                            mw,
                            mh,
                            bpp,
                            &mask_data,
                            fg,
                        );
                        assert_eq!(
                            fast_strip.pixels(),
                            ref_strip.pixels(),
                            "mismatch for bpp={bpp} fg={fg:?} pos=({mx},{my}) size={mw}x{mh}"
                        );

                        // Also verify ClippedCanvas (both interior and sub-clipped).
                        let sub_clip = IRect::new(11, 21, 7, 4);
                        ClippedCanvas::new(&mut fast_strip, sub_clip).blend_alpha_mask(
                            (mx, my),
                            mw,
                            mh,
                            bpp,
                            &mask_data,
                            fg,
                        );
                        let mut ref_clipped = ClippedCanvas::new(&mut ref_strip, sub_clip);
                        FallbackCanvas(&mut ref_clipped).blend_alpha_mask(
                            (mx, my),
                            mw,
                            mh,
                            bpp,
                            &mask_data,
                            fg,
                        );
                        assert_eq!(
                            fast_buf, ref_buf,
                            "ClippedCanvas mismatch for bpp={bpp} fg={fg:?} pos=({mx},{my}) size={mw}x{mh}"
                        );
                    }
                }
            }
        }
    }

    /// Spy canvas that tracks whether `ClippedCanvas` routes partial clips through the fast
    /// `blend_alpha_mask_clipped` path instead of falling back to per-pixel `blend_pixel`.
    struct SpyCanvas<'a, C: Canvas> {
        inner: &'a mut C,
        blend_pixel_calls: usize,
        blend_mask_calls: usize,
        blend_mask_clipped_calls: usize,
    }

    impl<'a, C: Canvas> SpyCanvas<'a, C> {
        fn new(inner: &'a mut C) -> Self {
            Self {
                inner,
                blend_pixel_calls: 0,
                blend_mask_calls: 0,
                blend_mask_clipped_calls: 0,
            }
        }
    }

    impl<C: Canvas> Canvas for SpyCanvas<'_, C> {
        fn clip_rect(&self) -> IRect {
            self.inner.clip_rect()
        }
        fn clear(&mut self, color: Color) {
            self.inner.clear(color);
        }
        fn set_pixel(&mut self, x: i32, y: i32, color: Color) {
            self.inner.set_pixel(x, y, color);
        }
        fn blend_pixel(&mut self, x: i32, y: i32, fg: Color, alpha: u8) {
            self.blend_pixel_calls += 1;
            self.inner.blend_pixel(x, y, fg, alpha);
        }
        fn fill_rect(&mut self, rect: IRect, color: Color) {
            self.inner.fill_rect(rect, color);
        }
        fn blend_alpha_mask(
            &mut self,
            pos: (i32, i32),
            width: usize,
            height: usize,
            bpp: u8,
            packed: &[u8],
            fg: Color,
        ) {
            self.blend_mask_calls += 1;
            self.inner
                .blend_alpha_mask(pos, width, height, bpp, packed, fg);
        }
        fn blend_alpha_mask_clipped(
            &mut self,
            pos: (i32, i32),
            width: usize,
            height: usize,
            bpp: u8,
            packed: &[u8],
            fg: Color,
            clip: IRect,
        ) {
            self.blend_mask_clipped_calls += 1;
            self.inner
                .blend_alpha_mask_clipped(pos, width, height, bpp, packed, fg, clip);
        }
    }

    #[test]
    fn clipped_canvas_partial_clip_uses_fast_path_including_nested() {
        let mask_data = [
            0x00, 0xff, 0x1f, 0x40, 0xac, 0x73, 0x51, 0xe0, 0xb2, 0x6a, 0x0f, 0xf0, 0x81, 0x3c,
            0x95, 0x27,
        ];
        let strip_rect = IRect::new(0, 0, 16, 12);
        let mut buf = [Rgb565(0x1234); 192];
        let mut strip = StripBuffer::new(strip_rect, &mut buf).unwrap();
        let mut spy = SpyCanvas::new(&mut strip);

        // Partial clip on all 4 edges via single ClippedCanvas.
        {
            let mut clipped = ClippedCanvas::new(&mut spy, IRect::new(4, 3, 7, 5));
            for bpp in [1u8, 2, 4, 8] {
                clipped.blend_alpha_mask((2, 1), 11, 9, bpp, &mask_data, Color::WHITE);
            }
        }
        assert_eq!(spy.blend_mask_clipped_calls, 4);
        assert_eq!(spy.blend_pixel_calls, 0);

        // Partial clip via nested ClippedCanvas (3 levels deep).
        {
            let mut c1 = ClippedCanvas::new(&mut spy, IRect::new(2, 2, 12, 8));
            let mut c2 = ClippedCanvas::new(&mut c1, IRect::new(5, 3, 9, 6));
            let mut c3 = ClippedCanvas::new(&mut c2, IRect::new(6, 4, 5, 4));
            for bpp in [1u8, 2, 4, 8] {
                c3.blend_alpha_mask((3, 2), 11, 7, bpp, &mask_data, Color::rgb(0x20, 0xc0, 0x90));
            }
        }
        assert_eq!(spy.blend_mask_clipped_calls, 8);
        assert_eq!(spy.blend_pixel_calls, 0);
    }

    #[test]
    fn clipped_canvas_partial_clip_edges_negative_truncated_empty_and_nested_match_fallback() {
        let mask_data = [
            0x00, 0xff, 0x1f, 0x40, 0xac, 0x73, 0x51, 0xe0, 0xb2, 0x6a, 0x0f, 0xf0, 0x81, 0x3c,
            0x95, 0x27, 0x00, 0x5a, 0xc3, 0xfe,
        ];
        let strip_rects = [IRect::new(-6, -4, 13, 9), IRect::new(10, 20, 13, 9)];
        let fg = Color::rgb(0x3a, 0x9f, 0xd4);

        for &strip_rect in &strip_rects {
            let x0 = strip_rect.x0;
            let y0 = strip_rect.y0;
            let clips = [
                IRect::EMPTY,
                IRect::new(x0 + 50, y0 + 50, 4, 4), // disjoint
                IRect::new(x0 + 3, y0, 10, 9),      // left clip
                IRect::new(x0, y0, 9, 9),           // right clip
                IRect::new(x0, y0 + 2, 13, 7),      // top clip
                IRect::new(x0, y0, 13, 6),          // bottom clip
                IRect::new(x0 + 2, y0 + 2, 7, 5),   // all 4 edges clipped
                IRect::new(x0 + 5, y0 + 4, 1, 1),   // single pixel
            ];
            let masks = [
                ((x0 - 3, y0 - 2), 9usize, 7usize),
                ((x0 - 1, y0 + 1), 11, 5),
                ((x0 + 1, y0 - 1), 13, 9),
                ((x0 + 4, y0 + 3), 5, 3),
            ];

            for bpp in [1u8, 2, 4, 8] {
                for &clip1 in &clips {
                    for &(pos, mw, mh) in &masks {
                        for trunc in [0usize, 1, 3, 7, mask_data.len()] {
                            let slice = &mask_data[..trunc];
                            let mut fast_buf = [Rgb565(0); 117];
                            let mut ref_buf = [Rgb565(0); 117];
                            for (i, p) in fast_buf.iter_mut().enumerate() {
                                *p = Rgb565(((i as u16).wrapping_mul(0x271b)).wrapping_add(0x1043));
                            }
                            ref_buf.copy_from_slice(&fast_buf);

                            let mut fast_strip =
                                StripBuffer::new(strip_rect, &mut fast_buf).unwrap();
                            let mut ref_strip = StripBuffer::new(strip_rect, &mut ref_buf).unwrap();

                            // Single ClippedCanvas
                            ClippedCanvas::new(&mut fast_strip, clip1)
                                .blend_alpha_mask(pos, mw, mh, bpp, slice, fg);
                            let mut ref_c1 = ClippedCanvas::new(&mut ref_strip, clip1);
                            FallbackCanvas(&mut ref_c1)
                                .blend_alpha_mask(pos, mw, mh, bpp, slice, fg);
                            assert_eq!(
                                fast_buf, ref_buf,
                                "single clip mismatch: strip={strip_rect:?} clip={clip1:?} pos={pos:?} size={mw}x{mh} bpp={bpp} trunc={trunc}"
                            );

                            // Nested ClippedCanvas (2 levels)
                            let clip2 = IRect::new(x0 + 3, y0 + 1, 7, 6);
                            {
                                let mut fast_strip =
                                    StripBuffer::new(strip_rect, &mut fast_buf).unwrap();
                                let mut inner = ClippedCanvas::new(&mut fast_strip, clip1);
                                ClippedCanvas::new(&mut inner, clip2)
                                    .blend_alpha_mask(pos, mw, mh, bpp, slice, fg);
                            }
                            {
                                let mut ref_strip =
                                    StripBuffer::new(strip_rect, &mut ref_buf).unwrap();
                                let mut inner = ClippedCanvas::new(&mut ref_strip, clip1);
                                let mut outer = ClippedCanvas::new(&mut inner, clip2);
                                FallbackCanvas(&mut outer)
                                    .blend_alpha_mask(pos, mw, mh, bpp, slice, fg);
                            }
                            assert_eq!(
                                fast_buf, ref_buf,
                                "nested clip mismatch: strip={strip_rect:?} clip1={clip1:?} clip2={clip2:?} pos={pos:?} size={mw}x{mh} bpp={bpp} trunc={trunc}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn default_blend_alpha_mask_clipped_respects_extra_clip() {
        let mask = [0xffu8; 25];
        let rect = IRect::new(0, 0, 10, 8);
        let mut fast_buf = [crate::Xrgb8888(0x0011_2233); 80];
        let mut ref_buf = fast_buf;
        let sub_clip = IRect::new(2, 2, 4, 3);
        let fg = Color::rgb(0xe0, 0x50, 0x20);

        {
            let mut strip = StripBuffer::new(rect, &mut fast_buf).unwrap();
            FallbackCanvas(&mut strip).blend_alpha_mask_clipped(
                (1, 1),
                5,
                5,
                8,
                &mask,
                fg,
                sub_clip,
            );
        }
        {
            let mut strip = StripBuffer::new(rect, &mut ref_buf).unwrap();
            let mut clipped = ClippedCanvas::new(&mut strip, sub_clip);
            FallbackCanvas(&mut clipped).blend_alpha_mask((1, 1), 5, 5, 8, &mask, fg);
        }
        assert_eq!(fast_buf, ref_buf);
    }

    fn blit_2x_scalar<P: Pixel>(
        rect: IRect,
        pixels: &mut [P],
        origin_x: i32,
        origin_y: i32,
        src_w: usize,
        src_h: usize,
        src: &[P],
    ) {
        if src_w == 0 || src_h == 0 || src.is_empty() {
            return;
        }
        let stride = rect.width() as usize;
        for dy in rect.y0..rect.y1 {
            let rel_y = dy as i64 - origin_y as i64;
            if rel_y < 0 {
                continue;
            }
            let sy = (rel_y as usize) >> 1;
            if sy >= src_h {
                continue;
            }
            for dx in rect.x0..rect.x1 {
                let rel_x = dx as i64 - origin_x as i64;
                if rel_x < 0 {
                    continue;
                }
                let sx = (rel_x as usize) >> 1;
                if sx >= src_w {
                    continue;
                }
                if let Some(idx) = sy.checked_mul(src_w).and_then(|r| r.checked_add(sx))
                    && let Some(&px) = src.get(idx)
                {
                    let dst_idx = (dy - rect.y0) as usize * stride + (dx - rect.x0) as usize;
                    pixels[dst_idx] = px;
                }
            }
        }
    }

    #[test]
    fn blit_2x_matches_scalar_across_origins_clipping_and_parity() {
        let strip_rects = [
            IRect::new(10, 20, 11, 7),  // odd width & height
            IRect::new(-5, -4, 9, 6),   // negative strip origin
            IRect::new(3, 7, 13, 1),    // single-row strip
            IRect::new(3, 7, 1, 9),     // single-column strip
            IRect::new(3, 7, 1, 1),     // 1x1 strip
            IRect::new(0, 0, 16, 4),    // 4-row ST7789-style strip
        ];
        let src_sizes = [(1usize, 1usize), (1, 4), (4, 1), (3, 3), (5, 4), (7, 6)];

        let mut src_rgb = [Rgb565(0); 42];
        for (i, p) in src_rgb.iter_mut().enumerate() {
            *p = Rgb565(((i as u16).wrapping_mul(0x3b21)).wrapping_add(0x0107));
        }

        for &strip_rect in &strip_rects {
            let count = (strip_rect.width() * strip_rect.height()) as usize;
            for &(sw, sh) in &src_sizes {
                let src = &src_rgb[..sw * sh];
                let dw = (sw * 2) as i32;
                let dh = (sh * 2) as i32;
                let ox_candidates = [
                    strip_rect.x0 - dw - 2,     // completely left
                    strip_rect.x0 - dw,         // touching left edge (disjoint)
                    strip_rect.x0 - dw + 1,     // 1px overlap on left (odd)
                    strip_rect.x0 - 3,          // odd left clip
                    strip_rect.x0 - 2,          // even left clip
                    strip_rect.x0 - 1,          // 1px left clip (odd)
                    strip_rect.x0,              // flush left (even)
                    strip_rect.x0 + 1,          // interior odd
                    strip_rect.x0 + 2,          // interior even
                    strip_rect.x1 - dw + 1,     // 1px right clip
                    strip_rect.x1 - 2,          // 2px right overlap
                    strip_rect.x1 - 1,          // 1px right overlap
                    strip_rect.x1,              // touching right edge (disjoint)
                    strip_rect.x1 + 3,          // completely right
                ];
                let oy_candidates = [
                    strip_rect.y0 - dh - 2,     // completely above
                    strip_rect.y0 - dh,         // touching top edge (disjoint)
                    strip_rect.y0 - dh + 1,     // 1px overlap on top (odd)
                    strip_rect.y0 - 3,          // odd top clip
                    strip_rect.y0 - 2,          // even top clip
                    strip_rect.y0 - 1,          // 1px top clip (odd)
                    strip_rect.y0,              // flush top (even)
                    strip_rect.y0 + 1,          // interior odd
                    strip_rect.y0 + 2,          // interior even
                    strip_rect.y1 - dh + 1,     // 1px bottom clip
                    strip_rect.y1 - 2,          // 2px bottom overlap
                    strip_rect.y1 - 1,          // 1px bottom overlap
                    strip_rect.y1,              // touching bottom edge (disjoint)
                    strip_rect.y1 + 3,          // completely below
                ];

                for &ox in &ox_candidates {
                    for &oy in &oy_candidates {
                        let mut fast_buf = [Rgb565(0); 96];
                        let mut ref_buf = [Rgb565(0); 96];
                        for (i, p) in fast_buf[..count].iter_mut().enumerate() {
                            *p = Rgb565(((i as u16).wrapping_mul(0x19a3)).wrapping_add(0x4567));
                        }
                        ref_buf[..count].copy_from_slice(&fast_buf[..count]);

                        let mut strip =
                            StripBuffer::new(strip_rect, &mut fast_buf[..count]).unwrap();
                        strip.blit_2x(ox, oy, sw, sh, src);
                        blit_2x_scalar(strip_rect, &mut ref_buf[..count], ox, oy, sw, sh, src);

                        assert_eq!(
                            &fast_buf[..count],
                            &ref_buf[..count],
                            "blit_2x mismatch: rect={strip_rect:?} origin=({ox},{oy}) src={sw}x{sh}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn blit_2x_handles_empty_truncated_oversized_xrgb8888_and_extreme_coords() {
        let strip_rect = IRect::new(4, 5, 9, 7);
        let count = (strip_rect.width() * strip_rect.height()) as usize;
        let mut src = [crate::Xrgb8888(0); 30];
        for (i, p) in src.iter_mut().enumerate() {
            *p = crate::Xrgb8888(0x0010_2030u32.wrapping_add((i as u32) * 0x0003_0507));
        }

        // Empty dimensions, empty slice, and extreme coordinates must be safe no-ops.
        {
            let mut buf = [crate::Xrgb8888(0x00aa_bbcc); 63];
            let expected = buf;
            let mut strip = StripBuffer::new(strip_rect, &mut buf).unwrap();
            strip.blit_2x(4, 5, 0, 4, &src);
            strip.blit_2x(4, 5, 4, 0, &src);
            strip.blit_2x(4, 5, 4, 4, &[]);
            strip.blit_2x(i32::MIN, i32::MIN, 4, 4, &src[..16]);
            strip.blit_2x(i32::MAX, i32::MAX, 4, 4, &src[..16]);
            strip.blit_2x(i32::MIN + 1, 5, 4, 4, &src[..16]);
            strip.blit_2x(4, i32::MAX - 1, 4, 4, &src[..16]);
            assert_eq!(buf, expected);
        }

        // Every truncated length 0..=src_w*src_h plus oversized slice (> src_w*src_h)
        // across both even and odd origins and clipping on all edges.
        let sw = 5usize;
        let sh = 4usize;
        for &(ox, oy) in &[(1, 2), (2, 3), (3, 4), (4, 5), (5, 6), (7, 8)] {
            for len in 0..=src.len() {
                let mut fast_buf = [crate::Xrgb8888(0); 63];
                let mut ref_buf = [crate::Xrgb8888(0); 63];
                for (i, p) in fast_buf[..count].iter_mut().enumerate() {
                    *p = crate::Xrgb8888(0x0055_0000 | (i as u32));
                }
                ref_buf[..count].copy_from_slice(&fast_buf[..count]);

                let mut strip = StripBuffer::new(strip_rect, &mut fast_buf[..count]).unwrap();
                strip.blit_2x(ox, oy, sw, sh, &src[..len]);
                blit_2x_scalar(
                    strip_rect,
                    &mut ref_buf[..count],
                    ox,
                    oy,
                    sw,
                    sh,
                    &src[..len],
                );
                assert_eq!(
                    &fast_buf[..count],
                    &ref_buf[..count],
                    "blit_2x trunc/oversize mismatch: origin=({ox},{oy}) len={len}"
                );
            }
        }
    }
}
