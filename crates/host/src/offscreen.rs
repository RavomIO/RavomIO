//! Physical-pixel offscreen render target that decouples pixel-buffer lifecycle
//! from font resource lifecycle so resizing never reloads fonts or drifts by 1px
//! from logical-to-physical rounding.

use std::fmt;

use crate::OsFramebuffer;

/// Default maximum pixel count allowed for an offscreen target (4096 × 4096).
pub const DEFAULT_MAX_OFFSCREEN_PIXELS: usize = 16 * 1024 * 1024;

/// Errors returned when creating or resizing an [`OffscreenTarget`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OffscreenError {
    /// Width or height was zero.
    ZeroDimension { width: u32, height: u32 },
    /// Requested scale factor was non-finite or non-positive.
    InvalidScaleFactor(f32),
    /// Pixel count overflowed `usize`.
    Overflow,
    /// Requested pixel count exceeded the configured limit.
    TooLarge {
        width: u32,
        height: u32,
        max_pixels: usize,
    },
}

impl fmt::Display for OffscreenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroDimension { width, height } => {
                write!(f, "offscreen target dimensions must be non-zero (got {width}x{height})")
            }
            Self::InvalidScaleFactor(scale) => {
                write!(f, "offscreen scale factor must be finite and > 0 (got {scale})")
            }
            Self::Overflow => write!(f, "offscreen target dimensions overflow usize"),
            Self::TooLarge {
                width,
                height,
                max_pixels,
            } => {
                write!(
                    f,
                    "offscreen target {width}x{height} exceeds max pixel limit {max_pixels}"
                )
            }
        }
    }
}

impl std::error::Error for OffscreenError {}

/// Offscreen pixel target with an independently managed font resource `F`.
///
/// The backing [`OsFramebuffer`] is addressed strictly in physical pixels to avoid
/// 1-pixel rounding drift at fractional scale factors (e.g. `1.25`, `1.5`), and
/// resizing preserves the already-loaded `fonts` instance without reloading it.
pub struct OffscreenTarget<F> {
    fb: OsFramebuffer,
    fonts: F,
    scale_factor: f32,
    max_pixels: usize,
    font_load_count: usize,
}

impl<F> OffscreenTarget<F> {
    /// Creates a new offscreen target sized to exact physical pixels `(width, height)`,
    /// invoking `load_fonts` exactly once.
    pub fn new(
        width: u32,
        height: u32,
        scale_factor: f32,
        load_fonts: impl FnOnce() -> F,
    ) -> Result<Self, OffscreenError> {
        validate_physical_size(width, height, scale_factor, DEFAULT_MAX_OFFSCREEN_PIXELS)?;
        let fonts = load_fonts();
        Ok(Self {
            fb: OsFramebuffer::new(width as i32, height as i32),
            fonts,
            scale_factor,
            max_pixels: DEFAULT_MAX_OFFSCREEN_PIXELS,
            font_load_count: 1,
        })
    }

    /// Sets the maximum allowed physical pixel count for subsequent resizes.
    pub fn with_max_pixels(mut self, max_pixels: usize) -> Self {
        self.max_pixels = max_pixels;
        self
    }

    /// Resizes the backing pixel buffer to exact physical pixels `(width, height)`
    /// without reloading fonts.
    ///
    /// On error, the previous framebuffer, scale factor, and font resources remain
    /// intact and usable.
    pub fn resize_physical(
        &mut self,
        width: u32,
        height: u32,
        scale_factor: f32,
    ) -> Result<(), OffscreenError> {
        validate_physical_size(width, height, scale_factor, self.max_pixels)?;
        let target_w = width as i32;
        let target_h = height as i32;
        if self.fb.width() != target_w || self.fb.height() != target_h {
            self.fb.resize_panel(target_w, target_h);
        }
        self.scale_factor = scale_factor;
        Ok(())
    }

    /// Current physical pixel dimensions `(width, height)`.
    #[inline]
    pub const fn physical_size(&self) -> (u32, u32) {
        (self.fb.width() as u32, self.fb.height() as u32)
    }

    /// Current scale factor.
    #[inline]
    pub const fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// Derived logical size for layout inspection only (never rounded back to physical).
    #[inline]
    pub fn logical_size(&self) -> (f32, f32) {
        let (w, h) = self.physical_size();
        (w as f32 / self.scale_factor, h as f32 / self.scale_factor)
    }

    /// Number of times the font loader has been invoked for this target.
    #[inline]
    pub const fn font_load_count(&self) -> usize {
        self.font_load_count
    }

    /// Shared reference to the preserved font resource.
    #[inline]
    pub const fn fonts(&self) -> &F {
        &self.fonts
    }

    /// Mutable reference to the preserved font resource.
    #[inline]
    pub fn fonts_mut(&mut self) -> &mut F {
        &mut self.fonts
    }

    /// Shared reference to the backing physical framebuffer.
    #[inline]
    pub const fn framebuffer(&self) -> &OsFramebuffer {
        &self.fb
    }

    /// Mutable reference to the backing physical framebuffer.
    #[inline]
    pub fn framebuffer_mut(&mut self) -> &mut OsFramebuffer {
        &mut self.fb
    }
}

fn validate_physical_size(
    width: u32,
    height: u32,
    scale_factor: f32,
    max_pixels: usize,
) -> Result<(), OffscreenError> {
    if !scale_factor.is_finite() || scale_factor <= 0.0 {
        return Err(OffscreenError::InvalidScaleFactor(scale_factor));
    }
    if width == 0 || height == 0 {
        return Err(OffscreenError::ZeroDimension { width, height });
    }
    if width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err(OffscreenError::Overflow);
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or(OffscreenError::Overflow)?;
    if pixels > max_pixels {
        return Err(OffscreenError::TooLarge {
            width,
            height,
            max_pixels,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn odd_widths_at_fractional_scales_match_exact_physical_pixels() {
        let loads = Rc::new(Cell::new(0usize));
        let loads_clone = Rc::clone(&loads);
        let mut target = OffscreenTarget::new(101, 63, 1.25, move || {
            loads_clone.set(loads_clone.get() + 1);
            "font-atlas"
        })
        .expect("initial target should succeed");

        assert_eq!(target.physical_size(), (101, 63));
        assert_eq!(target.framebuffer().pixels().len(), 101 * 63);
        assert_eq!(target.scale_factor(), 1.25);

        let sequence = [
            (103, 65, 1.5),
            (105, 67, 1.25),
            (127, 63, 1.5),
            (129, 65, 1.25),
            (319, 239, 1.5),
        ];

        for (w, h, scale) in sequence {
            target
                .resize_physical(w, h, scale)
                .expect("resize should succeed");
            assert_eq!(target.physical_size(), (w, h));
            assert_eq!(target.framebuffer().width(), w as i32);
            assert_eq!(target.framebuffer().height(), h as i32);
            assert_eq!(target.framebuffer().pixels().len(), (w * h) as usize);
            assert_eq!(target.scale_factor(), scale);
            assert_eq!(*target.fonts(), "font-atlas");
        }

        assert_eq!(loads.get(), 1);
        assert_eq!(target.font_load_count(), 1);
    }

    #[test]
    fn failed_resize_preserves_previous_target_and_fonts() {
        let loads = Rc::new(Cell::new(0usize));
        let loads_clone = Rc::clone(&loads);
        let mut target = OffscreenTarget::new(121, 81, 1.25, move || {
            loads_clone.set(loads_clone.get() + 1);
            vec![1u8, 2, 3]
        })
        .expect("initial target should succeed")
        .with_max_pixels(20_000);

        assert_eq!(
            target.resize_physical(0, 81, 1.5),
            Err(OffscreenError::ZeroDimension {
                width: 0,
                height: 81
            })
        );
        assert_eq!(
            target.resize_physical(123, 81, 0.0),
            Err(OffscreenError::InvalidScaleFactor(0.0))
        );
        assert!(matches!(
            target.resize_physical(123, 81, f32::NAN),
            Err(OffscreenError::InvalidScaleFactor(s)) if s.is_nan()
        ));
        assert_eq!(
            target.resize_physical(201, 201, 1.5),
            Err(OffscreenError::TooLarge {
                width: 201,
                height: 201,
                max_pixels: 20_000
            })
        );

        // Previous target and fonts remain completely intact and usable.
        assert_eq!(target.physical_size(), (121, 81));
        assert_eq!(target.scale_factor(), 1.25);
        assert_eq!(target.framebuffer().pixels().len(), 121 * 81);
        assert_eq!(target.fonts(), &vec![1u8, 2, 3]);
        assert_eq!(target.font_load_count(), 1);
        assert_eq!(loads.get(), 1);

        // Subsequent valid resize still works without reloading fonts.
        target
            .resize_physical(123, 83, 1.5)
            .expect("valid resize after failures should succeed");
        assert_eq!(target.physical_size(), (123, 83));
        assert_eq!(target.scale_factor(), 1.5);
        assert_eq!(loads.get(), 1);
    }
}
