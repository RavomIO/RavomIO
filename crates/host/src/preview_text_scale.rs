//! Independent text-size scaling for host preview accessibility checks.
//!
//! Keeps virtual panel pixel dimensions unchanged while replacing only text
//! metrics, so large-text layout issues (line reflow, scroll bounds, button
//! hit-testing, and focus visibility) surface without confusing them with
//! whole-window magnification.

/// Available bitmap/vector font sizes reported by the active preview target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewTextScale {
    /// Base (100%) font pixel height used by the panel.
    pub base_px: u16,
    /// Requested text scale percentage (e.g. `100`, `125`, `150`, `200`).
    pub requested_pct: u16,
    /// Resolved pixel height used for text metrics.
    pub effective_px: u16,
    /// True when `effective_px` is a simulated fallback rather than an exact
    /// native font asset match.
    pub simulated: bool,
}

impl PreviewTextScale {
    /// Default 100% scale using `base_px` natively.
    #[inline]
    pub const fn default_for(base_px: u16) -> Self {
        let px = if base_px == 0 { 8 } else { base_px };
        Self {
            base_px: px,
            requested_pct: 100,
            effective_px: px,
            simulated: false,
        }
    }

    /// Resolves `requested_pct` against `available_native_px`, preferring an
    /// exact native font size match when available.
    ///
    /// When no native font matches the target height, picks the closest
    /// rounded pixel height (clamped to `>= 1`) and marks `simulated = true`.
    pub fn resolve(base_px: u16, requested_pct: u16, available_native_px: &[u16]) -> Self {
        let base = base_px.max(1);
        let pct = requested_pct.max(50);
        let target_px = ((u32::from(base) * u32::from(pct) + 50) / 100).max(1) as u16;

        if let Some(&exact) = available_native_px.iter().find(|&&px| px == target_px) {
            return Self {
                base_px: base,
                requested_pct: pct,
                effective_px: exact,
                simulated: false,
            };
        }

        // Fall back to the nearest native asset if one is larger than base when
        // enlarging, or otherwise keep the computed target height and mark simulated.
        let simulated_px = target_px;
        Self {
            base_px: base,
            requested_pct: pct,
            effective_px: simulated_px,
            simulated: true,
        }
    }

    /// Resets back to the default 100% native scale.
    #[inline]
    pub const fn reset(self) -> Self {
        Self::default_for(self.base_px)
    }

    /// Returns a human-readable badge describing the active text scale mode.
    ///
    /// Explicitly flags simulated fallback levels so reviewers know whether
    /// real font assets were used.
    pub fn label(self) -> String {
        if self.simulated {
            format!(
                "text {}% ({}px, simulated)",
                self.requested_pct, self.effective_px
            )
        } else {
            format!(
                "text {}% ({}px, native)",
                self.requested_pct, self.effective_px
            )
        }
    }

    /// Approximate advance width for a monospace/UI glyph at `effective_px`.
    #[inline]
    pub const fn glyph_advance_px(self) -> i32 {
        let px = self.effective_px as i32;
        let adv = (px * 3) / 5;
        if adv < 1 { 1 } else { adv }
    }

    /// Line height in pixels (25% leading above `effective_px`).
    #[inline]
    pub const fn line_height_px(self) -> i32 {
        let px = self.effective_px as i32;
        let h = (px * 5) / 4;
        if h < px + 1 { px + 1 } else { h }
    }
}

/// Metrics produced by laying out a preview paragraph + action button inside a
/// fixed panel viewport under a given [`PreviewTextScale`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewTextMetrics {
    pub panel_width: i32,
    pub panel_height: i32,
    pub wrapped_lines: usize,
    pub content_height: i32,
    pub max_scroll_y: i32,
    pub button_hit_y0: i32,
    pub button_hit_y1: i32,
    pub focus_visible: bool,
}

/// Computes wrapped line count for ASCII/byte-length text inside `max_width_px`.
pub fn wrap_line_count(text: &str, max_width_px: i32, scale: PreviewTextScale) -> usize {
    let adv = scale.glyph_advance_px();
    let max_cols = (max_width_px.max(adv) / adv).max(1) as usize;
    let mut lines = 0usize;
    for raw in text.split('\n') {
        let len = raw.chars().count();
        if len == 0 {
            lines += 1;
        } else {
            lines += len.div_ceil(max_cols);
        }
    }
    lines.max(1)
}

/// Evaluates paragraph reflow, scroll range, button hit region, and focus
/// visibility without altering the panel's physical pixel dimensions.
pub fn measure_preview_text(
    panel_width: i32,
    panel_height: i32,
    padding_x: i32,
    text: &str,
    scroll_y: i32,
    scale: PreviewTextScale,
) -> PreviewTextMetrics {
    let inner_w = (panel_width - padding_x * 2).max(1);
    let wrapped_lines = wrap_line_count(text, inner_w, scale);
    let line_h = scale.line_height_px();
    let button_h = line_h + 6;
    let paragraph_h = (wrapped_lines as i32) * line_h;
    let content_height = paragraph_h + 8 + button_h;
    let max_scroll_y = (content_height - panel_height).max(0);
    let clamped_scroll = scroll_y.clamp(0, max_scroll_y);

    let button_hit_y0 = paragraph_h + 8 - clamped_scroll;
    let button_hit_y1 = button_hit_y0 + button_h;
    let focus_visible = button_hit_y1 > 0 && button_hit_y0 < panel_height;

    PreviewTextMetrics {
        panel_width,
        panel_height,
        wrapped_lines,
        content_height,
        max_scroll_y,
        button_hit_y0,
        button_hit_y1,
        focus_visible,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OsFramebuffer;

    #[test]
    fn prefers_native_font_and_flags_simulated_fallback() {
        let native = PreviewTextScale::resolve(8, 150, &[8, 12, 16]);
        assert_eq!(native.effective_px, 12);
        assert!(!native.simulated);
        assert_eq!(native.label(), "text 150% (12px, native)");

        let simulated = PreviewTextScale::resolve(8, 125, &[8, 12, 16]);
        assert_eq!(simulated.effective_px, 10);
        assert!(simulated.simulated);
        assert_eq!(simulated.label(), "text 125% (10px, simulated)");
    }

    #[test]
    fn text_scale_keeps_panel_dimensions_unlike_whole_zoom() {
        let fb = OsFramebuffer::new(128, 64);
        let (_, _, zoom_2x) = fb.viewport_in_window(256, 128);
        assert_eq!(zoom_2x, 2);

        let text_2x = PreviewTextScale::resolve(8, 200, &[8, 16]);
        let m = measure_preview_text(
            fb.width(),
            fb.height(),
            4,
            "Hello RavomIO dynamic preview accessibility check",
            0,
            text_2x,
        );
        assert_eq!(m.panel_width, 128);
        assert_eq!(m.panel_height, 64);
    }

    #[test]
    fn reflow_scroll_hit_focus_and_reset_roundtrip() {
        let text = "Status line one\nStatus line two with extra detail for wrapping";
        let default_scale = PreviewTextScale::default_for(8);
        let large_scale = PreviewTextScale::resolve(8, 200, &[8, 12, 16]);

        let m0 = measure_preview_text(128, 64, 4, text, 0, default_scale);
        let m_big = measure_preview_text(128, 64, 4, text, 0, large_scale);

        assert!(m_big.wrapped_lines > m0.wrapped_lines);
        assert!(m_big.content_height > m0.content_height);
        assert!(m_big.max_scroll_y > m0.max_scroll_y);

        // Scrolling to bottom keeps the action button visible and hittable.
        let m_scrolled = measure_preview_text(128, 64, 4, text, m_big.max_scroll_y, large_scale);
        assert!(m_scrolled.focus_visible);
        assert!(m_scrolled.button_hit_y1 <= 64);

        // Resetting back to default restores exact initial metrics.
        let reset_scale = large_scale.reset();
        let m_reset = measure_preview_text(128, 64, 4, text, 0, reset_scale);
        assert_eq!(m_reset, m0);
    }
}
