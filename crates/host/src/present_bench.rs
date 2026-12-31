//! Dual-mode benchmark harness separating offscreen pixel drawing cost from
//! display-synchronized window presentation cost for the same UI scene.
//!
//! When no display server is available (e.g. headless CI or SSH), the window
//! measurement is explicitly marked as [`WindowStatus::SkippedNoDisplay`]
//! instead of substituting offscreen numbers.

use std::fmt::Write as _;
use std::time::Instant;

use crate::OsFramebuffer;

/// Fixed scene configuration shared by both offscreen and window paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SceneConfig {
    /// Virtual panel width in physical pixels.
    pub width: i32,
    /// Virtual panel height in physical pixels.
    pub height: i32,
    /// Number of frames to execute in each mode.
    pub frames: usize,
    /// Fixed theme identifier.
    pub theme_id: u32,
    /// Fixed font identifier.
    pub font_id: u32,
    /// Deterministic input seed driving scene updates.
    pub input_seed: u64,
}

impl SceneConfig {
    /// Creates a new [`SceneConfig`].
    pub const fn new(
        width: i32,
        height: i32,
        frames: usize,
        theme_id: u32,
        font_id: u32,
        input_seed: u64,
    ) -> Self {
        Self {
            width,
            height,
            frames,
            theme_id,
            font_id,
            input_seed,
        }
    }
}

/// Per-frame timing and change-detection sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSample {
    /// Zero-based frame index.
    pub frame_index: usize,
    /// Wall-clock time spent drawing pixels into [`OsFramebuffer`] (nanoseconds).
    pub draw_wall_ns: u64,
    /// Process/thread CPU time attributed to drawing (nanoseconds, `0` if unavailable).
    pub draw_cpu_ns: u64,
    /// Wall-clock time spent waiting on window/display presentation (nanoseconds).
    pub present_wait_ns: u64,
    /// Total frame wall-clock time (`draw_wall_ns + present_wait_ns` plus harness overhead).
    pub total_wall_ns: u64,
    /// FNV-1a 64-bit hash of the frame's `0x00RRGGBB` pixel buffer.
    pub pixel_hash: u64,
    /// Whether the pixel buffer changed compared to the previous frame.
    pub changed: bool,
}

/// Aggregated result for the pure offscreen drawing path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffscreenReport {
    /// Scene configuration used for this run.
    pub config: SceneConfig,
    /// Per-frame timing samples.
    pub samples: Vec<FrameSample>,
    /// Sum of `draw_wall_ns` across all frames.
    pub total_draw_wall_ns: u64,
    /// Sum of `draw_cpu_ns` across all frames.
    pub total_draw_cpu_ns: u64,
    /// Count of frames whose pixels differed from the previous frame.
    pub changed_frames: usize,
    /// Hash of the final frame's pixels.
    pub final_pixel_hash: u64,
    /// Final frame's raw `0x00RRGGBB` pixels for exact comparison.
    pub final_pixels: Vec<u32>,
}

/// Whether the window presentation path was actually measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowStatus {
    /// Window presentation was executed and timed.
    Measured,
    /// Window presentation was skipped because no display server was detected.
    SkippedNoDisplay {
        /// Human-readable reason explaining why the window path was skipped.
        reason: String,
    },
}

/// Aggregated result for the window-presented path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowReport {
    /// Measurement status (`Measured` or `SkippedNoDisplay`).
    pub status: WindowStatus,
    /// Per-frame timing samples (empty when skipped).
    pub samples: Vec<FrameSample>,
    /// Sum of `draw_wall_ns` across all frames.
    pub total_draw_wall_ns: u64,
    /// Sum of `draw_cpu_ns` across all frames.
    pub total_draw_cpu_ns: u64,
    /// Sum of `present_wait_ns` across all frames.
    pub total_present_wait_ns: u64,
    /// Sum of `total_wall_ns` across all frames.
    pub total_wall_ns: u64,
    /// Count of frames whose pixels differed from the previous frame.
    pub changed_frames: usize,
    /// Hash of the final frame's pixels (`0` when skipped).
    pub final_pixel_hash: u64,
    /// Final frame's raw `0x00RRGGBB` pixels (empty when skipped).
    pub final_pixels: Vec<u32>,
}

impl WindowReport {
    /// Constructs a skipped report when no display server is available.
    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            status: WindowStatus::SkippedNoDisplay {
                reason: reason.into(),
            },
            samples: Vec::new(),
            total_draw_wall_ns: 0,
            total_draw_cpu_ns: 0,
            total_present_wait_ns: 0,
            total_wall_ns: 0,
            changed_frames: 0,
            final_pixel_hash: 0,
            final_pixels: Vec::new(),
        }
    }
}

/// Combined report comparing offscreen drawing and window presentation for the same scene.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DualModeReport {
    /// Shared scene configuration.
    pub config: SceneConfig,
    /// Offscreen drawing results.
    pub offscreen: OffscreenReport,
    /// Window presentation results (or `SkippedNoDisplay`).
    pub window: WindowReport,
    /// `Some(true)` if both paths ran and produced identical final application pixels,
    /// `Some(false)` if they differed, or `None` if the window path was skipped.
    pub pixels_match: Option<bool>,
}

impl DualModeReport {
    /// Formats a human-readable summary with explicit CPU, wall-clock, and display-wait boundaries.
    pub fn format_report(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "scene: {}x{} frames={} theme={} font={} seed={}",
            self.config.width,
            self.config.height,
            self.config.frames,
            self.config.theme_id,
            self.config.font_id,
            self.config.input_seed
        );
        let _ = writeln!(
            out,
            "offscreen: draw_wall_ns={} draw_cpu_ns={} changed_frames={} final_hash={:#018x}",
            self.offscreen.total_draw_wall_ns,
            self.offscreen.total_draw_cpu_ns,
            self.offscreen.changed_frames,
            self.offscreen.final_pixel_hash
        );
        match &self.window.status {
            WindowStatus::Measured => {
                let _ = writeln!(
                    out,
                    "window: status=measured draw_wall_ns={} draw_cpu_ns={} present_wait_ns={} total_wall_ns={} changed_frames={} final_hash={:#018x}",
                    self.window.total_draw_wall_ns,
                    self.window.total_draw_cpu_ns,
                    self.window.total_present_wait_ns,
                    self.window.total_wall_ns,
                    self.window.changed_frames,
                    self.window.final_pixel_hash
                );
            }
            WindowStatus::SkippedNoDisplay { reason } => {
                let _ = writeln!(out, "window: status=unmeasured reason={reason}");
            }
        }
        let match_label = match self.pixels_match {
            Some(true) => "match",
            Some(false) => "mismatch",
            None => "unmeasured",
        };
        let _ = writeln!(out, "pixels_match: {match_label}");
        out
    }
}

/// Returns `true` if a display server environment appears to be available.
pub fn has_display_server() -> bool {
    #[cfg(unix)]
    {
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Computes a deterministic 64-bit FNV-1a hash of an `0x00RRGGBB` pixel slice.
pub fn hash_pixels(pixels: &[u32]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &px in pixels {
        for b in px.to_le_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

fn elapsed_ns(start: Instant) -> u64 {
    start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

/// Runs the pure offscreen drawing path on `config`.
pub fn run_offscreen<F>(config: SceneConfig, mut draw_frame: F) -> OffscreenReport
where
    F: FnMut(usize, &SceneConfig, &mut OsFramebuffer),
{
    let mut fb = OsFramebuffer::new(config.width, config.height);
    let mut samples = Vec::with_capacity(config.frames);
    let mut total_draw_wall_ns = 0u64;
    let total_draw_cpu_ns = 0u64;
    let mut changed_frames = 0usize;
    let mut prev_hash: Option<u64> = None;

    for frame_index in 0..config.frames {
        let frame_start = Instant::now();
        draw_frame(frame_index, &config, &mut fb);
        let draw_wall_ns = elapsed_ns(frame_start);
        let total_wall_ns = draw_wall_ns;
        let pixel_hash = hash_pixels(fb.pixels());
        let changed = prev_hash != Some(pixel_hash);
        if changed {
            changed_frames += 1;
        }
        prev_hash = Some(pixel_hash);
        total_draw_wall_ns = total_draw_wall_ns.saturating_add(draw_wall_ns);
        samples.push(FrameSample {
            frame_index,
            draw_wall_ns,
            draw_cpu_ns: 0,
            present_wait_ns: 0,
            total_wall_ns,
            pixel_hash,
            changed,
        });
    }

    let final_pixels = fb.pixels().to_vec();
    let final_pixel_hash = hash_pixels(&final_pixels);
    OffscreenReport {
        config,
        samples,
        total_draw_wall_ns,
        total_draw_cpu_ns,
        changed_frames,
        final_pixel_hash,
        final_pixels,
    }
}

/// Runs the window-presented path using the supplied presenter callback.
pub fn run_window_with_presenter<F, P>(
    config: SceneConfig,
    mut draw_frame: F,
    mut present_frame: P,
) -> WindowReport
where
    F: FnMut(usize, &SceneConfig, &mut OsFramebuffer),
    P: FnMut(&OsFramebuffer),
{
    let mut fb = OsFramebuffer::new(config.width, config.height);
    let mut samples = Vec::with_capacity(config.frames);
    let mut total_draw_wall_ns = 0u64;
    let total_draw_cpu_ns = 0u64;
    let mut total_present_wait_ns = 0u64;
    let mut total_wall_ns = 0u64;
    let mut changed_frames = 0usize;
    let mut prev_hash: Option<u64> = None;

    for frame_index in 0..config.frames {
        let frame_start = Instant::now();
        draw_frame(frame_index, &config, &mut fb);
        let draw_wall_ns = elapsed_ns(frame_start);

        let present_start = Instant::now();
        present_frame(&fb);
        let present_wait_ns = elapsed_ns(present_start);

        let frame_total_wall_ns = elapsed_ns(frame_start);
        let pixel_hash = hash_pixels(fb.pixels());
        let changed = prev_hash != Some(pixel_hash);
        if changed {
            changed_frames += 1;
        }
        prev_hash = Some(pixel_hash);
        total_draw_wall_ns = total_draw_wall_ns.saturating_add(draw_wall_ns);
        total_present_wait_ns = total_present_wait_ns.saturating_add(present_wait_ns);
        total_wall_ns = total_wall_ns.saturating_add(frame_total_wall_ns);
        samples.push(FrameSample {
            frame_index,
            draw_wall_ns,
            draw_cpu_ns: 0,
            present_wait_ns,
            total_wall_ns: frame_total_wall_ns,
            pixel_hash,
            changed,
        });
    }

    let final_pixels = fb.pixels().to_vec();
    let final_pixel_hash = hash_pixels(&final_pixels);
    WindowReport {
        status: WindowStatus::Measured,
        samples,
        total_draw_wall_ns,
        total_draw_cpu_ns,
        total_present_wait_ns,
        total_wall_ns,
        changed_frames,
        final_pixel_hash,
        final_pixels,
    }
}

/// Runs both offscreen and window paths for the same scene configuration.
///
/// Passing `presenter: None` marks the window path as [`WindowStatus::SkippedNoDisplay`].
pub fn run_dual_mode<F, P>(
    config: SceneConfig,
    mut draw_frame: F,
    presenter: Option<P>,
) -> DualModeReport
where
    F: FnMut(usize, &SceneConfig, &mut OsFramebuffer),
    P: FnMut(&OsFramebuffer),
{
    let offscreen = run_offscreen(config, &mut draw_frame);
    let window = match presenter {
        Some(present_frame) => run_window_with_presenter(config, draw_frame, present_frame),
        None => WindowReport::skipped("no display server available"),
    };
    let pixels_match = match window.status {
        WindowStatus::Measured => Some(offscreen.final_pixels == window.final_pixels),
        WindowStatus::SkippedNoDisplay { .. } => None,
    };
    DualModeReport {
        config,
        offscreen,
        window,
        pixels_match,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravomio_ui::IRect;
    use ravomio_ui::pixel::Xrgb8888;
    use ravomio_ui::render::DisplaySink;

    fn demo_scene(frame: usize, cfg: &SceneConfig, fb: &mut OsFramebuffer) {
        let color = if frame.is_multiple_of(2) {
            0x0011_2233u32.wrapping_add(cfg.theme_id)
        } else {
            0x00AA_BBCCu32.wrapping_add(cfg.font_id)
        };
        let count = (cfg.width * cfg.height) as usize;
        let pixels = vec![Xrgb8888(color); count];
        let _ = fb.flush(IRect::new(0, 0, cfg.width, cfg.height), &pixels);
    }

    #[test]
    fn dual_mode_matches_pixels_and_counts_changes() {
        let cfg = SceneConfig::new(16, 12, 4, 1, 2, 42);
        let mut presented = 0usize;
        let report = run_dual_mode(
            cfg,
            demo_scene,
            Some(|_fb: &OsFramebuffer| {
                presented += 1;
            }),
        );

        assert_eq!(presented, 4);
        assert_eq!(report.pixels_match, Some(true));
        assert_eq!(report.offscreen.changed_frames, 4);
        assert_eq!(report.window.changed_frames, 4);
        assert_eq!(
            report.offscreen.final_pixel_hash,
            report.window.final_pixel_hash
        );
        let text = report.format_report();
        assert!(text.contains("offscreen: draw_wall_ns="));
        assert!(text.contains("present_wait_ns="));
        assert!(text.contains("pixels_match: match"));
    }

    #[test]
    fn dual_mode_marks_window_unmeasured_without_display() {
        let cfg = SceneConfig::new(8, 8, 2, 0, 0, 7);
        let report: DualModeReport = run_dual_mode(cfg, demo_scene, None::<fn(&OsFramebuffer)>);

        assert!(matches!(
            report.window.status,
            WindowStatus::SkippedNoDisplay { .. }
        ));
        assert_eq!(report.pixels_match, None);
        let text = report.format_report();
        assert!(text.contains("window: status=unmeasured"));
        assert!(text.contains("pixels_match: unmeasured"));
    }
}
