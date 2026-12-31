//! Host-side declarative UI hot-reload watcher, validator, and multi-tier frame renderer.
//!
//! Keeps all filesystem watching and host-side configuration parsing inside `ravomio-host`,
//! while rendering the exact same `#![no_std]` [`UiSpec`] into [`OsFramebuffer`] across
//! 1-bit OLED (`128×64`), RGB565 SPI TFT (`284×240`), and XRGB8888 desktop (`480×320`) targets.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ravomio_ui::declarative::{RenderSummary, ScreenTier, SpecError, UiSpec};
use ravomio_ui::pixel::{Color, Rgb565, Xrgb8888};
use ravomio_ui::render::{FrameStats, render_mono_pages, render_strips};
use ravomio_ui::{DamageList, IRect};

use crate::OsFramebuffer;

/// Target panel profile for host-side declarative hot-reload rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRenderTier {
    /// 128×64 1-bit monochrome OLED (`MonoPageSink`, 128-byte page buffer).
    Oled128x64Mono,
    /// 284×240 16-bit RGB565 SPI TFT (`DisplaySink<Rgb565>`, 4-line strip buffer).
    Tft284x240Rgb565,
    /// 480×320 32-bit XRGB8888 desktop/MPU (`DisplaySink<Xrgb8888>`, 4-line strip buffer).
    Desktop480x320Xrgb8888,
}

impl HostRenderTier {
    /// Physical pixel dimensions `(width, height)` for this tier.
    #[inline]
    pub const fn dimensions(self) -> (i32, i32) {
        match self {
            Self::Oled128x64Mono => (128, 64),
            Self::Tft284x240Rgb565 => (284, 240),
            Self::Desktop480x320Xrgb8888 => (480, 320),
        }
    }
}

/// Comparable frame result produced by a hot-reload render pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotReloadFrame {
    pub spec_hash: u64,
    pub frame_hash: u64,
    pub stats: FrameStats,
    pub summary: RenderSummary,
    pub width: i32,
    pub height: i32,
}

/// Error returned by [`DeclarativeHotReload`].
#[derive(Debug)]
pub enum HotReloadError {
    Io(io::Error),
    Spec(SpecError),
    NoActiveSpec,
}

impl fmt::Display for HotReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "hot-reload I/O error: {e}"),
            Self::Spec(SpecError::Parse { line, kind }) => {
                write!(f, "line {line}: declarative parse error: {kind:?}")
            }
            Self::Spec(e) => write!(f, "declarative spec error: {e:?}"),
            Self::NoActiveSpec => write!(f, "no active validated UiSpec loaded"),
        }
    }
}

impl std::error::Error for HotReloadError {}

impl From<io::Error> for HotReloadError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<SpecError> for HotReloadError {
    fn from(e: SpecError) -> Self {
        Self::Spec(e)
    }
}

/// Watches a declarative UI DSL file, validates edits, and preserves the last-known-good
/// [`UiSpec`] and compatible focus state on parse/validation/I/O errors.
pub struct DeclarativeHotReload {
    path: PathBuf,
    last_mtime: Option<SystemTime>,
    last_raw_hash: Option<u64>,
    active_spec: Option<UiSpec>,
    focused_id: Option<String>,
    last_error: Option<String>,
}

impl DeclarativeHotReload {
    /// Creates a hot-reload watcher for `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            last_mtime: None,
            last_raw_hash: None,
            active_spec: None,
            focused_id: None,
            last_error: None,
        }
    }

    /// Watched file path.
    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Currently active validated [`UiSpec`], if any.
    #[inline]
    pub fn spec(&self) -> Option<&UiSpec> {
        self.active_spec.as_ref()
    }

    /// Hash of the last loaded valid raw DSL source.
    #[inline]
    pub fn spec_hash(&self) -> Option<u64> {
        self.last_raw_hash
    }

    /// Currently focused node ID, preserved across compatible reloads.
    #[inline]
    pub fn focused_id(&self) -> Option<&str> {
        self.focused_id.as_deref()
    }

    /// Updates the focused node ID. Returns `false` if `Some(id)` does not exist in the active spec.
    pub fn set_focused_id(&mut self, id: Option<&str>) -> bool {
        match id {
            None => {
                self.focused_id = None;
                true
            }
            Some(target) => {
                if self
                    .active_spec
                    .as_ref()
                    .is_some_and(|spec| spec.find_index(target).is_some())
                {
                    self.focused_id = Some(target.to_owned());
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Diagnostic message from the most recent failed reload attempt, if any.
    #[inline]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Polls the watched file for changes, parsing and validating any new content.
    ///
    /// Returns `Ok(true)` if a new valid spec was loaded, `Ok(false)` if unchanged.
    /// On I/O, parse, or validation errors, the previous valid `active_spec`, `last_mtime`,
    /// `last_raw_hash`, and `focused_id` are preserved, and `last_error` is updated.
    pub fn poll_reload(&mut self) -> Result<bool, HotReloadError> {
        let meta = match fs::metadata(&self.path) {
            Ok(m) => m,
            Err(e) => {
                let err = HotReloadError::Io(e);
                self.last_error = Some(format!("{}: {err}", self.path.display()));
                return Err(err);
            }
        };
        let mtime = meta.modified().ok();
        let text = match fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) => {
                let err = HotReloadError::Io(e);
                self.last_error = Some(format!("{}: {err}", self.path.display()));
                return Err(err);
            }
        };
        let raw_hash = fnv1a64(text.as_bytes());

        if self.last_mtime == mtime && self.last_raw_hash == Some(raw_hash) {
            return Ok(false);
        }

        let parsed = match UiSpec::parse_dsl(&text) {
            Ok(spec) => spec,
            Err(e) => {
                let err = HotReloadError::Spec(e);
                self.last_error = Some(format!("{}: {err}", self.path.display()));
                return Err(err);
            }
        };

        // Commit candidate only after parse and validation succeed.
        self.last_mtime = mtime;
        self.last_raw_hash = Some(raw_hash);
        if let Some(id) = self.focused_id.as_deref()
            && parsed.find_index(id).is_none()
        {
            self.focused_id = None;
        }
        self.active_spec = Some(parsed);
        self.last_error = None;
        Ok(true)
    }

    /// Renders the active [`UiSpec`] into `fb` for `tier` and returns a comparable [`HotReloadFrame`].
    pub fn render_frame(
        &self,
        fb: &mut OsFramebuffer,
        tier: HostRenderTier,
    ) -> Result<HotReloadFrame, HotReloadError> {
        let spec = self.active_spec.as_ref().ok_or(HotReloadError::NoActiveSpec)?;
        let (w, h) = tier.dimensions();
        fb.resize_panel(w, h);
        fb.clear_dirty_overlay();

        let screen = IRect::new(0, 0, w, h);
        let mut damage = DamageList::<8>::with_bounds(screen);
        damage.push(screen);

        let mut summary = RenderSummary::default();
        let stats = match tier {
            HostRenderTier::Oled128x64Mono => {
                let mut page_buf = [0u8; 128];
                render_mono_pages(&damage, 64, Color::BLACK, &mut page_buf, fb, |c| {
                    summary = spec.render(c, screen).unwrap_or_default();
                })
                .map_err(|_| io::Error::other("mono render failed"))?
            }
            HostRenderTier::Tft284x240Rgb565 => {
                let theme = spec.theme.resolve(
                    ScreenTier::from_rect(screen),
                    spec.accent_override,
                    spec.bar_fg_override,
                );
                let mut strip_buf = [Rgb565::BLACK; 284 * 4];
                render_strips(&damage, theme.bg, &mut strip_buf, fb, |c| {
                    summary = spec.render(c, screen).unwrap_or_default();
                })
                .map_err(|_| io::Error::other("rgb565 render failed"))?
            }
            HostRenderTier::Desktop480x320Xrgb8888 => {
                let theme = spec.theme.resolve(
                    ScreenTier::from_rect(screen),
                    spec.accent_override,
                    spec.bar_fg_override,
                );
                let mut strip_buf = [Xrgb8888::BLACK; 480 * 4];
                render_strips(&damage, theme.bg, &mut strip_buf, fb, |c| {
                    summary = spec.render(c, screen).unwrap_or_default();
                })
                .map_err(|_| io::Error::other("xrgb8888 render failed"))?
            }
        };

        let frame_hash = hash_u32_slice(fb.pixels());
        Ok(HotReloadFrame {
            spec_hash: self.last_raw_hash.unwrap_or(0),
            frame_hash,
            stats,
            summary,
            width: w,
            height: h,
        })
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn hash_u32_slice(pixels: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &px in pixels {
        for b in px.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}
