//! Offscreen presentation-backend evaluation helpers for comparing pre-present panel pixels
//! against integer-scaled host window blit output.
//!
//! Covers four diagnostic patterns:
//! - small crisp bitmap text cells (`small_text`)
//! - 1px checkerboard (`checkerboard`)
//! - single-pixel horizontal, vertical, and diagonal lines (`single_px_lines`)
//! - hover state toggle (`hover_toggle`)
//!
//! This module does not change the active presentation backend (`winit` + `softbuffer`); it only
//! records metadata and quantifies scaling mismatches and edge shifts.

use ravomio_ui::IRect;
use ravomio_ui::pixel::Xrgb8888;
use ravomio_ui::render::DisplaySink;

use crate::OsFramebuffer;

/// Recorded presentation environment metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentBackendInfo {
    /// Target OS (e.g. `"linux"`, `"windows"`, `"macos"`).
    pub os: String,
    /// Target CPU architecture (e.g. `"x86_64"`, `"aarch64"`).
    pub arch: String,
    /// Active presentation backend identifier.
    pub backend: String,
    /// Integer or fractional scale factor in basis points (`100` = `1.0x`, `200` = `2.0x`).
    pub scale_factor_pct: u32,
    /// Whether window decorations are enabled.
    pub decorated: bool,
    /// `true` when measured strictly offscreen without a live compositor window.
    pub offscreen_only: bool,
}

impl PresentBackendInfo {
    /// Returns metadata for the current process running in offscreen evaluation mode.
    pub fn current_offscreen(scale_factor_pct: u32, decorated: bool) -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            backend: "winit+softbuffer".to_string(),
            scale_factor_pct: scale_factor_pct.max(1),
            decorated,
            offscreen_only: true,
        }
    }
}

/// Diagnostic pattern used for presentation fidelity comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalPattern {
    /// High-frequency 1px checkerboard for aliasing/blur detection.
    Checkerboard,
    /// Single-pixel horizontal, vertical, and diagonal lines for edge-shift detection.
    SinglePxLines,
    /// Crisp 3x5 bitmap glyphs for small-text legibility checks.
    SmallText,
    /// Idle/hovered button toggle for interactive diff checks.
    HoverToggle { hovered: bool },
}

/// Captured pre-present panel buffer and post-blit window buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentSnapshot {
    pub info: PresentBackendInfo,
    pub pattern: EvalPattern,
    pub panel_w: i32,
    pub panel_h: i32,
    pub panel_pixels: Vec<u32>,
    pub win_w: u32,
    pub win_h: u32,
    pub offset_x: i32,
    pub offset_y: i32,
    pub scale: u32,
    pub window_pixels: Vec<u32>,
}

/// Quantified difference between pre-present panel pixels and blitted window pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentEvalMetrics {
    pub scale: u32,
    pub offset_x: i32,
    pub offset_y: i32,
    /// Number of window pixels inside the viewport that differ from the nearest-neighbor source pixel.
    pub mismatched_pixels: usize,
    /// Maximum detected horizontal/vertical edge shift in window pixels.
    pub max_edge_shift_px: i32,
    /// `true` when the blit matches exact integer nearest-neighbor scaling with zero edge shift.
    pub exact_integer_scale: bool,
}

/// Quantified pixel diff for an interactive hover state transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverToggleDiff {
    pub scale: u32,
    pub panel_changed_pixels: usize,
    pub window_changed_pixels: usize,
    pub expected_window_changed_pixels: usize,
    pub matches_exact_scale: bool,
}

const BG_COLOR: u32 = 0x0010_131A;
const FG_COLOR: u32 = 0x00F8_FAFC;
const ACCENT_COLOR: u32 = 0x0038_BDF8;
const HOVER_COLOR: u32 = 0x0022_C55E;

/// Renders `pattern` into `fb` using `DisplaySink<Xrgb8888>`.
pub fn render_eval_pattern(fb: &mut OsFramebuffer, pattern: EvalPattern) {
    let w = fb.width();
    let h = fb.height();
    if w <= 0 || h <= 0 {
        return;
    }
    let mut buf = vec![Xrgb8888(BG_COLOR); (w * h) as usize];

    let set_px = |pixels: &mut [Xrgb8888], x: i32, y: i32, c: u32| {
        if x >= 0 && x < w && y >= 0 && y < h {
            pixels[(y * w + x) as usize] = Xrgb8888(c);
        }
    };

    match pattern {
        EvalPattern::Checkerboard => {
            for y in 0..h {
                for x in 0..w {
                    if (x + y) & 1 == 0 {
                        set_px(&mut buf, x, y, FG_COLOR);
                    }
                }
            }
        }
        EvalPattern::SinglePxLines => {
            let mid_x = w / 2;
            let mid_y = h / 2;
            for x in 0..w {
                set_px(&mut buf, x, mid_y, FG_COLOR);
            }
            for y in 0..h {
                set_px(&mut buf, mid_x, y, ACCENT_COLOR);
            }
            let n = w.min(h);
            for i in 0..n {
                set_px(&mut buf, i, i, HOVER_COLOR);
            }
        }
        EvalPattern::SmallText => {
            // Simple crisp 3x5 glyph bitmaps: 'A', 'B', 'C', '0'
            const GLYPHS: [[u8; 5]; 4] = [
                [0b010, 0b101, 0b111, 0b101, 0b101],
                [0b110, 0b101, 0b110, 0b101, 0b110],
                [0b011, 0b100, 0b100, 0b100, 0b011],
                [0b111, 0b101, 0b101, 0b101, 0b111],
            ];
            let start_x = 2;
            let start_y = 2;
            for (gi, glyph) in GLYPHS.iter().enumerate() {
                let ox = start_x + (gi as i32) * 4;
                for (row, &bits) in glyph.iter().enumerate() {
                    for col in 0..3 {
                        if (bits >> (2 - col)) & 1 == 1 {
                            set_px(&mut buf, ox + col, start_y + row as i32, FG_COLOR);
                        }
                    }
                }
            }
        }
        EvalPattern::HoverToggle { hovered } => {
            let color = if hovered { HOVER_COLOR } else { ACCENT_COLOR };
            let rect = IRect::new(2, 2, (w - 4).max(1), (h - 4).max(1));
            for y in rect.y0..rect.y1 {
                for x in rect.x0..rect.x1 {
                    let on_border =
                        x == rect.x0 || x == rect.x1 - 1 || y == rect.y0 || y == rect.y1 - 1;
                    if on_border || hovered {
                        set_px(&mut buf, x, y, color);
                    }
                }
            }
        }
    }

    fb.clear_dirty_overlay();
    let _ = fb.flush(IRect::new(0, 0, w, h), &buf);
}

/// Captures both pre-present panel pixels and offscreen window blit pixels for `pattern`.
pub fn capture_offscreen_snapshot(
    fb: &mut OsFramebuffer,
    pattern: EvalPattern,
    win_w: u32,
    win_h: u32,
    info: PresentBackendInfo,
) -> PresentSnapshot {
    render_eval_pattern(fb, pattern);
    let panel_pixels = fb.pixels().to_vec();
    let (offset_x, offset_y, scale) = fb.viewport_in_window(win_w, win_h);
    let mut window_pixels = vec![0u32; (win_w as usize) * (win_h as usize)];
    fb.blit_to_window(&mut window_pixels, win_w, win_h, false);
    PresentSnapshot {
        info,
        pattern,
        panel_w: fb.width(),
        panel_h: fb.height(),
        panel_pixels,
        win_w,
        win_h,
        offset_x,
        offset_y,
        scale,
        window_pixels,
    }
}

/// Quantifies scaling mismatch and edge shift inside a captured [`PresentSnapshot`].
pub fn evaluate_snapshot(snapshot: &PresentSnapshot) -> PresentEvalMetrics {
    let s = snapshot.scale.max(1) as i32;
    let pw = snapshot.panel_w;
    let ph = snapshot.panel_h;
    let ww = snapshot.win_w as i32;
    let wh = snapshot.win_h as i32;
    let mut mismatched_pixels = 0usize;
    let mut max_edge_shift_px = 0i32;

    for py in 0..ph {
        for px in 0..pw {
            let expected = snapshot.panel_pixels[(py * pw + px) as usize];
            for sy in 0..s {
                let wy = snapshot.offset_y + py * s + sy;
                if wy < 0 || wy >= wh {
                    continue;
                }
                for sx in 0..s {
                    let wx = snapshot.offset_x + px * s + sx;
                    if wx < 0 || wx >= ww {
                        continue;
                    }
                    let actual = snapshot.window_pixels[(wy * ww + wx) as usize];
                    if actual != expected {
                        mismatched_pixels += 1;
                    }
                }
            }
        }
    }

    // Check left/right edge alignment of the first row inside the viewport.
    let sample_wy = snapshot.offset_y;
    if sample_wy >= 0 && sample_wy < wh && pw > 0 && ph > 0 {
        let row_start = (sample_wy * ww) as usize;
        let expected_left_color = snapshot.panel_pixels[0];
        let expected_left = snapshot.offset_x;
        let mut found_left = None;
        for dx in -2..=2 {
            let wx = expected_left + dx;
            if wx >= 0 && wx < ww && snapshot.window_pixels[row_start + wx as usize] == expected_left_color {
                found_left = Some(dx.abs());
                break;
            }
        }
        if let Some(shift) = found_left {
            max_edge_shift_px = max_edge_shift_px.max(shift);
        }
    }

    PresentEvalMetrics {
        scale: snapshot.scale,
        offset_x: snapshot.offset_x,
        offset_y: snapshot.offset_y,
        mismatched_pixels,
        max_edge_shift_px,
        exact_integer_scale: mismatched_pixels == 0 && max_edge_shift_px == 0,
    }
}

/// Compares idle and hovered snapshots to verify interactive hover scaling fidelity.
pub fn compare_hover_toggle(idle: &PresentSnapshot, hovered: &PresentSnapshot) -> HoverToggleDiff {
    let panel_changed_pixels = idle
        .panel_pixels
        .iter()
        .zip(hovered.panel_pixels.iter())
        .filter(|(a, b)| a != b)
        .count();
    let window_changed_pixels = idle
        .window_pixels
        .iter()
        .zip(hovered.window_pixels.iter())
        .filter(|(a, b)| a != b)
        .count();
    let scale = idle.scale.max(1);
    let expected_window_changed_pixels = panel_changed_pixels * (scale as usize) * (scale as usize);
    HoverToggleDiff {
        scale,
        panel_changed_pixels,
        window_changed_pixels,
        expected_window_changed_pixels,
        matches_exact_scale: window_changed_pixels == expected_window_changed_pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offscreen_eval_patterns_preserve_exact_integer_scaling() {
        let info = PresentBackendInfo::current_offscreen(100, true);
        let mut fb = OsFramebuffer::new(24, 16);

        for pattern in [
            EvalPattern::Checkerboard,
            EvalPattern::SinglePxLines,
            EvalPattern::SmallText,
            EvalPattern::HoverToggle { hovered: false },
            EvalPattern::HoverToggle { hovered: true },
        ] {
            let snap = capture_offscreen_snapshot(&mut fb, pattern, 96, 64, info.clone());
            let metrics = evaluate_snapshot(&snap);
            assert_eq!(metrics.scale, 4);
            assert_eq!(metrics.mismatched_pixels, 0, "pattern={pattern:?}");
            assert_eq!(metrics.max_edge_shift_px, 0, "pattern={pattern:?}");
            assert!(metrics.exact_integer_scale, "pattern={pattern:?}");
        }
    }

    #[test]
    fn hover_toggle_diff_scales_by_square_of_factor() {
        let info = PresentBackendInfo::current_offscreen(200, true);
        let mut fb = OsFramebuffer::new(20, 12);
        let idle = capture_offscreen_snapshot(
            &mut fb,
            EvalPattern::HoverToggle { hovered: false },
            60,
            36,
            info.clone(),
        );
        let hovered = capture_offscreen_snapshot(
            &mut fb,
            EvalPattern::HoverToggle { hovered: true },
            60,
            36,
            info,
        );
        let diff = compare_hover_toggle(&idle, &hovered);
        assert_eq!(diff.scale, 3);
        assert!(diff.panel_changed_pixels > 0);
        assert_eq!(
            diff.window_changed_pixels,
            diff.expected_window_changed_pixels
        );
        assert!(diff.matches_exact_scale);
    }

    #[test]
    fn evaluate_snapshot_detects_mismatched_window_pixel() {
        let info = PresentBackendInfo::current_offscreen(100, false);
        let mut fb = OsFramebuffer::new(16, 12);
        let mut snap = capture_offscreen_snapshot(&mut fb, EvalPattern::Checkerboard, 32, 24, info);
        let idx = (snap.offset_y as usize) * (snap.win_w as usize) + (snap.offset_x as usize);
        snap.window_pixels[idx] ^= 0x00FF_FFFF;
        let metrics = evaluate_snapshot(&snap);
        assert_eq!(metrics.mismatched_pixels, 1);
        assert!(!metrics.exact_integer_scale);
    }
}
