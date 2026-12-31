//! Strided opaque BGRA frame view for host preview/capture test sources.
//!
//! Reads rows directly from a caller-provided BGRA byte slice with optional
//! per-row stride padding. The final row is **not** required to include
//! trailing padding bytes, and the fourth byte of each pixel is ignored
//! because the source is known to be opaque.

use std::fmt;

use ravomio_ui::IRect;

use crate::OsFramebuffer;

/// Diagnostics returned when a [`BgraFrameView`] or blit request is invalid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgraFrameError {
    /// Frame width or height is zero.
    EmptyDimensions { width: u32, height: u32 },
    /// Stride or required buffer length overflowed `usize`.
    SizeOverflow,
    /// `stride_bytes` is smaller than `width * 4`.
    StrideTooSmall {
        stride_bytes: usize,
        min_row_bytes: usize,
    },
    /// Buffer length is shorter than `(height - 1) * stride_bytes + width * 4`.
    BufferTooShort { actual: usize, required: usize },
    /// Destination buffer is shorter than `dst_width * dst_height`.
    DestinationTooShort { actual: usize, required: usize },
    /// Source crop rectangle has negative size or lies outside the frame bounds.
    InvalidSourceRect {
        rect: IRect,
        width: u32,
        height: u32,
    },
}

impl fmt::Display for BgraFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::EmptyDimensions { width, height } => {
                write!(f, "BGRA frame dimensions must be non-zero, got {width}x{height}")
            }
            Self::SizeOverflow => write!(f, "BGRA frame byte size overflowed usize"),
            Self::StrideTooSmall {
                stride_bytes,
                min_row_bytes,
            } => write!(
                f,
                "BGRA stride {stride_bytes} is smaller than row width {min_row_bytes} bytes"
            ),
            Self::BufferTooShort { actual, required } => write!(
                f,
                "BGRA buffer length {actual} is shorter than required {required} bytes"
            ),
            Self::DestinationTooShort { actual, required } => write!(
                f,
                "destination buffer length {actual} is shorter than required {required} pixels"
            ),
            Self::InvalidSourceRect {
                rect,
                width,
                height,
            } => write!(
                f,
                "source rect ({}, {}, {}, {}) is outside BGRA frame bounds {width}x{height}",
                rect.x0, rect.y0, rect.x1, rect.y1
            ),
        }
    }
}

impl std::error::Error for BgraFrameError {}

/// Borrowed view over an opaque, row-strided BGRA pixel buffer.
///
/// Each pixel is laid out in memory as `[B, G, R, _]`. Rows are separated by
/// `stride_bytes`, and the last row only needs `width * 4` bytes.
#[derive(Debug, Clone, Copy)]
pub struct BgraFrameView<'a> {
    data: &'a [u8],
    width: u32,
    height: u32,
    stride_bytes: usize,
}

impl<'a> BgraFrameView<'a> {
    /// Validates and constructs a borrowed BGRA frame view.
    ///
    /// Does not copy or allocate. The minimum required length is
    /// `(height - 1) * stride_bytes + width * 4` (no trailing padding required
    /// after the last row).
    pub fn new(
        data: &'a [u8],
        width: u32,
        height: u32,
        stride_bytes: usize,
    ) -> Result<Self, BgraFrameError> {
        if width == 0 || height == 0 {
            return Err(BgraFrameError::EmptyDimensions { width, height });
        }
        let min_row_bytes = (width as usize)
            .checked_mul(4)
            .ok_or(BgraFrameError::SizeOverflow)?;
        if stride_bytes < min_row_bytes {
            return Err(BgraFrameError::StrideTooSmall {
                stride_bytes,
                min_row_bytes,
            });
        }
        let required = (height as usize - 1)
            .checked_mul(stride_bytes)
            .and_then(|prefix| prefix.checked_add(min_row_bytes))
            .ok_or(BgraFrameError::SizeOverflow)?;
        if data.len() < required {
            return Err(BgraFrameError::BufferTooShort {
                actual: data.len(),
                required,
            });
        }
        Ok(Self {
            data,
            width,
            height,
            stride_bytes,
        })
    }

    /// Frame width in pixels.
    #[inline]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Frame height in pixels.
    #[inline]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Row stride in bytes.
    #[inline]
    pub const fn stride_bytes(&self) -> usize {
        self.stride_bytes
    }

    /// Converts `[B, G, R, _]` directly into packed `0x00RR_GGBB` pixels inside `dst`.
    ///
    /// Writes only the clipped intersection of `src_rect` placed at `(dst_x, dst_y)`
    /// with the destination bounds `dst_width × dst_height`, skipping any row padding
    /// bytes and ignoring the fourth byte of each pixel.
    ///
    /// Returns the number of pixels written (each requiring 4 source bytes read with
    /// zero intermediate staging allocation).
    pub fn blit_to_xrgb8888(
        &self,
        dst: &mut [u32],
        dst_width: u32,
        dst_height: u32,
        src_rect: IRect,
        dst_x: i32,
        dst_y: i32,
    ) -> Result<usize, BgraFrameError> {
        let dst_required = (dst_width as usize)
            .checked_mul(dst_height as usize)
            .ok_or(BgraFrameError::SizeOverflow)?;
        if dst.len() < dst_required {
            return Err(BgraFrameError::DestinationTooShort {
                actual: dst.len(),
                required: dst_required,
            });
        }
        if src_rect.x0 < 0
            || src_rect.y0 < 0
            || src_rect.x1 < src_rect.x0
            || src_rect.y1 < src_rect.y0
            || src_rect.x1 > self.width as i32
            || src_rect.y1 > self.height as i32
        {
            return Err(BgraFrameError::InvalidSourceRect {
                rect: src_rect,
                width: self.width,
                height: self.height,
            });
        }

        let src_w = src_rect.x1 - src_rect.x0;
        let src_h = src_rect.y1 - src_rect.y0;
        let dst_bounds = IRect::new(0, 0, dst_width as i32, dst_height as i32);
        let placed = IRect::new(dst_x, dst_y, src_w, src_h);
        let clipped = placed.intersect(dst_bounds);
        if clipped.x1 <= clipped.x0 || clipped.y1 <= clipped.y0 {
            return Ok(0);
        }

        let src_start_x = (src_rect.x0 + (clipped.x0 - dst_x)) as usize;
        let src_start_y = (src_rect.y0 + (clipped.y0 - dst_y)) as usize;
        let dst_start_x = clipped.x0 as usize;
        let dst_start_y = clipped.y0 as usize;
        let copy_w = (clipped.x1 - clipped.x0) as usize;
        let copy_h = (clipped.y1 - clipped.y0) as usize;
        let dst_stride = dst_width as usize;

        for row in 0..copy_h {
            let src_row_off = (src_start_y + row) * self.stride_bytes + src_start_x * 4;
            let src_slice = &self.data[src_row_off..src_row_off + copy_w * 4];
            let dst_row_off = (dst_start_y + row) * dst_stride + dst_start_x;
            let dst_slice = &mut dst[dst_row_off..dst_row_off + copy_w];

            for (px, bgra) in dst_slice.iter_mut().zip(src_slice.as_chunks::<4>().0) {
                let b = u32::from(bgra[0]);
                let g = u32::from(bgra[1]);
                let r = u32::from(bgra[2]);
                // Fourth byte is ignored because the input frame is opaque.
                *px = (r << 16) | (g << 8) | b;
            }
        }

        Ok(copy_w * copy_h)
    }

    /// Blits directly into an [`OsFramebuffer`], returning the number of pixels written.
    pub fn blit_to_framebuffer(
        &self,
        fb: &mut OsFramebuffer,
        src_rect: IRect,
        dst_x: i32,
        dst_y: i32,
    ) -> Result<usize, BgraFrameError> {
        let w = fb.width() as u32;
        let h = fb.height() as u32;
        self.blit_to_xrgb8888(&mut fb.pixels, w, h, src_rect, dst_x, dst_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strided_sentinel_last_row_unpadded_nonzero_crop_and_channel_order() {
        // 4x3 frame, row width = 16 bytes, stride = 20 bytes (4 sentinel bytes between rows).
        // Last row has NO trailing padding bytes: total len = 2 * 20 + 16 = 56 bytes.
        let width = 4u32;
        let height = 3u32;
        let stride = 20usize;
        let mut buf = vec![0xEEu8; (height as usize - 1) * stride + (width as usize) * 4];

        // Fill rows with distinct (B, G, R, random_ignored_4th_byte) values.
        for y in 0..height as usize {
            for x in 0..width as usize {
                let off = y * stride + x * 4;
                let r = (0x10 + y * 0x30 + x * 0x05) as u8;
                let g = (0x40 + y * 0x10 + x * 0x08) as u8;
                let b = (0x90 + y * 0x04 + x * 0x0C) as u8;
                let junk_a = ((x * 73 + y * 131 + 17) & 0xFF) as u8;
                buf[off] = b;
                buf[off + 1] = g;
                buf[off + 2] = r;
                buf[off + 3] = junk_a;
            }
            // Sentinel padding bytes on non-final rows only.
            if y + 1 < height as usize {
                let pad_start = y * stride + width as usize * 4;
                buf[pad_start..pad_start + 4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
            }
        }

        let view = BgraFrameView::new(&buf, width, height, stride).expect("valid strided view");
        let mut fb = OsFramebuffer::new(2, 2);
        // Non-zero crop starting at (1, 1) with size 2x2 (includes last unpadded row).
        let crop = IRect::new(1, 1, 2, 2);
        let written = view
            .blit_to_framebuffer(&mut fb, crop, 0, 0)
            .expect("blit succeeds");

        assert_eq!(written, 4);
        let expected_px = |x: usize, y: usize| -> u32 {
            let r = 0x10 + y * 0x30 + x * 0x05;
            let g = 0x40 + y * 0x10 + x * 0x08;
            let b = 0x90 + y * 0x04 + x * 0x0C;
            ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
        };
        assert_eq!(fb.pixels()[0], expected_px(1, 1));
        assert_eq!(fb.pixels()[1], expected_px(2, 1));
        assert_eq!(fb.pixels()[2], expected_px(1, 2));
        assert_eq!(fb.pixels()[3], expected_px(2, 2));

        // Direct blit reads only the cropped pixels (4 * 4 = 16 bytes) and stages 0 extra bytes,
        // compared to copying the full frame buffer (56 bytes).
        let direct_bytes_read = written * 4;
        let full_staging_bytes = buf.len();
        assert!(direct_bytes_read < full_staging_bytes);
        assert_eq!(full_staging_bytes - direct_bytes_read, 40);
    }

    #[test]
    fn diagnostics_for_invalid_lengths_and_rects() {
        let short = [0u8; 55]; // Needs 2 * 20 + 16 = 56 bytes.
        assert_eq!(
            BgraFrameView::new(&short, 4, 3, 20).unwrap_err(),
            BgraFrameError::BufferTooShort {
                actual: 55,
                required: 56
            }
        );

        let full = [0u8; 56];
        assert_eq!(
            BgraFrameView::new(&full, 4, 3, 12).unwrap_err(),
            BgraFrameError::StrideTooSmall {
                stride_bytes: 12,
                min_row_bytes: 16
            }
        );
        assert_eq!(
            BgraFrameView::new(&full, 0, 3, 16).unwrap_err(),
            BgraFrameError::EmptyDimensions {
                width: 0,
                height: 3
            }
        );

        let view = BgraFrameView::new(&full, 4, 3, 20).expect("valid view");
        let mut dst = [0u32; 4];
        assert_eq!(
            view.blit_to_xrgb8888(&mut dst, 2, 2, IRect::new(3, 0, 5, 2), 0, 0)
                .unwrap_err(),
            BgraFrameError::InvalidSourceRect {
                rect: IRect::new(3, 0, 5, 2),
                width: 4,
                height: 3,
            }
        );
    }
}
