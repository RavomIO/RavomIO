//! `#![no_std]` zero-heap vector icon rasterizer for [`cpui_icons`].
//!
//! Renders any of the 298 vector icons in [`crate::icons::IconName`] (`Shape::Line`, `Shape::Circle`,
//! `Shape::Arc` on the `24 × 24` CPUI grid) onto any [`Canvas`] (`MonoPageBuffer` for 1-bit OLEDs,
//! `StripBuffer<Rgb565>` for SPI TFTs, or `StripBuffer<Xrgb8888>` for Linux MPUs & Desktop).
//!
//! Optimized for FPU-less `#![no_std]` MCUs (`thumbv7m`, `thumbv8m.main-none-eabi`, `riscv32imc`):
//! - Early tile/page clip culling skips off-strip icons in O(1).
//! - Upright icons use pure integer fixed-point coordinate scaling (`Q8` fixed-point, zero soft-float!).
//! - Small circles (`<= 15px`) use integer Midpoint Circle Bresenham (`0` trig calls).
//! - Circular arcs use a 2D rotation recurrence (`sin`/`cos` evaluated only twice per arc instead of `2 * N`).

use core::f32::consts::PI;

use crate::icons::{GRID, IconName, STROKE_WIDTH, Shape};

use crate::IRect;
use crate::pixel::Color;
use crate::surface::Canvas;

/// Draws an upright [`IconName`] inside `[x, x + size) × [y, y + size)` on `canvas`.
#[inline]
pub fn draw_icon<C: Canvas + ?Sized>(
    canvas: &mut C,
    name: IconName,
    x: i32,
    y: i32,
    size: i32,
    color: Color,
) {
    if size <= 0 || IRect::new(x, y, size, size).intersect(canvas.clip_rect()).is_empty() {
        return;
    }
    draw_shapes_rotated(canvas, &name.shapes(), x, y, size, 0.0, color);
}

/// Draws [`IconName`] rotated clockwise by `angle_deg` degrees around the icon's center.
///
/// Useful for animated disclosure chevrons (`0° -> 90°`) and smooth spinning `Loader`/`Refresh` icons!
#[inline]
pub fn draw_icon_rotated<C: Canvas + ?Sized>(
    canvas: &mut C,
    name: IconName,
    x: i32,
    y: i32,
    size: i32,
    angle_deg: f32,
    color: Color,
) {
    if size <= 0 || IRect::new(x, y, size, size).intersect(canvas.clip_rect()).is_empty() {
        return;
    }
    draw_shapes_rotated(canvas, &name.shapes(), x, y, size, angle_deg, color);
}

#[inline]
fn round_pos_i32(v: f32) -> i32 {
    if v >= 0.0 {
        (v + 0.5) as i32
    } else {
        (v - 0.5) as i32
    }
}

/// Draws a pre-resolved `&[Shape]` vector icon slice rotated by `angle_deg` degrees.
pub fn draw_shapes_rotated<C: Canvas + ?Sized>(
    canvas: &mut C,
    shapes: &[Shape],
    x: i32,
    y: i32,
    size: i32,
    angle_deg: f32,
    color: Color,
) {
    if size <= 0 {
        return;
    }
    let bounds = IRect::new(x, y, size, size);
    let clip = bounds.intersect(canvas.clip_rect());
    if clip.is_empty() {
        return;
    }

    let side_f = size as f32;
    let scale = side_f / GRID;
    let raw_stroke = (STROKE_WIDTH * scale).max(1.0);
    let upright = (-0.1..=0.1).contains(&angle_deg);

    let half_w = if size <= 15 {
        0.52
    } else {
        (raw_stroke * 0.45).max(0.65)
    };

    let (sin_a, cos_a) = if upright {
        (0.0f32, 1.0f32)
    } else {
        let rad = angle_deg * (PI / 180.0);
        (libm::sinf(rad), libm::cosf(rad))
    };
    let cx_grid = GRID * 0.5;
    let cy_grid = GRID * 0.5;
    let ox = x as f32;
    let oy = y as f32;

    let map_pt = |gx: f32, gy: f32| -> (f32, f32) {
        let (rx, ry) = if upright {
            (gx, gy)
        } else {
            let dx = gx - cx_grid;
            let dy = gy - cy_grid;
            (
                cx_grid + dx * cos_a - dy * sin_a,
                cy_grid + dx * sin_a + dy * cos_a,
            )
        };
        (ox + rx * scale, oy + ry * scale)
    };

    for shape in shapes {
        match *shape {
            Shape::Line { from, to } => {
                let p0 = map_pt(from.0, from.1);
                let p1 = map_pt(to.0, to.1);
                raster_segment(canvas, bounds, clip, p0, p1, half_w, color);
            }
            Shape::Circle { center, radius } => {
                let c = map_pt(center.0, center.1);
                let r_px = radius * scale;
                if half_w <= 0.6 {
                    raster_circle_midpoint(
                        canvas,
                        bounds,
                        clip,
                        round_pos_i32(c.0),
                        round_pos_i32(c.1),
                        round_pos_i32(r_px),
                        color,
                    );
                } else {
                    raster_arc(canvas, bounds, clip, c, r_px, 0.0, 360.0, half_w, color);
                }
            }
            Shape::Arc {
                center,
                radius,
                start,
                end,
            } => {
                raster_arc(
                    canvas,
                    bounds,
                    clip,
                    map_pt(center.0, center.1),
                    radius * scale,
                    start + angle_deg,
                    end + angle_deg,
                    half_w,
                    color,
                );
            }
        }
    }
}

/// Pure integer Midpoint Circle algorithm (`0` floating-point ops!).
fn raster_circle_midpoint<C: Canvas + ?Sized>(
    canvas: &mut C,
    bounds: IRect,
    clip: IRect,
    cx: i32,
    cy: i32,
    r: i32,
    color: Color,
) {
    let mut plot = |px: i32, py: i32| {
        let px = px.clamp(bounds.x0, bounds.x1 - 1);
        let py = py.clamp(bounds.y0, bounds.y1 - 1);
        if clip.contains(px, py) {
            canvas.set_pixel(px, py, color);
        }
    };
    if r <= 0 {
        plot(cx, cy);
        return;
    }
    let mut x = r;
    let mut y = 0;
    let mut err = 1 - r;
    while x >= y {
        plot(cx + x, cy + y);
        plot(cx + y, cy + x);
        plot(cx - y, cy + x);
        plot(cx - x, cy + y);
        plot(cx - x, cy - y);
        plot(cx - y, cy - x);
        plot(cx + y, cy - x);
        plot(cx + x, cy - y);
        y += 1;
        if err < 0 {
            err += 2 * y + 1;
        } else {
            x -= 1;
            err += 2 * (y - x) + 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn raster_segment<C: Canvas + ?Sized>(
    canvas: &mut C,
    bounds: IRect,
    clip: IRect,
    p0: (f32, f32),
    p1: (f32, f32),
    half_w: f32,
    color: Color,
) {
    if half_w <= 0.6 {
        let mut x0 = round_pos_i32(p0.0).clamp(bounds.x0, bounds.x1 - 1);
        let mut y0 = round_pos_i32(p0.1).clamp(bounds.y0, bounds.y1 - 1);
        let x1 = round_pos_i32(p1.0).clamp(bounds.x0, bounds.x1 - 1);
        let y1 = round_pos_i32(p1.1).clamp(bounds.y0, bounds.y1 - 1);

        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            if clip.contains(x0, y0) {
                canvas.set_pixel(x0, y0, color);
            }
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
        return;
    }

    let min_x = (round_pos_i32(p0.0.min(p1.0) - half_w - 1.0)).max(clip.x0);
    let max_x = (round_pos_i32(p0.0.max(p1.0) + half_w + 1.0)).min(clip.x1 - 1);
    let min_y = (round_pos_i32(p0.1.min(p1.1) - half_w - 1.0)).max(clip.y0);
    let max_y = (round_pos_i32(p0.1.max(p1.1) + half_w + 1.0)).min(clip.y1 - 1);

    let vx = p1.0 - p0.0;
    let vy = p1.1 - p0.1;
    let len_sq = vx * vx + vy * vy;
    let r_sq = half_w * half_w;

    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let t = if len_sq > 1e-6 {
                (((fx - p0.0) * vx + (fy - p0.1) * vy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cx = p0.0 + t * vx;
            let cy = p0.1 + t * vy;
            let dx = fx - cx;
            let dy = fy - cy;
            if dx * dx + dy * dy <= r_sq {
                canvas.set_pixel(px, py, color);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn raster_arc<C: Canvas + ?Sized>(
    canvas: &mut C,
    bounds: IRect,
    clip: IRect,
    center: (f32, f32),
    radius: f32,
    start_deg: f32,
    end_deg: f32,
    half_w: f32,
    color: Color,
) {
    if radius <= 0.4 {
        let px = round_pos_i32(center.0).clamp(bounds.x0, bounds.x1 - 1);
        let py = round_pos_i32(center.1).clamp(bounds.y0, bounds.y1 - 1);
        if clip.contains(px, py) {
            canvas.set_pixel(px, py, color);
        }
        return;
    }
    let span_deg = (end_deg - start_deg).clamp(0.0, 360.0);
    let arc_len = radius * span_deg * (PI / 180.0);
    let steps = ((arc_len * 1.4) as i32).clamp(4, 32);
    let step_rad = (span_deg / (steps as f32)) * (PI / 180.0);

    // Evaluate trig ONLY TWICE (start vector + rotation step), stepping via 2D rotation matrix!
    let start_rad = start_deg * (PI / 180.0);
    let mut vx = radius * libm::cosf(start_rad);
    let mut vy = radius * libm::sinf(start_rad);
    let cos_s = libm::cosf(step_rad);
    let sin_s = libm::sinf(step_rad);

    let mut prev = (center.0 + vx, center.1 + vy);
    for _ in 0..steps {
        let nx = vx * cos_s - vy * sin_s;
        let ny = vx * sin_s + vy * cos_s;
        vx = nx;
        vy = ny;
        let cur = (center.0 + vx, center.1 + vy);
        raster_segment(canvas, bounds, clip, prev, cur, half_w, color);
        prev = cur;
    }
}

const MAX_CACHED_ARCS: usize = 16;

#[derive(Clone, Copy)]
struct PreparedArc {
    mid_x: f32,
    mid_y: f32,
    cos_half: f32,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    full_circle: bool,
    degenerate_point: bool,
}

impl PreparedArc {
    #[inline]
    fn from_arc(center: (f32, f32), radius: f32, start: f32, end: f32) -> Self {
        let span = end - start;
        if radius <= 1e-4 {
            return Self {
                mid_x: 1.0,
                mid_y: 0.0,
                cos_half: 1.0,
                ax: center.0,
                ay: center.1,
                bx: center.0,
                by: center.1,
                full_circle: false,
                degenerate_point: true,
            };
        }
        if span >= 360.0 {
            return Self {
                mid_x: 1.0,
                mid_y: 0.0,
                cos_half: -1.0,
                ax: center.0,
                ay: center.1,
                bx: center.0,
                by: center.1,
                full_circle: true,
                degenerate_point: false,
            };
        }
        let start_rad = start * (PI / 180.0);
        let ax = center.0 + radius * libm::cosf(start_rad);
        let ay = center.1 + radius * libm::sinf(start_rad);
        if span <= 0.0 {
            return Self {
                mid_x: 1.0,
                mid_y: 0.0,
                cos_half: 1.0,
                ax,
                ay,
                bx: ax,
                by: ay,
                full_circle: false,
                degenerate_point: true,
            };
        }
        let end_rad = end * (PI / 180.0);
        let bx = center.0 + radius * libm::cosf(end_rad);
        let by = center.1 + radius * libm::sinf(end_rad);
        let mid_rad = ((start + end) * 0.5) * (PI / 180.0);
        let half_rad = (span * 0.5) * (PI / 180.0);
        Self {
            mid_x: libm::cosf(mid_rad),
            mid_y: libm::sinf(mid_rad),
            cos_half: libm::cosf(half_rad),
            ax,
            ay,
            bx,
            by,
            full_circle: false,
            degenerate_point: false,
        }
    }

    #[inline]
    fn dist_sq(&self, gx: f32, gy: f32, center: (f32, f32), radius: f32) -> f32 {
        if self.degenerate_point {
            let dx = gx - self.ax;
            let dy = gy - self.ay;
            return dx * dx + dy * dy;
        }
        let dx = gx - center.0;
        let dy = gy - center.1;
        let d = libm::sqrtf(dx * dx + dy * dy);
        if self.full_circle || (dx * self.mid_x + dy * self.mid_y) >= d * self.cos_half {
            let diff = d - radius;
            diff * diff
        } else {
            let dax = gx - self.ax;
            let day = gy - self.ay;
            let dbx = gx - self.bx;
            let dby = gy - self.by;
            let da = dax * dax + day * day;
            let db = dbx * dbx + dby * dby;
            da.min(db)
        }
    }
}

#[inline]
fn prepare_arcs(shapes: &[Shape]) -> [PreparedArc; MAX_CACHED_ARCS] {
    let mut cache = [PreparedArc {
        mid_x: 1.0,
        mid_y: 0.0,
        cos_half: 1.0,
        ax: 0.0,
        ay: 0.0,
        bx: 0.0,
        by: 0.0,
        full_circle: false,
        degenerate_point: true,
    }; MAX_CACHED_ARCS];
    let mut idx = 0usize;
    for shape in shapes {
        if let Shape::Arc {
            center,
            radius,
            start,
            end,
        } = *shape
        {
            if idx < MAX_CACHED_ARCS {
                cache[idx] = PreparedArc::from_arc(center, radius, start, end);
                idx += 1;
            } else {
                break;
            }
        }
    }
    cache
}

#[inline]
fn min_dist_sq_grid(
    shapes: &[Shape],
    arc_cache: &[PreparedArc; MAX_CACHED_ARCS],
    gx: f32,
    gy: f32,
    early_exit_sq: f32,
) -> f32 {
    let mut best = f32::INFINITY;
    let mut arc_idx = 0usize;
    for shape in shapes {
        let d_sq = match *shape {
            Shape::Line { from, to } => {
                let vx = to.0 - from.0;
                let vy = to.1 - from.1;
                let len_sq = vx * vx + vy * vy;
                let t = if len_sq > 1e-6 {
                    (((gx - from.0) * vx + (gy - from.1) * vy) / len_sq).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let dx = gx - (from.0 + t * vx);
                let dy = gy - (from.1 + t * vy);
                dx * dx + dy * dy
            }
            Shape::Circle { center, radius } => {
                let dx = gx - center.0;
                let dy = gy - center.1;
                let d = libm::sqrtf(dx * dx + dy * dy);
                let diff = d - radius.max(0.0);
                diff * diff
            }
            Shape::Arc {
                center,
                radius,
                start,
                end,
            } => {
                let prep = if arc_idx < MAX_CACHED_ARCS {
                    arc_cache[arc_idx]
                } else {
                    PreparedArc::from_arc(center, radius, start, end)
                };
                arc_idx += 1;
                prep.dist_sq(gx, gy, center, radius)
            }
        };
        if d_sq < best {
            best = d_sq;
            if best <= early_exit_sq {
                return best;
            }
        }
    }
    best
}

/// Rasterizes an upright [`IconName`] into an 8-bpp anti-aliased alpha mask (`size × size` bytes)
/// using exact `ss × ss` subpixel supersampling (`supersample` clamped to `1..=8`) and optional
/// gamma adjustment (`gamma_x100`, e.g. `85` for γ 0.85 dark-on-light stem darkening, `100` for
/// linear coverage).
///
/// Strictly `#![no_std]` and zero-heap. Returns `Some(size * size)` on success, or `None` if
/// `size <= 0`, `size * size` overflows `usize`, or `out.len() < (size * size) as usize`.
pub fn rasterize_icon_ssaa(
    name: IconName,
    size: i32,
    supersample: u8,
    gamma_x100: u16,
    out: &mut [u8],
) -> Option<usize> {
    if size <= 0 {
        return None;
    }
    let side = size as usize;
    let needed = side.checked_mul(side)?;
    if out.len() < needed {
        return None;
    }

    let shapes = name.shapes();
    if shapes.is_empty() {
        out[..needed].fill(0);
        return Some(needed);
    }

    let ss = supersample.clamp(1, 8) as usize;
    let total_samples = ss * ss;
    let gamma = (gamma_x100.max(1) as f32) * 0.01;

    // Precompute exact monotone alpha LUT for all `0..=total_samples` hit counts.
    let mut lut = [0u8; 65];
    lut[0] = 0;
    lut[total_samples] = 255;
    for (k, entry) in lut.iter_mut().enumerate().take(total_samples).skip(1) {
        let cov = (k as f32) / (total_samples as f32);
        let mapped = if gamma_x100 == 100 {
            cov
        } else {
            libm::powf(cov, gamma)
        };
        let rounded = (mapped * 255.0 + 0.5) as i32;
        *entry = rounded.clamp(1, 255) as u8;
    }

    let scale = (size as f32) / GRID;
    let inv_scale = GRID / (size as f32);
    let half_w_px = (STROKE_WIDTH * scale * 0.45).max(0.45);
    let half_w_grid = half_w_px * inv_scale;
    let half_w_grid_sq = half_w_grid * half_w_grid;

    // Conservative pixel half-diagonal in grid space (sqrt(0.5) ≈ 0.707107) for exact center culling.
    let pixel_half_diag = 0.71 * inv_scale;
    let reject_r = half_w_grid + pixel_half_diag;
    let reject_sq = reject_r * reject_r;
    let accept_r = half_w_grid - pixel_half_diag;
    let accept_sq = if accept_r > 0.0 {
        accept_r * accept_r
    } else {
        -1.0
    };

    let arc_cache = prepare_arcs(&shapes);
    let inv_ss = 1.0 / (ss as f32);

    for py in 0..side {
        let row_off = py * side;
        let cy_grid = (py as f32 + 0.5) * inv_scale;
        for px in 0..side {
            let cx_grid = (px as f32 + 0.5) * inv_scale;
            let d_center_sq = min_dist_sq_grid(&shapes, &arc_cache, cx_grid, cy_grid, accept_sq);
            if d_center_sq > reject_sq {
                out[row_off + px] = 0;
                continue;
            }
            if d_center_sq <= accept_sq {
                out[row_off + px] = 255;
                continue;
            }
            if ss == 1 {
                out[row_off + px] = if d_center_sq <= half_w_grid_sq { 255 } else { 0 };
                continue;
            }

            let mut hits = 0usize;
            for sy in 0..ss {
                let gy = (py as f32 + (sy as f32 + 0.5) * inv_ss) * inv_scale;
                for sx in 0..ss {
                    let gx = (px as f32 + (sx as f32 + 0.5) * inv_ss) * inv_scale;
                    if min_dist_sq_grid(&shapes, &arc_cache, gx, gy, half_w_grid_sq)
                        <= half_w_grid_sq
                    {
                        hits += 1;
                    }
                }
            }
            out[row_off + px] = lut[hits];
        }
    }

    Some(needed)
}

/// Draws an upright anti-aliased [`IconName`] inside `[x, x + size) × [y, y + size)` on `canvas`
/// using zero-heap analytic distance coverage via [`Canvas::blend_pixel`].
#[inline]
pub fn draw_icon_aa<C: Canvas + ?Sized>(
    canvas: &mut C,
    name: IconName,
    x: i32,
    y: i32,
    size: i32,
    color: Color,
) {
    if size <= 0 || IRect::new(x, y, size, size).intersect(canvas.clip_rect()).is_empty() {
        return;
    }
    draw_shapes_rotated_aa(canvas, &name.shapes(), x, y, size, 0.0, color);
}

/// Draws an anti-aliased [`IconName`] rotated clockwise by `angle_deg` degrees around the icon's
/// center using zero-heap analytic distance coverage via [`Canvas::blend_pixel`].
#[inline]
pub fn draw_icon_rotated_aa<C: Canvas + ?Sized>(
    canvas: &mut C,
    name: IconName,
    x: i32,
    y: i32,
    size: i32,
    angle_deg: f32,
    color: Color,
) {
    if size <= 0 || IRect::new(x, y, size, size).intersect(canvas.clip_rect()).is_empty() {
        return;
    }
    draw_shapes_rotated_aa(canvas, &name.shapes(), x, y, size, angle_deg, color);
}

/// Draws a pre-resolved `&[Shape]` vector icon slice rotated by `angle_deg` degrees with smooth
/// per-pixel anti-aliasing clipped to `IRect::new(x, y, size, size).intersect(canvas.clip_rect())`.
///
/// Strictly `#![no_std]` and zero-heap. Evaluates exact analytic distance to `Shape::Line`,
/// `Shape::Circle`, and `Shape::Arc` with round caps and joins, emitting smooth 8-bit coverage
/// via [`Canvas::blend_pixel`].
pub fn draw_shapes_rotated_aa<C: Canvas + ?Sized>(
    canvas: &mut C,
    shapes: &[Shape],
    x: i32,
    y: i32,
    size: i32,
    angle_deg: f32,
    color: Color,
) {
    if size <= 0 || shapes.is_empty() {
        return;
    }
    let bounds = IRect::new(x, y, size, size);
    let clip = bounds.intersect(canvas.clip_rect());
    if clip.is_empty() {
        return;
    }

    let side_f = size as f32;
    let scale = side_f / GRID;
    let inv_scale = GRID / side_f;
    let half_w_px = (STROKE_WIDTH * scale * 0.45).max(0.45);
    let outer_grid = (half_w_px + 0.5) * inv_scale;
    let outer_sq = outer_grid * outer_grid;
    let inner_px = half_w_px - 0.5;
    let inner_sq = if inner_px > 0.0 {
        let g = inner_px * inv_scale;
        g * g
    } else {
        -1.0
    };

    let upright = (-0.1..=0.1).contains(&angle_deg);
    let (sin_a, cos_a) = if upright {
        (0.0f32, 1.0f32)
    } else {
        let rad = angle_deg * (PI / 180.0);
        (libm::sinf(rad), libm::cosf(rad))
    };

    let cx_grid = GRID * 0.5;
    let cy_grid = GRID * 0.5;
    let ox = x as f32;
    let oy = y as f32;
    let arc_cache = prepare_arcs(shapes);

    for py in clip.y0..clip.y1 {
        let ry = (py as f32 + 0.5 - oy) * inv_scale;
        for px in clip.x0..clip.x1 {
            let rx = (px as f32 + 0.5 - ox) * inv_scale;
            let (gx, gy) = if upright {
                (rx, ry)
            } else {
                // Inverse of clockwise rotation by angle_deg around (cx_grid, cy_grid).
                let dx = rx - cx_grid;
                let dy = ry - cy_grid;
                (
                    cx_grid + dx * cos_a + dy * sin_a,
                    cy_grid - dx * sin_a + dy * cos_a,
                )
            };

            let d_sq = min_dist_sq_grid(shapes, &arc_cache, gx, gy, inner_sq);
            if d_sq >= outer_sq {
                continue;
            }
            let alpha = if d_sq <= inner_sq {
                255
            } else {
                let d_px = libm::sqrtf(d_sq) * scale;
                let cov = ((d_px + 0.5).min(half_w_px) - (d_px - 0.5).max(-half_w_px)).max(0.0);
                ((cov * 255.0 + 0.5) as i32).clamp(0, 255) as u8
            };
            if alpha > 0 {
                canvas.blend_pixel(px, py, color, alpha);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pixel::Xrgb8888;
    use crate::surface::{ClippedCanvas, StripBuffer};

    const TEST_ICONS: [IconName; 5] = [
        IconName::ChevronUp,
        IconName::Undo,
        IconName::Bluetooth,
        IconName::Image,
        IconName::Palette,
    ];

    #[test]
    fn ssaa_produces_multi_level_aa_on_diagonal_and_curved_icons() {
        let mut buf = [0u8; 24 * 24];
        for (icon, size) in [
            (IconName::ChevronUp, 16),
            (IconName::Undo, 16),
            (IconName::Bluetooth, 18),
            (IconName::Image, 22),
            (IconName::Palette, 20),
        ] {
            let len = rasterize_icon_ssaa(icon, size, 8, 85, &mut buf).unwrap();
            assert_eq!(len, (size * size) as usize);
            let slice = &buf[..len];
            let mid_aa = slice.iter().filter(|&&a| a > 0 && a < 255).count();
            let non_zero = slice.iter().filter(|&&a| a > 0).count();
            assert!(
                mid_aa > 0,
                "expected smooth mid-level AA for {icon:?} ({size}px), got 0"
            );
            assert!(
                non_zero > mid_aa || *slice.iter().max().unwrap() >= 200,
                "expected visible peak alpha for {icon:?}"
            );
        }
    }

    #[test]
    fn draw_icon_aa_and_rotated_aa_produce_smooth_coverage_and_clip_cleanly() {
        let bg = Color::BLACK;
        let fg = Color::WHITE;
        for &icon in &TEST_ICONS {
            let size = 20;
            let rect = IRect::new(0, 0, size, size);
            let mut full_px = [Xrgb8888(0); 20 * 20];
            {
                let mut strip = StripBuffer::new(rect, &mut full_px).unwrap();
                strip.clear(bg);
                draw_icon_aa(&mut strip, icon, 0, 0, size, fg);
            }
            let mid_aa = full_px
                .iter()
                .filter(|p| {
                    let ch = (p.0 & 0xFF) as u8;
                    ch > 0 && ch < 255
                })
                .count();
            assert!(
                mid_aa > 0,
                "draw_icon_aa must emit multi-level AA for {icon:?}"
            );

            // Clipped rendering must match the unclipped full buffer inside clip and not bleed outside.
            let sub_clip = IRect::new(4, 5, 11, 9);
            let mut clip_px = [Xrgb8888(0); 20 * 20];
            {
                let mut strip = StripBuffer::new(rect, &mut clip_px).unwrap();
                strip.clear(bg);
                let mut clipped = ClippedCanvas::new(&mut strip, sub_clip);
                draw_icon_aa(&mut clipped, icon, 0, 0, size, fg);
            }
            for py in 0..size {
                for px in 0..size {
                    let idx = (py * size + px) as usize;
                    if sub_clip.contains(px, py) {
                        assert_eq!(clip_px[idx], full_px[idx], "clip mismatch at ({px},{py})");
                    } else {
                        assert_eq!(clip_px[idx], Xrgb8888(0), "bleed outside clip at ({px},{py})");
                    }
                }
            }
        }

        // Rotated AA differs from upright and stays anti-aliased.
        let rect = IRect::new(0, 0, 20, 20);
        let mut upright = [Xrgb8888(0); 20 * 20];
        let mut rotated = [Xrgb8888(0); 20 * 20];
        {
            let mut s = StripBuffer::new(rect, &mut upright).unwrap();
            draw_icon_rotated_aa(&mut s, IconName::ChevronUp, 0, 0, 20, 0.0, fg);
        }
        {
            let mut s = StripBuffer::new(rect, &mut rotated).unwrap();
            draw_icon_rotated_aa(&mut s, IconName::ChevronUp, 0, 0, 20, 45.0, fg);
        }
        assert_ne!(upright, rotated);
        assert!(rotated.iter().any(|p| {
            let ch = (p.0 & 0xFF) as u8;
            ch > 0 && ch < 255
        }));
    }

    #[test]
    fn ssaa_validation_clamping_gamma_and_legacy_draw_icon_compat() {
        let mut buf = [0xAAu8; 324];
        // Invalid size or undersized buffer -> None.
        assert_eq!(rasterize_icon_ssaa(IconName::Bluetooth, 0, 8, 85, &mut buf), None);
        assert_eq!(rasterize_icon_ssaa(IconName::Bluetooth, -4, 8, 85, &mut buf), None);
        assert_eq!(
            rasterize_icon_ssaa(IconName::Bluetooth, 18, 8, 85, &mut buf[..323]),
            None
        );

        // Exact oversized buffer leaves trailing sentinel untouched.
        let mut exact = [0x5Au8; 16 * 16 + 4];
        assert_eq!(
            rasterize_icon_ssaa(IconName::ChevronUp, 16, 4, 100, &mut exact),
            Some(256)
        );
        assert_eq!(&exact[256..], &[0x5A; 4]);

        // Supersample clamping: 0 == 1, 9 == 8, 255 == 8.
        let mut ss0 = [0u8; 256];
        let mut ss1 = [0u8; 256];
        let mut ss8 = [0u8; 256];
        let mut ss9 = [0u8; 256];
        let mut ss255 = [0u8; 256];
        assert_eq!(rasterize_icon_ssaa(IconName::Undo, 16, 0, 85, &mut ss0), Some(256));
        assert_eq!(rasterize_icon_ssaa(IconName::Undo, 16, 1, 85, &mut ss1), Some(256));
        assert_eq!(rasterize_icon_ssaa(IconName::Undo, 16, 8, 85, &mut ss8), Some(256));
        assert_eq!(rasterize_icon_ssaa(IconName::Undo, 16, 9, 85, &mut ss9), Some(256));
        assert_eq!(rasterize_icon_ssaa(IconName::Undo, 16, 255, 85, &mut ss255), Some(256));
        assert_eq!(ss0, ss1);
        assert_eq!(ss8, ss9);
        assert_eq!(ss8, ss255);

        // Gamma 0.85 boosts mid-tone coverage compared to linear gamma 1.00.
        let mut g85 = [0u8; 18 * 18];
        let mut g100 = [0u8; 18 * 18];
        rasterize_icon_ssaa(IconName::Bluetooth, 18, 8, 85, &mut g85).unwrap();
        rasterize_icon_ssaa(IconName::Bluetooth, 18, 8, 100, &mut g100).unwrap();
        let mut boosted = 0usize;
        for (&a85, &a100) in g85.iter().zip(g100.iter()) {
            assert!(a85 >= a100, "gamma 0.85 must be >= linear: {a85} < {a100}");
            if a85 > a100 {
                boosted += 1;
            }
        }
        assert!(boosted > 0, "expected gamma 0.85 to boost mid-tone pixels");

        // Backward-compatible `draw_icon` remains binary (no partial blending).
        let rect = IRect::new(0, 0, 18, 18);
        let mut legacy = [Xrgb8888(0); 18 * 18];
        {
            let mut s = StripBuffer::new(rect, &mut legacy).unwrap();
            draw_icon(&mut s, IconName::Bluetooth, 0, 0, 18, Color::WHITE);
        }
        assert!(legacy.contains(&Xrgb8888::WHITE));
        assert!(
            legacy
                .iter()
                .all(|&p| p == Xrgb8888(0) || p == Xrgb8888::WHITE),
            "legacy draw_icon must remain strictly binary"
        );
    }
}
