//! Unified invalidation decision table for display environment changes and window resume.
//!
//! Records the rendering environment snapshot (`theme_id`, `text_scale_milli`, `pixel_format`,
//! `aa_policy`, panel dimensions, and scale factor) alongside the last presented frame so that
//! identical parameters never trigger redundant refreshes, while each kind of change escalates
//! to the exact minimal pipeline phase (`Reuse`, `Repaint`, or `Remeasure`).

/// Target pixel format used by the preview host surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 1-bit monochrome OLED page buffer.
    Mono1Bpp,
    /// 16-bit RGB565 SPI TFT framebuffer.
    Rgb565,
    /// 32-bit `0x00RRGGBB` desktop framebuffer.
    Xrgb8888,
}

/// Anti-aliasing policy for text and vector rasterization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AaPolicy {
    /// Crisp aliased pixels (1-bit mask).
    None,
    /// Grayscale coverage anti-aliasing.
    Grayscale,
    /// Subpixel RGB anti-aliasing.
    Subpixel,
}

/// Minimal rendering pipeline phase required after a display environment change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InvalidationPhase {
    /// Environment is unchanged; the last presented frame can be reused as-is.
    Reuse,
    /// Geometry and text metrics are unchanged, but pixels must be repainted.
    Repaint,
    /// Layout / text metrics changed; remeasure and repaint are required.
    Remeasure,
}

/// Snapshot of display parameters that affect measurement or rasterization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RenderEnv {
    /// Panel width in physical pixels.
    pub width: i32,
    /// Panel height in physical pixels.
    pub height: i32,
    /// Display/DPI scale factor in thousandths (`1000` == `1.0x`).
    pub scale_milli: u32,
    /// Theme identifier.
    pub theme_id: u32,
    /// Text/font scale factor in thousandths (`1000` == `1.0x`).
    pub text_scale_milli: u32,
    /// Target framebuffer pixel format.
    pub pixel_format: PixelFormat,
    /// Rasterization anti-aliasing policy.
    pub aa_policy: AaPolicy,
}

impl Default for RenderEnv {
    fn default() -> Self {
        Self {
            width: 320,
            height: 240,
            scale_milli: 1000,
            theme_id: 0,
            text_scale_milli: 1000,
            pixel_format: PixelFormat::Xrgb8888,
            aa_policy: AaPolicy::Grayscale,
        }
    }
}

/// Pure decision table mapping a transition `(prev -> next)` to the minimal [`InvalidationPhase`].
///
/// - Size (`width`, `height`), display scale (`scale_milli`), or text scale (`text_scale_milli`)
///   changes require [`InvalidationPhase::Remeasure`].
/// - Theme (`theme_id`), pixel format (`pixel_format`), or anti-aliasing (`aa_policy`) changes
///   require [`InvalidationPhase::Repaint`].
/// - Identical environments return [`InvalidationPhase::Reuse`].
#[must_use]
pub fn classify_env_diff(prev: &RenderEnv, next: &RenderEnv) -> InvalidationPhase {
    if prev == next {
        return InvalidationPhase::Reuse;
    }
    if prev.width != next.width
        || prev.height != next.height
        || prev.scale_milli != next.scale_milli
        || prev.text_scale_milli != next.text_scale_milli
    {
        return InvalidationPhase::Remeasure;
    }
    InvalidationPhase::Repaint
}

/// Tracks the last rendered [`RenderEnv`] version and refresh count for a preview host.
#[derive(Debug, Default, Clone)]
pub struct EnvTracker {
    last_env: Option<RenderEnv>,
    version: u64,
    refresh_count: u64,
}

impl EnvTracker {
    /// Creates an empty tracker before any frame has been rendered.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_env: None,
            version: 0,
            refresh_count: 0,
        }
    }

    /// Last committed rendering environment, if any.
    #[inline]
    #[must_use]
    pub const fn last_env(&self) -> Option<&RenderEnv> {
        self.last_env.as_ref()
    }

    /// Monotonic environment version; increments only when a refresh is required.
    #[inline]
    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Total number of refreshes triggered by environment changes or window resume.
    #[inline]
    #[must_use]
    pub const fn refresh_count(&self) -> u64 {
        self.refresh_count
    }

    /// Evaluates `env` against the last committed environment and updates internal state.
    ///
    /// Returns [`InvalidationPhase::Reuse`] without incrementing `version` or `refresh_count`
    /// when `env` matches the last committed snapshot.
    pub fn update(&mut self, env: RenderEnv) -> InvalidationPhase {
        let phase = match self.last_env.as_ref() {
            None => InvalidationPhase::Remeasure,
            Some(prev) => classify_env_diff(prev, &env),
        };
        if phase != InvalidationPhase::Reuse {
            self.last_env = Some(env);
            self.version += 1;
            self.refresh_count += 1;
        }
        phase
    }

    /// Marks a window resume event where the surface contents may have been lost.
    ///
    /// If no frame has ever been rendered, returns [`InvalidationPhase::Remeasure`];
    /// otherwise returns [`InvalidationPhase::Repaint`] and records a refresh.
    pub fn on_window_resume(&mut self) -> InvalidationPhase {
        let phase = if self.last_env.is_none() {
            InvalidationPhase::Remeasure
        } else {
            InvalidationPhase::Repaint
        };
        self.version += 1;
        self.refresh_count += 1;
        phase
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_remeasures_and_repeat_reuses() {
        let mut tracker = EnvTracker::new();
        let env = RenderEnv::default();

        assert_eq!(tracker.update(env), InvalidationPhase::Remeasure);
        assert_eq!(tracker.version(), 1);
        assert_eq!(tracker.refresh_count(), 1);

        // Repeating the exact same parameters must not trigger a refresh.
        assert_eq!(tracker.update(env), InvalidationPhase::Reuse);
        assert_eq!(tracker.version(), 1);
        assert_eq!(tracker.refresh_count(), 1);
    }

    #[test]
    fn visual_only_changes_trigger_repaint() {
        let base = RenderEnv::default();
        let cases = [
            RenderEnv {
                theme_id: 1,
                ..base
            },
            RenderEnv {
                pixel_format: PixelFormat::Rgb565,
                ..base
            },
            RenderEnv {
                aa_policy: AaPolicy::None,
                ..base
            },
        ];

        for next in cases {
            assert_eq!(classify_env_diff(&base, &next), InvalidationPhase::Repaint);
            let mut tracker = EnvTracker::new();
            assert_eq!(tracker.update(base), InvalidationPhase::Remeasure);
            assert_eq!(tracker.update(next), InvalidationPhase::Repaint);
            assert_eq!(tracker.refresh_count(), 2);
            // Repeating the new env reuses again.
            assert_eq!(tracker.update(next), InvalidationPhase::Reuse);
            assert_eq!(tracker.refresh_count(), 2);
        }
    }

    #[test]
    fn geometry_and_text_scale_changes_trigger_remeasure() {
        let base = RenderEnv::default();
        let cases = [
            RenderEnv {
                width: 480,
                ..base
            },
            RenderEnv {
                height: 320,
                ..base
            },
            RenderEnv {
                scale_milli: 2000,
                ..base
            },
            RenderEnv {
                text_scale_milli: 1250,
                ..base
            },
        ];

        for next in cases {
            assert_eq!(
                classify_env_diff(&base, &next),
                InvalidationPhase::Remeasure
            );
            let mut tracker = EnvTracker::new();
            assert_eq!(tracker.update(base), InvalidationPhase::Remeasure);
            assert_eq!(tracker.update(next), InvalidationPhase::Remeasure);
            assert_eq!(tracker.refresh_count(), 2);
        }
    }

    #[test]
    fn combined_change_escalates_to_remeasure() {
        let base = RenderEnv::default();
        let next = RenderEnv {
            theme_id: 2,
            pixel_format: PixelFormat::Mono1Bpp,
            text_scale_milli: 1500,
            ..base
        };
        assert_eq!(
            classify_env_diff(&base, &next),
            InvalidationPhase::Remeasure
        );
    }

    #[test]
    fn window_resume_invalidates_without_false_remeasure() {
        let mut tracker = EnvTracker::new();
        assert_eq!(tracker.on_window_resume(), InvalidationPhase::Remeasure);
        assert_eq!(tracker.refresh_count(), 1);

        let env = RenderEnv::default();
        assert_eq!(tracker.update(env), InvalidationPhase::Remeasure);
        assert_eq!(tracker.refresh_count(), 2);

        assert_eq!(tracker.on_window_resume(), InvalidationPhase::Repaint);
        assert_eq!(tracker.refresh_count(), 3);
        assert_eq!(tracker.version(), 3);
    }
}
