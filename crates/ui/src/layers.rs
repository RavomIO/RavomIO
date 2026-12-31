//! Hardware display layer capability query and software composition fallback (`#![no_std]`).
//!
//! Models optional hardware overlay layers (e.g., static background + moving foreground on
//! high-end display controllers such as STM32 LTDC) with explicit limits on layer count, pixel
//! format, row stride alignment, blend mode, and RAM budget.
//!
//! Low-end SPI displays (e.g., ESP32-C3 + ST7789) simply report [`LayerCaps::none`] and stay on
//! the existing software strip/page path with zero heap allocation and no extra RAM cost.
//!
//! All measurements produced by this module are **simulated host results**; no physical hardware
//! panel timing or SRAM bandwidth is claimed.

use crate::IRect;
use crate::pixel::{Color, Pixel, Rgb565};

/// Supported pixel formats for a hardware layer or software fallback surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum LayerFormat {
    /// 16-bit packed RGB565 (2 bytes per pixel).
    Rgb565,
    /// 32-bit XRGB8888 (4 bytes per pixel, opaque alpha).
    Xrgb8888,
    /// 32-bit ARGB8888 (4 bytes per pixel, per-pixel alpha).
    Argb8888,
}

impl LayerFormat {
    /// Bytes per pixel for this format.
    #[inline]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb565 => 2,
            Self::Xrgb8888 | Self::Argb8888 => 4,
        }
    }

    /// Bitmask flag for [`LayerCaps::supported_formats`].
    #[inline]
    pub const fn bit(self) -> u8 {
        match self {
            Self::Rgb565 => 1 << 0,
            Self::Xrgb8888 => 1 << 1,
            Self::Argb8888 => 1 << 2,
        }
    }
}

/// Blending mode requested for a layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum LayerBlendMode {
    /// Opaque copy (ignores `opacity`).
    Opaque,
    /// Constant layer alpha (`opacity` in `0..=255`).
    ConstAlpha,
}

/// Hardware display controller layer capability descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LayerCaps {
    /// Maximum number of independent hardware layers (`0` = no hardware layer support).
    pub max_layers: u8,
    /// Bitmask of supported [`LayerFormat`] values.
    pub supported_formats: u8,
    /// Required row stride alignment in bytes (`1` = unaligned allowed).
    pub stride_align_bytes: usize,
    /// Whether constant-alpha blending is supported in hardware.
    pub supports_const_alpha: bool,
    /// Maximum extra RAM budget (bytes) allowed for hardware layer backing surfaces.
    pub ram_budget_bytes: usize,
}

impl LayerCaps {
    /// Returns capabilities for a low-RAM SPI display without hardware layers (e.g., ESP32-C3).
    #[inline]
    pub const fn none() -> Self {
        Self {
            max_layers: 0,
            supported_formats: 0,
            stride_align_bytes: 1,
            supports_const_alpha: false,
            ram_budget_bytes: 0,
        }
    }

    /// Returns whether `format` is supported by this backend.
    #[inline]
    pub const fn supports_format(&self, format: LayerFormat) -> bool {
        (self.supported_formats & format.bit()) != 0
    }
}

/// Reason why hardware layer composition fell back to software composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum LayerFallbackReason {
    /// Backend declares zero hardware layers (e.g., SPI ST7789).
    NoHardwareLayers,
    /// Layer count exceeds [`LayerCaps::max_layers`].
    TooManyLayers { requested: usize, limit: u8 },
    /// A layer uses an unsupported [`LayerFormat`].
    UnsupportedFormat(LayerFormat),
    /// A layer's row stride does not satisfy [`LayerCaps::stride_align_bytes`].
    UnalignedStride { stride_bytes: usize, align: usize },
    /// A layer requests blending unsupported by the backend.
    UnsupportedBlendMode(LayerBlendMode),
    /// Combined layer backing bytes exceed [`LayerCaps::ram_budget_bytes`].
    ExceedsRamBudget { required: usize, limit: usize },
}

/// Immutable description of a single RGB565-backed display layer for simulation/composition.
#[derive(Debug, Clone, Copy)]
pub struct LayerSurface<'a> {
    /// Destination rectangle in framebuffer coordinates (may extend outside viewport for clipping).
    pub rect: IRect,
    /// Declared pixel format of this layer.
    pub format: LayerFormat,
    /// Row stride in bytes.
    pub stride_bytes: usize,
    /// Blending mode.
    pub blend: LayerBlendMode,
    /// Constant layer opacity (`0` = transparent, `255` = opaque).
    pub opacity: u8,
    /// Packed `Rgb565` pixel data for simulation verification.
    pub pixels: &'a [Rgb565],
}

impl<'a> LayerSurface<'a> {
    /// Required backing bytes for this layer (`stride_bytes * height`).
    #[inline]
    pub const fn backing_bytes(&self) -> usize {
        let h = self.rect.height();
        if h <= 0 {
            0
        } else {
            self.stride_bytes.saturating_mul(h as usize)
        }
    }
}

/// Summary statistics from a simulated layer composition pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LayerComposeStats {
    /// `true` if all layers satisfied `caps` and used the simulated hardware path.
    pub used_hw_layers: bool,
    /// `Some(reason)` when software fallback was triggered.
    pub fallback_reason: Option<LayerFallbackReason>,
    /// Extra backing RAM bytes required by the submitted layers (hardware path only).
    pub extra_ram_bytes: usize,
    /// Bytes copied/composited into the destination framebuffer during this pass.
    pub bytes_copied: usize,
    /// Number of destination pixels updated.
    pub pixels_written: usize,
}

/// Validates `layers` against `caps`, returning `Ok(total_backing_bytes)` or the first
/// [`LayerFallbackReason`] encountered.
pub fn validate_layers(
    caps: &LayerCaps,
    layers: &[LayerSurface<'_>],
) -> Result<usize, LayerFallbackReason> {
    if caps.max_layers == 0 {
        return Err(LayerFallbackReason::NoHardwareLayers);
    }
    if layers.len() > caps.max_layers as usize {
        return Err(LayerFallbackReason::TooManyLayers {
            requested: layers.len(),
            limit: caps.max_layers,
        });
    }
    let align = caps.stride_align_bytes.max(1);
    let mut total_bytes = 0usize;
    for layer in layers {
        if !caps.supports_format(layer.format) {
            return Err(LayerFallbackReason::UnsupportedFormat(layer.format));
        }
        if layer.stride_bytes % align != 0 {
            return Err(LayerFallbackReason::UnalignedStride {
                stride_bytes: layer.stride_bytes,
                align,
            });
        }
        if layer.blend == LayerBlendMode::ConstAlpha && !caps.supports_const_alpha {
            return Err(LayerFallbackReason::UnsupportedBlendMode(layer.blend));
        }
        total_bytes = total_bytes.saturating_add(layer.backing_bytes());
    }
    if total_bytes > caps.ram_budget_bytes {
        return Err(LayerFallbackReason::ExceedsRamBudget {
            required: total_bytes,
            limit: caps.ram_budget_bytes,
        });
    }
    Ok(total_bytes)
}

/// Composites `layers` onto `dst` (`fb_width × fb_height` `Rgb565` framebuffer).
///
/// When `validate_layers(caps, layers)` succeeds, the simulated hardware path records
/// `extra_ram_bytes` and composites only each layer's clipped visible pixels.
/// When validation fails, it falls back to software composition producing **pixel-identical**
/// output while reporting `fallback_reason` and `extra_ram_bytes = 0`.
pub fn composite_layers_or_fallback(
    caps: &LayerCaps,
    layers: &[LayerSurface<'_>],
    dst: &mut [Rgb565],
    fb_width: usize,
    fb_height: usize,
    clear_color: Color,
) -> LayerComposeStats {
    let viewport = IRect::new(0, 0, fb_width as i32, fb_height as i32);
    let validation = validate_layers(caps, layers);

    // Clear destination in software fallback or initial composite pass.
    let bg = Rgb565::from_color(clear_color);
    let total_px = fb_width.saturating_mul(fb_height).min(dst.len());
    dst[..total_px].fill(bg);

    let mut bytes_copied = 0usize;
    let mut pixels_written = total_px;

    for layer in layers {
        let clip = layer.rect.intersect(viewport);
        if clip.is_empty() {
            continue;
        }
        let layer_w = layer.rect.width().max(0) as usize;
        for y in clip.y0..clip.y1 {
            let src_row = (y - layer.rect.y0) as usize;
            let dst_row = y as usize;
            for x in clip.x0..clip.x1 {
                let src_col = (x - layer.rect.x0) as usize;
                let src_idx = src_row.saturating_mul(layer_w).saturating_add(src_col);
                let Some(&src_px) = layer.pixels.get(src_idx) else {
                    continue;
                };
                let dst_idx = dst_row.saturating_mul(fb_width).saturating_add(x as usize);
                if dst_idx >= total_px {
                    continue;
                }
                let out_px = match layer.blend {
                    LayerBlendMode::Opaque => src_px,
                    LayerBlendMode::ConstAlpha => blend_rgb565(dst[dst_idx], src_px, layer.opacity),
                };
                dst[dst_idx] = out_px;
                bytes_copied = bytes_copied.saturating_add(layer.format.bytes_per_pixel());
                pixels_written = pixels_written.saturating_add(1);
            }
        }
    }

    match validation {
        Ok(extra_ram_bytes) => LayerComposeStats {
            used_hw_layers: true,
            fallback_reason: None,
            extra_ram_bytes,
            bytes_copied,
            pixels_written,
        },
        Err(reason) => LayerComposeStats {
            used_hw_layers: false,
            fallback_reason: Some(reason),
            extra_ram_bytes: 0,
            bytes_copied,
            pixels_written,
        },
    }
}

#[inline]
fn blend_rgb565(bg: Rgb565, fg: Rgb565, alpha: u8) -> Rgb565 {
    if alpha == 0 {
        return bg;
    }
    if alpha == 255 {
        return fg;
    }
    let a = alpha as u32;
    let inv_a = 255 - a;
    let bg_c = bg.to_color();
    let fg_c = fg.to_color();
    let r = ((fg_c.r as u32 * a + bg_c.r as u32 * inv_a) / 255) as u8;
    let g = ((fg_c.g as u32 * a + bg_c.g as u32 * inv_a) / 255) as u8;
    let b = ((fg_c.b as u32 * a + bg_c.b as u32 * inv_a) / 255) as u8;
    Rgb565::from_color(Color::rgb(r, g, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FB_W: usize = 16;
    const FB_H: usize = 16;

    fn sample_caps() -> LayerCaps {
        LayerCaps {
            max_layers: 2,
            supported_formats: LayerFormat::Rgb565.bit() | LayerFormat::Xrgb8888.bit(),
            stride_align_bytes: 4,
            supports_const_alpha: true,
            ram_budget_bytes: 1024,
        }
    }

    #[test]
    fn hw_layer_and_software_fallback_match_pixels_with_alpha_and_clipping() {
        let bg_pixels = [Rgb565::from_color(Color::rgb(0x20, 0x40, 0x80)); FB_W * FB_H];
        let fg_pixels = [Rgb565::from_color(Color::rgb(0xe0, 0x20, 0x20)); 8 * 8];
        let layers = [
            LayerSurface {
                rect: IRect::new(0, 0, FB_W as i32, FB_H as i32),
                format: LayerFormat::Rgb565,
                stride_bytes: FB_W * 2,
                blend: LayerBlendMode::Opaque,
                opacity: 255,
                pixels: &bg_pixels,
            },
            // Partially clipped off the right/bottom edge with constant alpha.
            LayerSurface {
                rect: IRect::new(12, 12, 8, 8),
                format: LayerFormat::Rgb565,
                stride_bytes: 8 * 2,
                blend: LayerBlendMode::ConstAlpha,
                opacity: 128,
                pixels: &fg_pixels,
            },
        ];

        let mut hw_fb = [Rgb565(0); FB_W * FB_H];
        let mut sw_fb = [Rgb565(0); FB_W * FB_H];

        let hw_stats = composite_layers_or_fallback(
            &sample_caps(),
            &layers,
            &mut hw_fb,
            FB_W,
            FB_H,
            Color::BLACK,
        );
        let sw_stats = composite_layers_or_fallback(
            &LayerCaps::none(),
            &layers,
            &mut sw_fb,
            FB_W,
            FB_H,
            Color::BLACK,
        );

        assert!(hw_stats.used_hw_layers);
        assert_eq!(hw_stats.fallback_reason, None);
        assert_eq!(hw_stats.extra_ram_bytes, FB_W * FB_H * 2 + 8 * 8 * 2);
        assert!(!sw_stats.used_hw_layers);
        assert_eq!(
            sw_stats.fallback_reason,
            Some(LayerFallbackReason::NoHardwareLayers)
        );
        assert_eq!(sw_stats.extra_ram_bytes, 0);
        // Pixel-identical output between hardware simulation and software fallback.
        assert_eq!(hw_fb, sw_fb);
        assert_eq!(hw_stats.bytes_copied, sw_stats.bytes_copied);
    }

    #[test]
    fn fallback_on_layer_exhaustion_format_stride_and_budget() {
        let px = [Rgb565(0); 4 * 4];
        let base_layer = LayerSurface {
            rect: IRect::new(0, 0, 4, 4),
            format: LayerFormat::Rgb565,
            stride_bytes: 8,
            blend: LayerBlendMode::Opaque,
            opacity: 255,
            pixels: &px,
        };
        let caps = sample_caps();

        // Too many layers (3 > 2).
        let three = [base_layer, base_layer, base_layer];
        assert_eq!(
            validate_layers(&caps, &three),
            Err(LayerFallbackReason::TooManyLayers {
                requested: 3,
                limit: 2
            })
        );

        // Unsupported format (Argb8888 not in caps).
        let mut bad_fmt = base_layer;
        bad_fmt.format = LayerFormat::Argb8888;
        assert_eq!(
            validate_layers(&caps, &[bad_fmt]),
            Err(LayerFallbackReason::UnsupportedFormat(
                LayerFormat::Argb8888
            ))
        );

        // Unaligned stride (6 not divisible by 4).
        let mut bad_stride = base_layer;
        bad_stride.stride_bytes = 6;
        assert_eq!(
            validate_layers(&caps, &[bad_stride]),
            Err(LayerFallbackReason::UnalignedStride {
                stride_bytes: 6,
                align: 4
            })
        );

        // Exceeds RAM budget.
        let mut small_caps = caps;
        small_caps.ram_budget_bytes = 16;
        assert_eq!(
            validate_layers(&small_caps, &[base_layer]),
            Err(LayerFallbackReason::ExceedsRamBudget {
                required: 32,
                limit: 16
            })
        );
    }
}
