//! Integer Q16 fixed-point animation primitives for devices without floating-point hardware.
//!
//! All types in this module execute with zero floating-point operations in their stepping and
//! evaluation hot paths, avoiding soft-float emulation (`__addsf3`, `__mulsf3`, `__divsf3`) on
//! `riscv32imc` (ESP32-C3 / CH32) and ARM Cortex-M0+/M3 MCUs.

use crate::Easing;

/// Fixed-point `1.0` in unsigned Q16 (`65536`).
pub const Q16_ONE: u32 = 1 << 16;

/// Fixed-point `1.0` in signed Q16 (`65536`).
pub const Q16_ONE_I32: i32 = 1 << 16;

const ONE: u32 = Q16_ONE;

/// Converts an IEEE-754 `f32` to signed Q16 (`65536 == 1.0`), clamped to `[min_q16, max_q16]`,
/// using pure integer bit manipulation (zero soft-float library calls on no-FPU MCUs).
///
/// `NaN` maps to `0` clamped into `[min_q16, max_q16]`.
#[inline(never)]
pub const fn f32_to_q16_clamped(v: f32, min_q16: i32, max_q16: i32) -> i32 {
    let bits = v.to_bits();
    let neg = (bits >> 31) != 0;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x007f_ffff;

    let raw = if exp == 0 {
        0i32
    } else if exp == 0xff {
        if frac != 0 {
            0i32
        } else if neg {
            min_q16
        } else {
            max_q16
        }
    } else {
        // Value = (0x0080_0000 | frac) * 2^(exp - 150); times 2^16 => shift = exp - 134.
        let sig = 0x0080_0000u32 | frac;
        let shift = exp - 134;
        let mag: i32 = if shift >= 7 {
            i32::MAX
        } else if shift >= 0 {
            (sig << (shift as u32)) as i32
        } else {
            let rshift = (-shift) as u32;
            if rshift >= 25 {
                0
            } else {
                ((sig + (1u32 << (rshift - 1))) >> rshift) as i32
            }
        };
        if neg { -mag } else { mag }
    };

    if raw < min_q16 {
        min_q16
    } else if raw > max_q16 {
        max_q16
    } else {
        raw
    }
}

/// Converts a signed Q16 fixed-point integer (`val / 65536.0`) to IEEE-754 `f32` using pure
/// integer bit manipulation (bit-exact for `|val| < 2^24`, zero soft-float calls).
#[inline]
pub const fn q16_to_f32(val: i32) -> f32 {
    if val == 0 {
        return 0.0;
    }
    let sign = if val < 0 { 1u32 << 31 } else { 0 };
    let mag = val.unsigned_abs();
    let msb = 31 - mag.leading_zeros();
    let (exp, mant) = if msb <= 23 {
        (111 + msb, (mag << (23 - msb)) & 0x007f_ffff)
    } else {
        let shift = msb - 23;
        let half = 1u32 << (shift - 1);
        let low_mask = (1u32 << shift) - 1;
        let low = mag & low_mask;
        let shifted = mag >> shift;
        // Round to nearest, ties to even (matches IEEE-754 default rounding).
        let rounded = if low > half || (low == half && (shifted & 1) != 0) {
            shifted + 1
        } else {
            shifted
        };
        if rounded >= (1u32 << 24) {
            (112 + msb, (rounded >> 1) & 0x007f_ffff)
        } else {
            (111 + msb, rounded & 0x007f_ffff)
        }
    };
    f32::from_bits(sign | (exp << 23) | mant)
}

/// Multiplies two signed Q16 fixed-point numbers (`a * b / 65536`), rounded to nearest.
#[inline]
pub const fn q16_mul(a: i32, b: i32) -> i32 {
    (((a as i64) * (b as i64) + 32_768) >> 16) as i32
}

/// Linearly interpolates between `from` and `to` using signed Q16 progress `t_q16` (`65536 == 1.0`).
///
/// Supports overshoot (`t_q16 < 0` or `t_q16 > 65536`) without floating-point arithmetic.
#[inline]
pub const fn lerp_i32_q16(from: i32, to: i32, t_q16: i32) -> i32 {
    let delta = (to as i64) - (from as i64);
    (from as i64 + ((delta * (t_q16 as i64) + 32_768) >> 16)) as i32
}

/// Evaluates quintic ease-out `1 - (1 - t)^5` in pure 32-bit `u32` Q16 math (`t` in `0..=65536`).
#[inline]
pub const fn quintic_ease_out_q16(t: u32) -> u32 {
    if t >= ONE {
        return ONE;
    }
    if t == 0 {
        return 0;
    }
    let r = ONE - t; // 1..=65535, so r * r fits in u32 without overflow.
    let r2 = (r * r + 32_768) >> 16;
    let r4 = (r2 * r2 + 32_768) >> 16;
    let r5 = (r4 * r + 32_768) >> 16;
    ONE - r5
}

/// Evaluates monotonic 1D cubic Bézier `x(s)` in pure 32-bit `u32` Q16 math for `0 < s < 65536`
/// and `0 <= c1, c2 <= 65536`. Uses only native 32-bit multiplies/shifts (no `i64`, no division).
#[inline]
const fn bezier_x_u32_q16(c1: u32, c2: u32, s: u32) -> u32 {
    // Caller ensures 1 <= s <= 65535, so r <= 65535 and s*s, r*r fit in u32 without overflow.
    // Maximum of 3 * r^2 * s / 65536^2 is 4/9 (~29127), so b1 * 65536 <= 1.91e9 < u32::MAX.
    let r = ONE - s;
    let r2 = (r * r + 32_768) >> 16;
    let s2 = (s * s + 32_768) >> 16;
    let b1 = 3 * ((r2 * s + 32_768) >> 16);
    let b2 = 3 * ((r * s2 + 32_768) >> 16);
    let s3 = (s2 * s + 32_768) >> 16;
    let t1 = (b1 * c1 + 32_768) >> 16;
    let t2 = (b2 * c2 + 32_768) >> 16;
    t1 + t2 + s3
}

/// Evaluates 1D cubic Bézier `y(s)` in signed Q16 math, supporting overshoot control points
/// `c1`, `c2` up to `±16.0` (`±1_048_576`). Called once after solving parameter `s`.
#[inline]
const fn bezier_y_i32_q16(c1: i32, c2: i32, s: u32) -> i32 {
    const MAX_CTRL: i64 = 16 * (Q16_ONE as i64);
    if s == 0 {
        return 0;
    }
    if s >= ONE {
        return Q16_ONE_I32;
    }
    let r = ONE - s;
    let r2 = (r * r + 32_768) >> 16;
    let s2 = (s * s + 32_768) >> 16;
    let b1 = (3 * ((r2 * s + 32_768) >> 16)) as i64;
    let b2 = (3 * ((r * s2 + 32_768) >> 16)) as i64;
    let s3 = ((s2 * s + 32_768) >> 16) as i64;
    let c1 = if (c1 as i64) > MAX_CTRL {
        MAX_CTRL
    } else if (c1 as i64) < -MAX_CTRL {
        -MAX_CTRL
    } else {
        c1 as i64
    };
    let c2 = if (c2 as i64) > MAX_CTRL {
        MAX_CTRL
    } else if (c2 as i64) < -MAX_CTRL {
        -MAX_CTRL
    } else {
        c2 as i64
    };
    let t1 = (b1 * c1 + 32_768) >> 16;
    let t2 = (b2 * c2 + 32_768) >> 16;
    (t1 + t2 + s3) as i32
}

/// Solves monotonic `bezier_x_u32_q16(x1, x2, s) == x` via 16-step pure-`u32` integer bisection.
///
/// Requires zero division, zero `i64`, and zero floating-point instructions; converges within 1 Q16 unit.
#[inline(never)]
const fn bezier_solve_s_q16(x1: u32, x2: u32, x: u32) -> u32 {
    if x == 0 {
        return 0;
    }
    if x >= ONE {
        return ONE;
    }
    let mut lo: u32 = 0;
    let mut hi: u32 = ONE;
    let mut i = 0;
    while i < 16 {
        let mid = (lo + hi) >> 1;
        let val = if mid == 0 {
            0
        } else if mid >= ONE {
            ONE
        } else {
            bezier_x_u32_q16(x1, x2, mid)
        };
        if val < x {
            lo = mid;
        } else {
            hi = mid;
        }
        i += 1;
    }
    let val_lo = if lo == 0 { 0 } else { bezier_x_u32_q16(x1, x2, lo) };
    let val_hi = if hi >= ONE { ONE } else { bezier_x_u32_q16(x1, x2, hi) };
    if x.abs_diff(val_lo) <= val_hi.abs_diff(x) {
        lo
    } else {
        hi
    }
}

/// Pure-integer Q16 easing curves, including cubic Bézier presets with overshoot support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum FixedEasing {
    /// Constant speed (`t`).
    Linear,
    /// Quadratic ease-in (`t²`).
    EaseIn,
    /// Quadratic ease-out (`1 - (1 - t)²`).
    EaseOut,
    /// Quadratic ease-in-out.
    EaseInOut,
    /// Cubic ease-out (`1 - (1 - t)^3`).
    CubicOut,
    /// Cubic Bézier with Q16 control points `(x1, y1, x2, y2)` (`65536 == 1.0`).
    /// `x1`/`x2` are clamped to `0..=65536`; `y1`/`y2` may exceed `0..=65536` for spring overshoot.
    CubicBezier(i32, i32, i32, i32),
}

impl FixedEasing {
    /// Matches [`crate::Motion::REVEAL`] (`CubicBezier(0.2, 0.0, 0.0, 1.0)`).
    pub const REVEAL: Self = Self::CubicBezier(13_107, 0, 0, Q16_ONE_I32);

    /// Matches [`crate::Motion::SPRING`] (`CubicBezier(0.34, 1.56, 0.64, 1.0)`).
    pub const SPRING: Self = Self::CubicBezier(22_282, 102_236, 41_943, Q16_ONE_I32);

    /// Matches [`crate::Motion::GLIDE`] (`CubicBezier(0.16, 1.0, 0.3, 1.0)`).
    pub const GLIDE: Self = Self::CubicBezier(10_486, Q16_ONE_I32, 19_661, Q16_ONE_I32);

    /// Converts an [`Easing`] definition into a Q16 [`FixedEasing`] without soft-float math.
    #[inline]
    pub const fn from_easing(easing: Easing) -> Self {
        const MAX_Y: i32 = 16 * Q16_ONE_I32;
        match easing {
            Easing::Linear => Self::Linear,
            Easing::EaseIn => Self::EaseIn,
            Easing::EaseOut => Self::EaseOut,
            Easing::EaseInOut => Self::EaseInOut,
            Easing::CubicBezier(x1, y1, x2, y2) => Self::CubicBezier(
                f32_to_q16_clamped(x1, 0, Q16_ONE_I32),
                f32_to_q16_clamped(y1, -MAX_Y, MAX_Y),
                f32_to_q16_clamped(x2, 0, Q16_ONE_I32),
                f32_to_q16_clamped(y2, -MAX_Y, MAX_Y),
            ),
        }
    }

    /// Evaluates the curve at Q16 time `t` (`0..=65536`) and returns signed Q16 progress.
    ///
    /// Preserves overshoot outside `0..=65536` for [`Self::CubicBezier`].
    pub const fn at_signed(self, t: u32) -> i32 {
        if t >= ONE {
            return Q16_ONE_I32;
        }
        if t == 0 {
            return 0;
        }
        let r = ONE - t;
        match self {
            Self::Linear => t as i32,
            Self::EaseIn => ((t * t + 32_768) >> 16) as i32,
            Self::EaseOut => (ONE - ((r * r + 32_768) >> 16)) as i32,
            Self::EaseInOut if t < ONE / 2 => ((t * t + 16_384) >> 15) as i32,
            Self::EaseInOut => (ONE - ((r * r + 16_384) >> 15)) as i32,
            Self::CubicOut => {
                let r2 = (r * r + 32_768) >> 16;
                (ONE - ((r2 * r + 32_768) >> 16)) as i32
            }
            Self::CubicBezier(x1, y1, x2, y2) => {
                let cx1 = if x1 <= 0 {
                    0
                } else if x1 >= Q16_ONE_I32 {
                    ONE
                } else {
                    x1 as u32
                };
                let cx2 = if x2 <= 0 {
                    0
                } else if x2 >= Q16_ONE_I32 {
                    ONE
                } else {
                    x2 as u32
                };
                let s = bezier_solve_s_q16(cx1, cx2, t);
                bezier_y_i32_q16(y1, y2, s)
            }
        }
    }

    /// Maps normalized Q16 time `t` to bounded Q16 progress (`0..=65536`).
    #[inline]
    pub const fn at(self, t: u32) -> u32 {
        let v = self.at_signed(t);
        if v <= 0 {
            0
        } else if v >= Q16_ONE_I32 {
            ONE
        } else {
            v as u32
        }
    }
}

/// Caller-owned normalized animation track (`0..=65536`). Sample once per frame, not per strip.
/// Timestamps are monotonic wrapping milliseconds; latch completion via `sample`.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FixedTransition {
    from: u32,
    to: u32,
    start: u32,
    duration: u16,
    curve: FixedEasing,
}

impl FixedTransition {
    pub const fn new(on: bool) -> Self {
        let value = if on { ONE } else { 0 };
        Self {
            from: value,
            to: value,
            start: 0,
            duration: 0,
            curve: FixedEasing::Linear,
        }
    }

    /// Set a new target without jumping. Repeating the same target does not restart it.
    pub fn set(&mut self, on: bool, now: u32, duration_ms: u16, curve: FixedEasing) {
        let to = if on { ONE } else { 0 };
        if to == self.to && duration_ms != 0 {
            return;
        }
        self.from = if duration_ms == 0 {
            to
        } else {
            self.sample(now)
        };
        self.to = to;
        self.start = now;
        self.duration = duration_ms;
        self.curve = curve;
    }

    #[inline]
    pub const fn active(&self) -> bool {
        self.from != self.to
    }

    /// Returns progress (`0..=65536`) suitable for [`crate::Color::lerp_q16`].
    pub fn sample(&mut self, now: u32) -> u32 {
        let elapsed = now.wrapping_sub(self.start);
        if !self.active() || elapsed >= self.duration as u32 {
            self.from = self.to;
            return self.to;
        }
        let t = self.curve.at((elapsed << 16) / self.duration as u32);
        let distance = self.to.abs_diff(self.from);
        let delta = if distance == ONE {
            t
        } else {
            (distance * t + 32_768) >> 16
        };
        if self.to > self.from {
            self.from + delta
        } else {
            self.from - delta
        }
    }
}

/// Caller-owned pure-integer scalar transition for arbitrary `i32` values (e.g. pixels or Q16).
///
/// Supports overshoot curves such as [`FixedEasing::SPRING`] and mid-flight retargeting without
/// visual jumps or floating-point instructions.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FixedScalarTransition {
    from: i32,
    to: i32,
    start: u32,
    duration: u16,
    curve: FixedEasing,
}

impl FixedScalarTransition {
    /// Creates a settled scalar transition resting at `value`.
    #[inline]
    pub const fn at(value: i32) -> Self {
        Self {
            from: value,
            to: value,
            start: 0,
            duration: 0,
            curve: FixedEasing::EaseOut,
        }
    }

    /// Current target value.
    #[inline]
    pub const fn target(&self) -> i32 {
        self.to
    }

    /// Returns `true` while the transition has not yet settled at `target`.
    #[inline]
    pub const fn active(&self) -> bool {
        self.from != self.to
    }

    /// Retargets smoothly toward `target` over `duration_ms` starting at `now`.
    pub fn set(&mut self, target: i32, now: u32, duration_ms: u16, curve: FixedEasing) {
        if target == self.to && duration_ms != 0 {
            return;
        }
        self.from = if duration_ms == 0 {
            target
        } else {
            self.sample(now)
        };
        self.to = target;
        self.start = now;
        self.duration = duration_ms;
        self.curve = curve;
    }

    /// Samples the transition at monotonic millisecond timestamp `now`.
    pub fn sample(&mut self, now: u32) -> i32 {
        let elapsed = now.wrapping_sub(self.start);
        if !self.active() || elapsed >= self.duration as u32 {
            self.from = self.to;
            return self.to;
        }
        let t_q16 = ((elapsed as u64) << 16) / (self.duration as u64);
        let eased = self.curve.at_signed(t_q16 as u32);
        lerp_i32_q16(self.from, self.to, eased)
    }
}

/// Pure-integer quintic ease-out scroll glide (`1 - (1 - t)^5`) for no-FPU MCUs.
///
/// Mirrors [`crate::Glide`] without floating-point arithmetic. Positions use `i32` units
/// (e.g. pixels or sub-pixel fixed-point coordinates) and timestamps use wrapping milliseconds.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct FixedGlide {
    from: i32,
    to: i32,
    start: u32,
    duration_ms: u16,
}

impl FixedGlide {
    /// Default smooth scroll glide duration (`160 ms`).
    pub const DEFAULT_MS: u16 = 160;

    /// Creates a stationary glide resting at `pos`.
    #[inline]
    pub const fn at(pos: i32) -> Self {
        Self {
            from: pos,
            to: pos,
            start: 0,
            duration_ms: 0,
        }
    }

    /// Smoothly retargets the scroll offset to `target` over `duration_ms` starting at `now`.
    pub fn set_target(&mut self, target: i32, now: u32, duration_ms: u16) {
        if target == self.to && duration_ms != 0 {
            return;
        }
        self.from = if duration_ms == 0 {
            target
        } else {
            self.position(now)
        };
        self.to = target;
        self.start = now;
        self.duration_ms = duration_ms;
    }

    /// Evaluates the current scroll offset at `now` without mutating state.
    #[inline]
    pub const fn position(&self, now: u32) -> i32 {
        if self.duration_ms == 0 || self.from == self.to {
            return self.to;
        }
        let elapsed = now.wrapping_sub(self.start);
        if elapsed >= self.duration_ms as u32 {
            return self.to;
        }
        let t_q16 = (((elapsed as u64) << 16) / (self.duration_ms as u64)) as u32;
        let eased = quintic_ease_out_q16(t_q16) as i32;
        lerp_i32_q16(self.from, self.to, eased)
    }

    /// Samples the glide at `now`, latching completion once elapsed reaches `duration_ms`.
    pub fn sample(&mut self, now: u32) -> i32 {
        let pos = self.position(now);
        if self.duration_ms == 0 || now.wrapping_sub(self.start) >= self.duration_ms as u32 {
            self.from = self.to;
            self.duration_ms = 0;
        }
        pos
    }

    /// Returns `true` while the glide has not settled at its target.
    #[inline]
    pub const fn is_moving(&self, now: u32) -> bool {
        self.duration_ms > 0
            && self.from != self.to
            && now.wrapping_sub(self.start) < self.duration_ms as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Easing, Glide, Motion};

    #[test]
    fn f32_q16_bit_conversions_match_float_reference() {
        // Exact bit equality for q16_to_f32 across all values in [-2.0, 2.0] and extreme i32 values.
        for v in (-131_072..=131_072).step_by(17) {
            assert_eq!(q16_to_f32(v).to_bits(), ((v as f32) / 65_536.0).to_bits());
        }
        for v in [0, 1, -1, Q16_ONE_I32, -Q16_ONE_I32, 16_777_215, 16_777_216, i32::MAX, i32::MIN] {
            assert_eq!(
                q16_to_f32(v).to_bits(),
                ((v as f32) / 65_536.0).to_bits(),
                "mismatch for v={v}"
            );
        }

        // f32_to_q16_clamped matches (v * 65536).round() and handles NaN/Inf/negative cleanly.
        assert_eq!(f32_to_q16_clamped(f32::NAN, 0, Q16_ONE_I32), 0);
        assert_eq!(f32_to_q16_clamped(f32::INFINITY, 0, Q16_ONE_I32), Q16_ONE_I32);
        assert_eq!(f32_to_q16_clamped(f32::NEG_INFINITY, -Q16_ONE_I32, Q16_ONE_I32), -Q16_ONE_I32);
        assert_eq!(f32_to_q16_clamped(-0.0, 0, Q16_ONE_I32), 0);
        for i in -200..=200 {
            let f = i as f32 * 0.0137;
            let got = f32_to_q16_clamped(f, -16 * Q16_ONE_I32, 16 * Q16_ONE_I32);
            let expected = (f * 65_536.0).round() as i32;
            assert!((got - expected).abs() <= 1, "f={f}: got={got}, expected={expected}");
        }
    }

    #[test]
    fn curves_match_within_one_unit() {
        for (fixed, reference) in [
            (FixedEasing::Linear, Easing::Linear),
            (FixedEasing::EaseIn, Easing::EaseIn),
            (FixedEasing::EaseOut, Easing::EaseOut),
            (FixedEasing::EaseInOut, Easing::EaseInOut),
        ] {
            for t in 0..=ONE {
                let expected = reference.at(t as f32 / ONE as f32) * ONE as f32;
                assert!((fixed.at(t) as f32 - expected).abs() <= 1.0);
            }
        }
    }

    #[test]
    fn cubic_out_matches_float_within_one_unit() {
        for t in 0..=ONE {
            let x = t as f64 / ONE as f64;
            let r = 1.0 - x;
            let expected = (1.0 - r * r * r) * ONE as f64;
            let actual = FixedEasing::CubicOut.at(t) as f64;
            assert!(
                (actual - expected).abs() <= 1.0,
                "t={t}: actual={actual}, expected={expected}"
            );
        }
        assert_eq!(FixedEasing::CubicOut.at(0), 0);
        assert_eq!(FixedEasing::CubicOut.at(ONE), ONE);
        assert_eq!(FixedEasing::CubicOut.at(u32::MAX), ONE);
    }

    #[test]
    fn cubic_bezier_presets_match_f32_reference_closely() {
        let cases = [
            ("REVEAL", FixedEasing::REVEAL, Motion::REVEAL.easing),
            ("SPRING", FixedEasing::SPRING, Motion::SPRING.easing),
            ("GLIDE", FixedEasing::GLIDE, Motion::GLIDE.easing),
            (
                "STD",
                FixedEasing::from_easing(Easing::CubicBezier(0.4, 0.0, 0.2, 1.0)),
                Easing::CubicBezier(0.4, 0.0, 0.2, 1.0),
            ),
        ];

        for (label, fixed, reference) in cases {
            let mut max_err = 0.0f32;
            // Sample densely across 0..=65536 (every 64 steps = 1025 samples per curve)
            for step in 0..=1024u32 {
                let t_q16 = step * 64;
                let t_f32 = t_q16 as f32 / ONE as f32;
                let got = fixed.at_signed(t_q16) as f32 / ONE as f32;
                let expected = reference.at(t_f32);
                let err = (got - expected).abs();
                if err > max_err {
                    max_err = err;
                }
            }
            assert!(
                max_err < 0.0005,
                "{label} Q16 max error {max_err} exceeded 5e-4"
            );
            assert_eq!(fixed.at_signed(0), 0);
            assert_eq!(fixed.at_signed(ONE), Q16_ONE_I32);
        }

        // Verify SPRING overshoot is preserved in at_signed and clamped in at()
        let spring_peak = FixedEasing::SPRING.at_signed((ONE * 65) / 100);
        assert!(spring_peak > Q16_ONE_I32, "expected overshoot > 65536, got {spring_peak}");
        assert_eq!(FixedEasing::SPRING.at((ONE * 65) / 100), ONE);
    }

    #[test]
    fn reversal_wrap_and_snap() {
        let mut track = FixedTransition::new(false);
        track.set(true, u32::MAX - 49, 100, FixedEasing::Linear);
        track.set(true, 0, 100, FixedEasing::Linear);
        assert_eq!(track.sample(0), ONE / 2);
        track.set(false, 0, 100, FixedEasing::EaseOut);
        assert_eq!(track.sample(0), ONE / 2);
        assert_eq!(track.sample(50), ONE / 8);
        assert_eq!(track.sample(100), 0);
        assert!(!track.active());
        track.set(true, 200, 0, FixedEasing::Linear);
        assert_eq!(track.sample(200), ONE);
        assert!(!track.active());
    }

    #[test]
    fn scalar_transition_overshoot_and_retarget() {
        let mut tr = FixedScalarTransition::at(10);
        assert!(!tr.active());
        tr.set(110, 1000, 200, FixedEasing::SPRING);
        assert!(tr.active());
        let peak = tr.sample(1130); // t = 0.65 -> spring overshoot above 110
        assert!(peak > 110, "expected spring overshoot > 110, got {peak}");

        // Mid-flight retarget back to 0 starts seamlessly from current sampled value.
        let before_rev = tr.sample(1140);
        tr.set(0, 1140, 100, FixedEasing::Linear);
        assert_eq!(tr.sample(1140), before_rev);
        assert_eq!(tr.sample(1240), 0);
        assert!(!tr.active());
    }

    #[test]
    fn fixed_glide_matches_f32_glide_and_settles() {
        let mut fg = FixedGlide::at(0);
        let mut g = Glide::at(0.0);
        fg.set_target(1000, 50, FixedGlide::DEFAULT_MS);
        g.set_target(1000.0, Glide::DEFAULT_SECONDS);

        for dt_ms in [20u32, 40, 80, 120, 160] {
            let fixed_pos = fg.position(50 + dt_ms);
            let mut g_clone = g;
            let f32_pos = g_clone.step(dt_ms as f32 * 0.001);
            assert!(
                (fixed_pos as f32 - f32_pos).abs() <= 1.0,
                "at dt={dt_ms}ms: fixed={fixed_pos}, f32={f32_pos}"
            );
        }
        assert!(fg.is_moving(100));
        assert_eq!(fg.sample(50 + FixedGlide::DEFAULT_MS as u32), 1000);
        assert!(!fg.is_moving(50 + FixedGlide::DEFAULT_MS as u32));
    }
}
