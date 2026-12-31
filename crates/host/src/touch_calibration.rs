//! Host-side touch calibration wizard, Q16.16 affine fitting, and coordinate error reporting.
//!
//! All measurements produced by this module are **host-simulated** unless supplied with samples
//! captured on physical hardware. The affine transform is kept independent of panel orientation
//! (`MADCTL` / display rotation).

use std::fmt;

/// Q16.16 scale factor (`1.0 == 65_536`).
pub const Q16_ONE: i32 = 1 << 16;

/// A single raw-touch to target-screen correspondence sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchSample {
    pub raw_x: i32,
    pub raw_y: i32,
    pub screen_x: i32,
    pub screen_y: i32,
}

/// Q16.16 fixed-point 2D affine calibration parameters.
///
/// Maps raw touch coordinates `(rx, ry)` to calibrated screen coordinates `(sx, sy)`:
/// - `sx = (a * rx + b * ry + tx) >> 16` (rounded to nearest)
/// - `sy = (c * rx + d * ry + ty) >> 16` (rounded to nearest)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AffineQ16 {
    pub a: i32,
    pub b: i32,
    pub tx: i32,
    pub c: i32,
    pub d: i32,
    pub ty: i32,
}

impl AffineQ16 {
    /// Identity mapping (`sx = rx`, `sy = ry`).
    pub const fn identity() -> Self {
        Self {
            a: Q16_ONE,
            b: 0,
            tx: 0,
            c: 0,
            d: Q16_ONE,
            ty: 0,
        }
    }

    /// Applies the Q16.16 affine transform to a raw touch coordinate with rounding.
    #[inline]
    pub const fn map(&self, raw_x: i32, raw_y: i32) -> (i32, i32) {
        let rx = raw_x as i64;
        let ry = raw_y as i64;
        let half = 1i64 << 15;
        let x = (self.a as i64) * rx + (self.b as i64) * ry + (self.tx as i64);
        let y = (self.c as i64) * rx + (self.d as i64) * ry + (self.ty as i64);
        let sx = (x + if x >= 0 { half } else { -half }) >> 16;
        let sy = (y + if y >= 0 { half } else { -half }) >> 16;
        (sx as i32, sy as i32)
    }

    /// Formats the parameters as a Rust `const` definition for board firmware reuse.
    pub fn export_rust_const(&self, name: &str) -> String {
        format!(
            "pub const {name}: AffineQ16 = AffineQ16 {{\n    a: {}, b: {}, tx: {},\n    c: {}, d: {}, ty: {},\n}};",
            self.a, self.b, self.tx, self.c, self.d, self.ty
        )
    }
}

impl Default for AffineQ16 {
    fn default() -> Self {
        Self::identity()
    }
}

/// Errors returned during touch calibration fitting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationError {
    /// Fewer than 3 calibration samples were provided.
    InsufficientSamples { got: usize },
    /// Samples are collinear or nearly singular; affine fit is ill-conditioned.
    DegenerateSamples,
    /// Fitted coefficients do not fit in Q16.16 `i32`.
    Overflow,
}

impl fmt::Display for CalibrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsufficientSamples { got } => {
                write!(f, "need at least 3 touch samples, got {got}")
            }
            Self::DegenerateSamples => {
                write!(f, "touch samples are collinear or degenerate")
            }
            Self::Overflow => {
                write!(f, "fitted affine coefficients overflow Q16.16 i32")
            }
        }
    }
}

impl std::error::Error for CalibrationError {}

/// Coordinate error summary for a fitted [`AffineQ16`] transform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalibrationReport {
    pub params: AffineQ16,
    pub train_count: usize,
    pub train_max_error_px: f64,
    pub holdout_count: usize,
    pub holdout_max_error_px: f64,
    pub holdout_rms_error_px: f64,
}

impl CalibrationReport {
    /// Formats a human-readable summary annotated as host-simulated.
    pub fn format_summary(&self) -> String {
        format!(
            "[host-simulated] train={} max_err={:.3}px | holdout={} max_err={:.3}px rms_err={:.3}px",
            self.train_count,
            self.train_max_error_px,
            self.holdout_count,
            self.holdout_max_error_px,
            self.holdout_rms_error_px
        )
    }
}

/// Maintains the active valid calibration parameters and falls back safely on errors.
#[derive(Debug, Clone, Copy, Default)]
pub struct CalibrationState {
    active: AffineQ16,
}

impl CalibrationState {
    /// Creates a new calibration state initialized with `initial` parameters.
    pub const fn new(initial: AffineQ16) -> Self {
        Self { active: initial }
    }

    /// Returns the last known valid calibration parameters.
    #[inline]
    pub const fn active(&self) -> AffineQ16 {
        self.active
    }

    /// Attempts to fit and apply `samples`; on error, preserves the previous valid parameters.
    pub fn update_from_samples(
        &mut self,
        samples: &[TouchSample],
    ) -> Result<AffineQ16, CalibrationError> {
        let fitted = fit_affine_q16(samples)?;
        self.active = fitted;
        Ok(fitted)
    }
}

/// Simple multi-point touch calibration wizard generating evenly spaced targets.
#[derive(Debug, Clone)]
pub struct CalibrationWizard {
    targets: Vec<(i32, i32)>,
    samples: Vec<TouchSample>,
}

impl CalibrationWizard {
    /// Creates a 5-point wizard (4 inset corners + center) for a `width × height` panel.
    pub fn five_point(width: i32, height: i32) -> Self {
        let mx = (width / 10).max(1);
        let my = (height / 10).max(1);
        let targets = vec![
            (mx, my),
            (width - 1 - mx, my),
            (width - 1 - mx, height - 1 - my),
            (mx, height - 1 - my),
            (width / 2, height / 2),
        ];
        Self {
            targets,
            samples: Vec::with_capacity(5),
        }
    }

    /// Returns the next target `(screen_x, screen_y)` to tap, or `None` when complete.
    pub fn next_target(&self) -> Option<(i32, i32)> {
        self.targets.get(self.samples.len()).copied()
    }

    /// Records a raw touch sample for the current target.
    pub fn record_raw(&mut self, raw_x: i32, raw_y: i32) -> bool {
        let Some((screen_x, screen_y)) = self.next_target() else {
            return false;
        };
        self.samples.push(TouchSample {
            raw_x,
            raw_y,
            screen_x,
            screen_y,
        });
        true
    }

    /// Returns the collected samples so far.
    pub fn samples(&self) -> &[TouchSample] {
        &self.samples
    }

    /// Fits the collected samples and evaluates error against optional `holdout` points.
    pub fn finish(&self, holdout: &[TouchSample]) -> Result<CalibrationReport, CalibrationError> {
        calibrate_with_holdout(&self.samples, holdout)
    }
}

/// Evaluates `(max_error_px, rms_error_px)` for `params` on `samples`.
pub fn evaluate_calibration(params: &AffineQ16, samples: &[TouchSample]) -> (f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut max_err = 0.0f64;
    let mut sum_sq = 0.0f64;
    for s in samples {
        let (px, py) = params.map(s.raw_x, s.raw_y);
        let dx = (px - s.screen_x) as f64;
        let dy = (py - s.screen_y) as f64;
        let d2 = dx * dx + dy * dy;
        let d = d2.sqrt();
        if d > max_err {
            max_err = d;
        }
        sum_sq += d2;
    }
    (max_err, (sum_sq / samples.len() as f64).sqrt())
}

/// Fits Q16.16 affine parameters from `train` and evaluates on both `train` and `holdout`.
pub fn calibrate_with_holdout(
    train: &[TouchSample],
    holdout: &[TouchSample],
) -> Result<CalibrationReport, CalibrationError> {
    let params = fit_affine_q16(train)?;
    let (train_max_error_px, _) = evaluate_calibration(&params, train);
    let (holdout_max_error_px, holdout_rms_error_px) = evaluate_calibration(&params, holdout);
    Ok(CalibrationReport {
        params,
        train_count: train.len(),
        train_max_error_px,
        holdout_count: holdout.len(),
        holdout_max_error_px,
        holdout_rms_error_px,
    })
}

/// Fits a Q16.16 2D affine transform using ordinary least squares (3×3 normal equations).
pub fn fit_affine_q16(samples: &[TouchSample]) -> Result<AffineQ16, CalibrationError> {
    if samples.len() < 3 {
        return Err(CalibrationError::InsufficientSamples { got: samples.len() });
    }

    let mut ata = [[0.0f64; 3]; 3];
    let mut atbx = [0.0f64; 3];
    let mut atby = [0.0f64; 3];

    for s in samples {
        let v = [s.raw_x as f64, s.raw_y as f64, 1.0];
        let sx = s.screen_x as f64;
        let sy = s.screen_y as f64;
        for i in 0..3 {
            atbx[i] += v[i] * sx;
            atby[i] += v[i] * sy;
            for j in 0..3 {
                ata[i][j] += v[i] * v[j];
            }
        }
    }

    let [a, b, tx] = solve_3x3(ata, atbx).ok_or(CalibrationError::DegenerateSamples)?;
    let [c, d, ty] = solve_3x3(ata, atby).ok_or(CalibrationError::DegenerateSamples)?;

    Ok(AffineQ16 {
        a: to_q16(a)?,
        b: to_q16(b)?,
        tx: to_q16(tx)?,
        c: to_q16(c)?,
        d: to_q16(d)?,
        ty: to_q16(ty)?,
    })
}

fn to_q16(v: f64) -> Result<i32, CalibrationError> {
    if !v.is_finite() {
        return Err(CalibrationError::Overflow);
    }
    let scaled = (v * Q16_ONE as f64).round();
    if scaled < i32::MIN as f64 || scaled > i32::MAX as f64 {
        return Err(CalibrationError::Overflow);
    }
    Ok(scaled as i32)
}

fn solve_3x3(mut m: [[f64; 3]; 3], mut rhs: [f64; 3]) -> Option<[f64; 3]> {
    for col in 0..3 {
        let mut pivot_row = col;
        let mut max_abs = m[col][col].abs();
        for (row, rvals) in m.iter().enumerate().skip(col + 1) {
            let val = rvals[col].abs();
            if val > max_abs {
                max_abs = val;
                pivot_row = row;
            }
        }
        if max_abs < 1e-6 {
            return None;
        }
        if pivot_row != col {
            m.swap(col, pivot_row);
            rhs.swap(col, pivot_row);
        }
        let pivot = m[col][col];
        for row in (col + 1)..3 {
            let factor = m[row][col] / pivot;
            for k in col..3 {
                m[row][k] -= factor * m[col][k];
            }
            rhs[row] -= factor * rhs[col];
        }
    }

    let mut x = [0.0f64; 3];
    for row in (0..3).rev() {
        let mut sum = rhs[row];
        for k in (row + 1)..3 {
            sum -= m[row][k] * x[k];
        }
        x[row] = sum / m[row][row];
    }
    Some(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_from_transform(
        raw_x: i32,
        raw_y: i32,
        sx_fn: impl Fn(f64, f64) -> f64,
        sy_fn: impl Fn(f64, f64) -> f64,
    ) -> TouchSample {
        TouchSample {
            raw_x,
            raw_y,
            screen_x: sx_fn(raw_x as f64, raw_y as f64).round() as i32,
            screen_y: sy_fn(raw_x as f64, raw_y as f64).round() as i32,
        }
    }

    #[test]
    fn fits_known_affine_transform_with_low_holdout_error() {
        let sx = |rx: f64, ry: f64| 0.08 * rx + 0.002 * ry - 12.0;
        let sy = |rx: f64, ry: f64| -0.001 * rx + 0.06 * ry - 8.0;

        let train = vec![
            sample_from_transform(400, 400, sx, sy),
            sample_from_transform(3600, 400, sx, sy),
            sample_from_transform(3600, 3600, sx, sy),
            sample_from_transform(400, 3600, sx, sy),
            sample_from_transform(2000, 2000, sx, sy),
        ];
        let holdout = vec![
            sample_from_transform(1200, 900, sx, sy),
            sample_from_transform(2900, 2700, sx, sy),
        ];

        let report = calibrate_with_holdout(&train, &holdout).unwrap();
        assert!(report.train_max_error_px <= 1.5);
        assert!(report.holdout_max_error_px <= 1.5);
        assert!(
            report
                .params
                .export_rust_const("TOUCH_CAL")
                .contains("pub const TOUCH_CAL: AffineQ16")
        );
    }

    #[test]
    fn reports_holdout_error_under_noise() {
        let train = vec![
            TouchSample {
                raw_x: 400,
                raw_y: 400,
                screen_x: 20,
                screen_y: 22,
            },
            TouchSample {
                raw_x: 3600,
                raw_y: 400,
                screen_x: 260,
                screen_y: 19,
            },
            TouchSample {
                raw_x: 3600,
                raw_y: 3600,
                screen_x: 258,
                screen_y: 218,
            },
            TouchSample {
                raw_x: 400,
                raw_y: 3600,
                screen_x: 22,
                screen_y: 220,
            },
        ];
        let holdout = vec![TouchSample {
            raw_x: 2000,
            raw_y: 2000,
            screen_x: 140,
            screen_y: 120,
        }];

        let report = calibrate_with_holdout(&train, &holdout).unwrap();
        assert!(report.holdout_max_error_px <= 4.0);
        assert!(report.holdout_rms_error_px <= report.holdout_max_error_px + 1e-9);
    }

    #[test]
    fn rejects_collinear_and_insufficient_samples() {
        let insufficient = vec![TouchSample {
            raw_x: 0,
            raw_y: 0,
            screen_x: 0,
            screen_y: 0,
        }];
        assert_eq!(
            fit_affine_q16(&insufficient),
            Err(CalibrationError::InsufficientSamples { got: 1 })
        );

        let collinear = vec![
            TouchSample {
                raw_x: 100,
                raw_y: 100,
                screen_x: 10,
                screen_y: 10,
            },
            TouchSample {
                raw_x: 200,
                raw_y: 200,
                screen_x: 20,
                screen_y: 20,
            },
            TouchSample {
                raw_x: 300,
                raw_y: 300,
                screen_x: 30,
                screen_y: 30,
            },
        ];
        assert_eq!(
            fit_affine_q16(&collinear),
            Err(CalibrationError::DegenerateSamples)
        );
    }

    #[test]
    fn fallback_preserves_last_valid_parameters() {
        let valid = vec![
            TouchSample {
                raw_x: 0,
                raw_y: 0,
                screen_x: 10,
                screen_y: 20,
            },
            TouchSample {
                raw_x: 100,
                raw_y: 0,
                screen_x: 110,
                screen_y: 20,
            },
            TouchSample {
                raw_x: 0,
                raw_y: 100,
                screen_x: 10,
                screen_y: 120,
            },
        ];
        let mut state = CalibrationState::default();
        let saved = state.update_from_samples(&valid).unwrap();

        let bad = vec![
            TouchSample {
                raw_x: 10,
                raw_y: 10,
                screen_x: 1,
                screen_y: 1,
            },
            TouchSample {
                raw_x: 20,
                raw_y: 20,
                screen_x: 2,
                screen_y: 2,
            },
            TouchSample {
                raw_x: 30,
                raw_y: 30,
                screen_x: 3,
                screen_y: 3,
            },
        ];
        assert_eq!(
            state.update_from_samples(&bad),
            Err(CalibrationError::DegenerateSamples)
        );
        assert_eq!(state.active(), saved);
    }

    #[test]
    fn wizard_collects_five_points_and_reports() {
        let mut wizard = CalibrationWizard::five_point(284, 240);
        while let Some((tx, ty)) = wizard.next_target() {
            assert!(wizard.record_raw(tx * 10 + 100, ty * 12 + 80));
        }
        assert_eq!(wizard.next_target(), None);
        let report = wizard.finish(&[]).unwrap();
        assert_eq!(report.train_count, 5);
        assert!(report.train_max_error_px <= 1.0);
    }
}
