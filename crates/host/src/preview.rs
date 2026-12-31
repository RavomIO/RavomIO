//! Side-by-side pixel format preview (`Xrgb8888` / `Rgb565` / `Mono1Bit`).
//!
//! Renders the exact same source snapshot into three pixel-format views with
//! strict nearest-neighbor integer scaling and per-pixel color sampling.
//!
//! All panel tinting (e.g. OLED phosphor emulation) is **uncalibrated** and
//! intended solely for visual inspection of quantization and small-text legibility.

use std::io;
use std::path::Path;

use crate::{OsFramebuffer, write_png_xrgb};

/// Uncalibrated OLED "on" phosphor color matching [`OsFramebuffer`]'s `MonoPageSink`.
pub const MONO_ON_COLOR: u32 = 0x00B4_F5FF;
/// Uncalibrated OLED "off" background color matching [`OsFramebuffer`]'s `MonoPageSink`.
pub const MONO_OFF_COLOR: u32 = 0x000C_1016;
/// Background gap color used between side-by-side preview panels.
pub const DEFAULT_GAP_COLOR: u32 = 0x001E_2430;

/// Pixel format view included in a [`SideBySidePreview`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormatView {
    /// Original 24-bit `0x00RRGGBB` snapshot.
    Xrgb8888,
    /// Quantized through 16-bit RGB565 and expanded back to `0x00RRGGBB`.
    Rgb565,
    /// 1-bit monochrome (luma thresholded, uncalibrated phosphor tint).
    Mono1Bit,
}

/// Per-pixel color sample across all three preview formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorSample {
    pub x: i32,
    pub y: i32,
    /// Original `0x00RRGGBB` value.
    pub xrgb8888: u32,
    /// Packed 16-bit RGB565 value (`RRRRRGGGGGGBBBBB`).
    pub rgb565_raw: u16,
    /// RGB565 expanded back to `0x00RRGGBB`.
    pub rgb565_expanded: u32,
    /// Whether the pixel passes the monochrome luma threshold.
    pub mono_lit: bool,
    /// Uncalibrated monochrome preview color (`0x00RRGGBB`).
    pub mono_preview: u32,
    /// Always `false`: simulated panel tint is not color-calibrated.
    pub is_calibrated: bool,
}

/// Quantizes an `0x00RRGGBB` color to packed 16-bit RGB565.
#[inline]
pub const fn quantize_rgb565(color: u32) -> u16 {
    let r = ((color >> 16) & 0xFF) as u16;
    let g = ((color >> 8) & 0xFF) as u16;
    let b = (color & 0xFF) as u16;
    let r5 = r >> 3;
    let g6 = g >> 2;
    let b5 = b >> 3;
    (r5 << 11) | (g6 << 5) | b5
}

/// Expands a packed 16-bit RGB565 color to `0x00RRGGBB`.
///
/// Uses the same expansion formula as `DisplaySink<Rgb565> for OsFramebuffer`.
#[inline]
pub const fn expand_rgb565(raw: u16) -> u32 {
    let r5 = ((raw >> 11) & 0x1F) as u32;
    let g6 = ((raw >> 5) & 0x3F) as u32;
    let b5 = (raw & 0x1F) as u32;
    let r8 = (r5 * 255 + 15) / 31;
    let g8 = (g6 * 255 + 31) / 63;
    let b8 = (b5 * 255 + 15) / 31;
    (r8 << 16) | (g8 << 8) | b8
}

/// Computes Rec. 601 integer luma (`0..=255`) from an `0x00RRGGBB` color.
#[inline]
pub const fn luma_u8(color: u32) -> u8 {
    let r = (color >> 16) & 0xFF;
    let g = (color >> 8) & 0xFF;
    let b = color & 0xFF;
    ((77 * r + 150 * g + 29 * b) >> 8) as u8
}

/// Snapshot holding `Xrgb8888`, `Rgb565`, and `Mono1Bit` views of the same input frame.
#[derive(Debug, Clone)]
pub struct SideBySidePreview {
    width: u32,
    height: u32,
    mono_threshold: u8,
    xrgb: Vec<u32>,
    rgb565_raw: Vec<u16>,
    rgb565: Vec<u32>,
    mono: Vec<u32>,
}

impl SideBySidePreview {
    /// Builds a side-by-side preview from raw `0x00RRGGBB` pixels (`width * height`).
    pub fn from_xrgb(width: u32, height: u32, src: &[u32], mono_threshold: u8) -> Self {
        let len = (width as usize).saturating_mul(height as usize);
        let mut xrgb = Vec::with_capacity(len);
        let mut rgb565_raw = Vec::with_capacity(len);
        let mut rgb565 = Vec::with_capacity(len);
        let mut mono = Vec::with_capacity(len);

        for i in 0..len {
            let px = src.get(i).copied().unwrap_or(0) & 0x00FF_FFFF;
            let packed = quantize_rgb565(px);
            let expanded = expand_rgb565(packed);
            let lit = luma_u8(px) >= mono_threshold;
            xrgb.push(px);
            rgb565_raw.push(packed);
            rgb565.push(expanded);
            mono.push(if lit { MONO_ON_COLOR } else { MONO_OFF_COLOR });
        }

        Self {
            width,
            height,
            mono_threshold,
            xrgb,
            rgb565_raw,
            rgb565,
            mono,
        }
    }

    /// Builds a side-by-side preview from the current contents of an [`OsFramebuffer`].
    pub fn from_framebuffer(fb: &OsFramebuffer, mono_threshold: u8) -> Self {
        Self::from_xrgb(
            fb.width().max(1) as u32,
            fb.height().max(1) as u32,
            fb.pixels(),
            mono_threshold,
        )
    }

    /// Source panel width in physical pixels.
    #[inline]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Source panel height in physical pixels.
    #[inline]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Monochrome luma threshold used when generating the `Mono1Bit` view.
    #[inline]
    pub const fn mono_threshold(&self) -> u8 {
        self.mono_threshold
    }

    /// Always `false`: simulated panel colors are not calibrated to physical hardware.
    #[inline]
    pub const fn is_calibrated(&self) -> bool {
        false
    }

    /// Returns the `0x00RRGGBB` pixel buffer for a specific [`PixelFormatView`].
    pub fn view_pixels(&self, view: PixelFormatView) -> &[u32] {
        match view {
            PixelFormatView::Xrgb8888 => &self.xrgb,
            PixelFormatView::Rgb565 => &self.rgb565,
            PixelFormatView::Mono1Bit => &self.mono,
        }
    }

    /// Samples the color at `(x, y)` across all three pixel formats.
    pub fn sample(&self, x: i32, y: i32) -> Option<ColorSample> {
        if x < 0 || y < 0 || (x as u32) >= self.width || (y as u32) >= self.height {
            return None;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        let xrgb8888 = self.xrgb[idx];
        let rgb565_raw = self.rgb565_raw[idx];
        let rgb565_expanded = self.rgb565[idx];
        let mono_preview = self.mono[idx];
        Some(ColorSample {
            x,
            y,
            xrgb8888,
            rgb565_raw,
            rgb565_expanded,
            mono_lit: mono_preview == MONO_ON_COLOR,
            mono_preview,
            is_calibrated: false,
        })
    }

    /// Composites `[Xrgb8888 | Rgb565 | Mono1Bit]` side by side with strict nearest-neighbor
    /// integer scaling (`scale.max(1)`) and zero interpolation.
    ///
    /// Returns `(out_width, out_height, pixels)`.
    pub fn composite_nearest(&self, scale: u32, gap: u32) -> (u32, u32, Vec<u32>) {
        let s = scale.max(1);
        let panel_w = self.width * s;
        let out_h = self.height * s;
        let out_w = panel_w * 3 + gap * 2;
        let mut out = vec![DEFAULT_GAP_COLOR; (out_w as usize) * (out_h as usize)];

        let panels = [
            (&self.xrgb[..], 0u32),
            (&self.rgb565[..], panel_w + gap),
            (&self.mono[..], (panel_w + gap) * 2),
        ];

        for (src, dst_x0) in panels {
            for py in 0..self.height {
                let src_row = (py as usize) * (self.width as usize);
                for sy in 0..s {
                    let dst_row = ((py * s + sy) as usize) * (out_w as usize);
                    for px in 0..self.width {
                        let color = src[src_row + (px as usize)];
                        let x0 = (dst_x0 + px * s) as usize;
                        let x1 = x0 + (s as usize);
                        out[dst_row + x0..dst_row + x1].fill(color);
                    }
                }
            }
        }

        (out_w, out_h, out)
    }

    /// Exports the side-by-side composite as a 24-bit RGB PNG with nearest-neighbor scaling.
    pub fn save_png(&self, path: impl AsRef<Path>, scale: u32, gap: u32) -> io::Result<()> {
        let (w, h, buf) = self.composite_nearest(scale, gap);
        write_png_xrgb(path.as_ref(), w, h, &buf)
    }

    /// Exports a single original-size (`scale = 1`) view as a 24-bit RGB PNG.
    pub fn save_view_png(&self, path: impl AsRef<Path>, view: PixelFormatView) -> io::Result<()> {
        write_png_xrgb(path.as_ref(), self.width, self.height, self.view_pixels(view))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravomio_ui::IRect;
    use ravomio_ui::pixel::Rgb565;
    use ravomio_ui::render::DisplaySink;

    #[test]
    fn rgb565_matches_os_framebuffer_expansion() {
        let samples = [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0x0080_8080, 0x0012_3456];
        let mut fb = OsFramebuffer::new(samples.len() as i32, 1);
        let packed: Vec<Rgb565> = samples.iter().map(|&c| Rgb565(quantize_rgb565(c))).collect();
        fb.flush(IRect::new(0, 0, samples.len() as i32, 1), &packed)
            .unwrap();

        let preview = SideBySidePreview::from_xrgb(samples.len() as u32, 1, &samples, 128);
        assert_eq!(preview.view_pixels(PixelFormatView::Rgb565), fb.pixels());
    }

    #[test]
    fn composite_nearest_introduces_no_interpolation() {
        let src = [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0x00FF_FFFF];
        let preview = SideBySidePreview::from_xrgb(2, 2, &src, 128);
        let scale = 3;
        let gap = 1;
        let (w, h, out) = preview.composite_nearest(scale, gap);
        assert_eq!(w, 2 * scale * 3 + gap * 2);
        assert_eq!(h, 2 * scale);

        // Every 3x3 block in the first panel must match the exact source pixel
        for py in 0..2u32 {
            for px in 0..2u32 {
                let expected = src[(py * 2 + px) as usize];
                for sy in 0..scale {
                    for sx in 0..scale {
                        let idx = ((py * scale + sy) * w + (px * scale + sx)) as usize;
                        assert_eq!(out[idx], expected);
                    }
                }
            }
        }
        // Gap column must be DEFAULT_GAP_COLOR
        assert_eq!(out[(2 * scale) as usize], DEFAULT_GAP_COLOR);
    }

    #[test]
    fn sample_and_uncalibrated_flag() {
        let src = [0x0000_0000, 0x00FF_FFFF];
        let preview = SideBySidePreview::from_xrgb(2, 1, &src, 128);
        assert!(!preview.is_calibrated());

        let dark = preview.sample(0, 0).unwrap();
        assert!(!dark.mono_lit);
        assert_eq!(dark.mono_preview, MONO_OFF_COLOR);
        assert!(!dark.is_calibrated);

        let bright = preview.sample(1, 0).unwrap();
        assert!(bright.mono_lit);
        assert_eq!(bright.mono_preview, MONO_ON_COLOR);
        assert!(!bright.is_calibrated);

        assert!(preview.sample(-1, 0).is_none());
        assert!(preview.sample(2, 0).is_none());
    }

    #[test]
    fn save_png_writes_valid_png_signature() {
        let src = [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0x0080_8080];
        let preview = SideBySidePreview::from_xrgb(2, 2, &src, 128);
        let dir = std::env::temp_dir().join("ravomio-issue-61-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("side_by_side.png");
        preview.save_png(&path, 2, 1).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
