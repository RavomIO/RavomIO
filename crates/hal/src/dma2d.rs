//! Opt-in DMA2D (Chrom-ART) rectangle fill and A8 monochrome mask contract
//! with a `#![no_std]` software fallback reference implementation.
//!
//! # Target Basis
//! - Representative STM32 families with DMA2D: STM32F429/F469, STM32F746/F767,
//!   and STM32H743/H750 (`thumbv7em-none-eabihf` / `thumbv7em-none-eabi`).
//! - Existing `boards/stm32c532-oled` does **not** expose a DMA2D peripheral;
//!   default behavior stays on [`SoftwareDma2dFallback`].
//!
//! # Measurement Status
//! **Software model only (unmeasured on physical DMA2D hardware).** No STM32
//! board with DMA2D was attached when authoring this module, so dispatch
//! thresholds model startup-overhead gating without claiming real cycle counts
//! or bus throughput.

/// Board-level DMA2D capability descriptor.
///
/// Defaults to disabled (`available = false`) so existing targets keep software
/// rendering unless explicitly opted in by board configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dma2dCapability {
    /// Whether the target MCU actually provides a DMA2D peripheral.
    pub available: bool,
    /// Minimum pixel count required before preferring DMA2D over CPU fallback
    /// (models register setup and interrupt/polling startup overhead).
    pub min_accel_pixels: u32,
}

impl Default for Dma2dCapability {
    fn default() -> Self {
        Self {
            available: false,
            min_accel_pixels: 256,
        }
    }
}

impl Dma2dCapability {
    /// Conservative descriptor for boards without DMA2D (e.g. STM32C532).
    pub const SOFTWARE_ONLY: Self = Self {
        available: false,
        min_accel_pixels: u32::MAX,
    };

    /// Opt-in descriptor for DMA2D-capable STM32 targets.
    pub const fn enabled(min_accel_pixels: u32) -> Self {
        Self {
            available: true,
            min_accel_pixels,
        }
    }

    /// Returns `true` when an operation covering `pixel_count` should use DMA2D.
    #[inline]
    pub const fn should_accelerate(&self, pixel_count: u32) -> bool {
        self.available && pixel_count >= self.min_accel_pixels
    }
}

/// Destination rectangle in pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dma2dRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Dma2dRect {
    /// Returns the total pixel count of this rectangle (saturating on overflow).
    #[inline]
    pub const fn pixel_count(&self) -> u32 {
        (self.width as u32).saturating_mul(self.height as u32)
    }

    /// Clips this rectangle to a framebuffer of size `(fb_width, fb_height)`.
    pub fn clip(&self, fb_width: u16, fb_height: u16) -> Option<Self> {
        if self.x >= fb_width || self.y >= fb_height || self.width == 0 || self.height == 0 {
            return None;
        }
        let max_w = fb_width - self.x;
        let max_h = fb_height - self.y;
        let width = self.width.min(max_w);
        let height = self.height.min(max_h);
        Some(Self {
            x: self.x,
            y: self.y,
            width,
            height,
        })
    }
}

/// Dispatch counters distinguishing hardware-routed vs software-fallback ops.
///
/// These counters track model routing decisions only; they do **not** represent
/// measured DMA2D silicon latency.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dma2dStats {
    pub accel_ops: u32,
    pub fallback_ops: u32,
    pub accel_pixels: u64,
    pub fallback_pixels: u64,
}

/// Low-level execution backend for DMA2D-supported operations.
pub trait Dma2dBackend {
    /// Fill `rect` in an RGB565 framebuffer with `color`.
    fn fill_rect_rgb565(
        &mut self,
        fb: &mut [u16],
        fb_width: u16,
        fb_height: u16,
        rect: Dma2dRect,
        color: u16,
    );

    /// Blend an A8 monochrome coverage `mask` (`rect.width * rect.height` bytes)
    /// into an RGB565 framebuffer using `fg_color`.
    #[allow(clippy::too_many_arguments)]
    fn blend_a8_mask_rgb565(
        &mut self,
        fb: &mut [u16],
        fb_width: u16,
        fb_height: u16,
        rect: Dma2dRect,
        mask: &[u8],
        mask_stride: u16,
        fg_color: u16,
    );
}

/// Reference `#![no_std]` software implementation for RGB565 fill and A8 mask blend.
#[derive(Debug, Default, Clone, Copy)]
pub struct SoftwareDma2dFallback;

impl SoftwareDma2dFallback {
    /// Blend a single RGB565 foreground pixel onto background using 8-bit alpha.
    #[inline]
    pub fn blend_rgb565(bg: u16, fg: u16, alpha: u8) -> u16 {
        if alpha == 0 {
            return bg;
        }
        if alpha == 255 {
            return fg;
        }
        let a = alpha as u32;
        let inv = 255 - a;

        let bg_r = ((bg >> 11) & 0x1F) as u32;
        let bg_g = ((bg >> 5) & 0x3F) as u32;
        let bg_b = (bg & 0x1F) as u32;

        let fg_r = ((fg >> 11) & 0x1F) as u32;
        let fg_g = ((fg >> 5) & 0x3F) as u32;
        let fg_b = (fg & 0x1F) as u32;

        let r = (fg_r * a + bg_r * inv + 127) / 255;
        let g = (fg_g * a + bg_g * inv + 127) / 255;
        let b = (fg_b * a + bg_b * inv + 127) / 255;

        ((r as u16) << 11) | ((g as u16) << 5) | (b as u16)
    }
}

impl Dma2dBackend for SoftwareDma2dFallback {
    fn fill_rect_rgb565(
        &mut self,
        fb: &mut [u16],
        fb_width: u16,
        fb_height: u16,
        rect: Dma2dRect,
        color: u16,
    ) {
        let Some(clipped) = rect.clip(fb_width, fb_height) else {
            return;
        };
        let stride = fb_width as usize;
        for row in 0..clipped.height as usize {
            let start = (clipped.y as usize + row) * stride + clipped.x as usize;
            let end = start + clipped.width as usize;
            if end <= fb.len() {
                fb[start..end].fill(color);
            }
        }
    }

    fn blend_a8_mask_rgb565(
        &mut self,
        fb: &mut [u16],
        fb_width: u16,
        fb_height: u16,
        rect: Dma2dRect,
        mask: &[u8],
        mask_stride: u16,
        fg_color: u16,
    ) {
        let Some(clipped) = rect.clip(fb_width, fb_height) else {
            return;
        };
        let fb_stride = fb_width as usize;
        let m_stride = mask_stride as usize;
        for row in 0..clipped.height as usize {
            let fb_row = (clipped.y as usize + row) * fb_stride + clipped.x as usize;
            let mask_row = row * m_stride;
            for col in 0..clipped.width as usize {
                let fb_idx = fb_row + col;
                let mask_idx = mask_row + col;
                if fb_idx >= fb.len() || mask_idx >= mask.len() {
                    break;
                }
                fb[fb_idx] = Self::blend_rgb565(fb[fb_idx], fg_color, mask[mask_idx]);
            }
        }
    }
}

/// Dispatcher that routes operations to `backend` only when DMA2D is available
/// and the rectangle exceeds `capability.min_accel_pixels`.
#[derive(Debug)]
pub struct Dma2dDispatcher<B> {
    capability: Dma2dCapability,
    backend: B,
    fallback: SoftwareDma2dFallback,
    stats: Dma2dStats,
}

impl<B: Dma2dBackend> Dma2dDispatcher<B> {
    pub const fn new(capability: Dma2dCapability, backend: B) -> Self {
        Self {
            capability,
            backend,
            fallback: SoftwareDma2dFallback,
            stats: Dma2dStats {
                accel_ops: 0,
                fallback_ops: 0,
                accel_pixels: 0,
                fallback_pixels: 0,
            },
        }
    }

    pub const fn stats(&self) -> Dma2dStats {
        self.stats
    }

    pub const fn capability(&self) -> Dma2dCapability {
        self.capability
    }

    pub fn fill_rect_rgb565(
        &mut self,
        fb: &mut [u16],
        fb_width: u16,
        fb_height: u16,
        rect: Dma2dRect,
        color: u16,
    ) {
        let Some(clipped) = rect.clip(fb_width, fb_height) else {
            return;
        };
        let pixels = clipped.pixel_count();
        if self.capability.should_accelerate(pixels) {
            self.backend
                .fill_rect_rgb565(fb, fb_width, fb_height, clipped, color);
            self.stats.accel_ops += 1;
            self.stats.accel_pixels += pixels as u64;
        } else {
            self.fallback
                .fill_rect_rgb565(fb, fb_width, fb_height, clipped, color);
            self.stats.fallback_ops += 1;
            self.stats.fallback_pixels += pixels as u64;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn blend_a8_mask_rgb565(
        &mut self,
        fb: &mut [u16],
        fb_width: u16,
        fb_height: u16,
        rect: Dma2dRect,
        mask: &[u8],
        mask_stride: u16,
        fg_color: u16,
    ) {
        let Some(clipped) = rect.clip(fb_width, fb_height) else {
            return;
        };
        let pixels = clipped.pixel_count();
        if self.capability.should_accelerate(pixels) {
            self.backend.blend_a8_mask_rgb565(
                fb,
                fb_width,
                fb_height,
                clipped,
                mask,
                mask_stride,
                fg_color,
            );
            self.stats.accel_ops += 1;
            self.stats.accel_pixels += pixels as u64;
        } else {
            self.fallback.blend_a8_mask_rgb565(
                fb,
                fb_width,
                fb_height,
                clipped,
                mask,
                mask_stride,
                fg_color,
            );
            self.stats.fallback_ops += 1;
            self.stats.fallback_pixels += pixels as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockAccelBackend {
        fills: u32,
        blends: u32,
        inner: SoftwareDma2dFallback,
    }

    impl Dma2dBackend for MockAccelBackend {
        fn fill_rect_rgb565(
            &mut self,
            fb: &mut [u16],
            fb_width: u16,
            fb_height: u16,
            rect: Dma2dRect,
            color: u16,
        ) {
            self.fills += 1;
            self.inner
                .fill_rect_rgb565(fb, fb_width, fb_height, rect, color);
        }

        fn blend_a8_mask_rgb565(
            &mut self,
            fb: &mut [u16],
            fb_width: u16,
            fb_height: u16,
            rect: Dma2dRect,
            mask: &[u8],
            mask_stride: u16,
            fg_color: u16,
        ) {
            self.blends += 1;
            self.inner
                .blend_a8_mask_rgb565(fb, fb_width, fb_height, rect, mask, mask_stride, fg_color);
        }
    }

    #[test]
    fn fill_rect_clips_and_preserves_outside_pixels() {
        let mut fb = [0x0000u16; 8 * 8];
        let mut sw = SoftwareDma2dFallback;
        sw.fill_rect_rgb565(
            &mut fb,
            8,
            8,
            Dma2dRect {
                x: 6,
                y: 6,
                width: 5,
                height: 5,
            },
            0xF800,
        );
        assert_eq!(fb[6 * 8 + 6], 0xF800);
        assert_eq!(fb[7 * 8 + 7], 0xF800);
        assert_eq!(fb[5 * 8 + 6], 0x0000);
        assert_eq!(fb[6 * 8 + 5], 0x0000);
    }

    #[test]
    fn a8_mask_blend_endpoints_and_mid_alpha() {
        let bg = 0x001F; // pure blue in RGB565
        let fg = 0xF800; // pure red in RGB565
        assert_eq!(SoftwareDma2dFallback::blend_rgb565(bg, fg, 0), bg);
        assert_eq!(SoftwareDma2dFallback::blend_rgb565(bg, fg, 255), fg);

        let mid = SoftwareDma2dFallback::blend_rgb565(bg, fg, 128);
        let mid_r = (mid >> 11) & 0x1F;
        let mid_b = mid & 0x1F;
        assert!(mid_r > 0 && mid_r < 31);
        assert!(mid_b > 0 && mid_b < 31);
    }

    #[test]
    fn default_capability_stays_on_software_fallback() {
        let mut fb = [0u16; 16 * 16];
        let mut disp = Dma2dDispatcher::new(
            Dma2dCapability::default(),
            MockAccelBackend {
                fills: 0,
                blends: 0,
                inner: SoftwareDma2dFallback,
            },
        );
        disp.fill_rect_rgb565(
            &mut fb,
            16,
            16,
            Dma2dRect {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
            },
            0x07E0,
        );
        assert_eq!(disp.backend.fills, 0);
        assert_eq!(disp.stats().accel_ops, 0);
        assert_eq!(disp.stats().fallback_ops, 1);
        assert_eq!(disp.stats().fallback_pixels, 256);
    }

    #[test]
    fn enabled_capability_gates_small_vs_large_rects() {
        let mut fb = [0u16; 16 * 16];
        let mask = [255u8; 64];
        let mut disp = Dma2dDispatcher::new(
            Dma2dCapability::enabled(64),
            MockAccelBackend {
                fills: 0,
                blends: 0,
                inner: SoftwareDma2dFallback,
            },
        );

        // Small rect (4x4 = 16 < 64) uses software fallback.
        disp.fill_rect_rgb565(
            &mut fb,
            16,
            16,
            Dma2dRect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
            0xFFFF,
        );
        // Larger rect (8x8 = 64 >= 64) routes to DMA2D backend.
        disp.blend_a8_mask_rgb565(
            &mut fb,
            16,
            16,
            Dma2dRect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            },
            &mask,
            8,
            0xF800,
        );

        assert_eq!(disp.backend.fills, 0);
        assert_eq!(disp.backend.blends, 1);
        assert_eq!(disp.stats().fallback_ops, 1);
        assert_eq!(disp.stats().fallback_pixels, 16);
        assert_eq!(disp.stats().accel_ops, 1);
        assert_eq!(disp.stats().accel_pixels, 64);
    }
}
