//! Explicit golden-reference image approval and profile isolation.
//!
//! Normal test runs only compare against existing baselines and never overwrite them.
//! On missing or mismatched baselines, candidate (`.new.png`) and diff (`.diff.png`)
//! artifacts are written to the review directory for human inspection.
//! Baselines are partitioned by asset version, rendering backend, and pixel format
//! (machine-independent outputs share a single `portable` archive directory).
//! Overwriting baselines in CI is forbidden by default.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 4] = b"RVG1";
const HEADER_LEN: usize = 12;

/// Archive key isolating baselines by asset version, backend, and pixel format.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GoldenProfile {
    pub asset_version: String,
    pub backend: String,
    pub pixel_format: String,
    /// When `true`, machine-independent outputs share one `portable` baseline.
    pub machine_independent: bool,
}

impl GoldenProfile {
    /// Creates a backend-specific golden profile.
    pub fn new(
        asset_version: impl Into<String>,
        backend: impl Into<String>,
        pixel_format: impl Into<String>,
    ) -> Self {
        Self {
            asset_version: asset_version.into(),
            backend: backend.into(),
            pixel_format: pixel_format.into(),
            machine_independent: false,
        }
    }

    /// Creates a machine-independent profile shared across backends.
    pub fn portable(asset_version: impl Into<String>, pixel_format: impl Into<String>) -> Self {
        Self {
            asset_version: asset_version.into(),
            backend: "portable".to_string(),
            pixel_format: pixel_format.into(),
            machine_independent: true,
        }
    }

    /// Canonical relative archive directory for this profile.
    pub fn rel_dir(&self) -> PathBuf {
        let ver = sanitize_segment(&self.asset_version);
        let fmt = sanitize_segment(&self.pixel_format);
        if self.machine_independent {
            PathBuf::from(ver).join("portable").join(fmt)
        } else {
            let backend = sanitize_segment(&self.backend);
            PathBuf::from(ver).join(backend).join(fmt)
        }
    }

    /// Stable, path-independent key string for reporting and approval filters.
    pub fn key(&self) -> String {
        let ver = sanitize_segment(&self.asset_version);
        let fmt = sanitize_segment(&self.pixel_format);
        if self.machine_independent {
            format!("{ver}/portable/{fmt}")
        } else {
            let backend = sanitize_segment(&self.backend);
            format!("{ver}/{backend}/{fmt}")
        }
    }
}

/// Comparison mode controlling whether baselines may be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoldenMode {
    /// Read-only comparison (default). Never modifies existing baselines.
    Compare,
    /// Explicitly writes approved baselines. Refused in CI by default.
    Approve,
}

impl GoldenMode {
    /// Resolves mode from `RAVOMIO_UPDATE_GOLDENS` (`1` / `true` enables approve mode).
    pub fn from_env() -> Self {
        match std::env::var("RAVOMIO_UPDATE_GOLDENS") {
            Ok(v) if matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "YES") => Self::Approve,
            _ => Self::Compare,
        }
    }
}

/// Why a golden check requires approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingReason {
    Missing,
    DimensionMismatch {
        expected: (u32, u32),
        actual: (u32, u32),
    },
    PixelMismatch {
        diff_pixels: usize,
        total_pixels: usize,
    },
}

/// Single baseline item awaiting explicit human approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEntry {
    pub id: String,
    pub profile_key: String,
    pub name: String,
    pub reason: PendingReason,
    pub golden_path: PathBuf,
    pub actual_png: PathBuf,
    pub diff_png: Option<PathBuf>,
}

/// Outcome of a successful [`GoldenStore::check`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    Matched { path: PathBuf },
    Approved { path: PathBuf },
}

/// Errors returned by [`GoldenStore`].
#[derive(Debug)]
pub enum GoldenError {
    MissingBaseline {
        id: String,
        golden_path: PathBuf,
        actual_png: PathBuf,
    },
    Mismatch {
        id: String,
        reason: PendingReason,
        golden_path: PathBuf,
        actual_png: PathBuf,
        diff_png: Option<PathBuf>,
    },
    CiOverwriteForbidden {
        id: String,
    },
    InvalidDimensions {
        width: u32,
        height: u32,
        len: usize,
    },
    CorruptBaseline {
        path: PathBuf,
        detail: String,
    },
    Io(io::Error),
}

impl fmt::Display for GoldenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingBaseline {
                id,
                golden_path,
                actual_png,
            } => write!(
                f,
                "golden missing for `{id}` (expected {}, wrote candidate {})",
                golden_path.display(),
                actual_png.display()
            ),
            Self::Mismatch {
                id,
                reason,
                golden_path,
                actual_png,
                diff_png,
            } => match diff_png {
                Some(dp) => write!(
                    f,
                    "golden mismatch for `{id}` ({reason:?}): baseline={}, candidate={}, diff={}",
                    golden_path.display(),
                    actual_png.display(),
                    dp.display()
                ),
                None => write!(
                    f,
                    "golden mismatch for `{id}` ({reason:?}): baseline={}, candidate={}",
                    golden_path.display(),
                    actual_png.display()
                ),
            },
            Self::CiOverwriteForbidden { id } => write!(
                f,
                "refusing to overwrite golden `{id}` in CI environment"
            ),
            Self::InvalidDimensions { width, height, len } => write!(
                f,
                "invalid image buffer: {width}x{height} requires {} pixels, got {len}",
                (*width as usize).saturating_mul(*height as usize)
            ),
            Self::CorruptBaseline { path, detail } => {
                write!(f, "corrupt golden baseline {}: {detail}", path.display())
            }
            Self::Io(err) => write!(f, "golden I/O error: {err}"),
        }
    }
}

impl std::error::Error for GoldenError {}

impl From<io::Error> for GoldenError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Manages golden baselines, review artifacts, CI guards, and pending approvals.
pub struct GoldenStore {
    baseline_root: PathBuf,
    review_root: PathBuf,
    mode: GoldenMode,
    in_ci: bool,
    approve_filter: Option<BTreeSet<String>>,
    pending: Vec<PendingEntry>,
}

impl GoldenStore {
    /// Creates a new store with explicit baseline and review directories.
    pub fn new(
        baseline_root: impl Into<PathBuf>,
        review_root: impl Into<PathBuf>,
        mode: GoldenMode,
    ) -> Self {
        Self {
            baseline_root: baseline_root.into(),
            review_root: review_root.into(),
            mode,
            in_ci: is_ci_env(),
            approve_filter: None,
            pending: Vec::new(),
        }
    }

    /// Overrides CI detection (useful for tests).
    pub fn with_ci(mut self, in_ci: bool) -> Self {
        self.in_ci = in_ci;
        self
    }

    /// Restricts approve mode to the specified item IDs (`"<profile_key>/<name>"`).
    pub fn with_approve_filter<I, S>(mut self, ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.approve_filter = Some(ids.into_iter().map(Into::into).collect());
        self
    }

    /// Computes the canonical item ID (`"<profile_key>/<name>"`).
    pub fn item_id(profile: &GoldenProfile, name: &str) -> String {
        format!("{}/{}", profile.key(), sanitize_segment(name))
    }

    /// Returns the baseline file path for `(profile, name)`.
    pub fn baseline_path(&self, profile: &GoldenProfile, name: &str) -> PathBuf {
        self.baseline_root
            .join(profile.rel_dir())
            .join(format!("{}.rvg", sanitize_segment(name)))
    }

    /// Checks `pixels` (`width × height` `0x00RRGGBB`) against the golden baseline.
    ///
    /// In [`GoldenMode::Compare`], never modifies the baseline. Missing or mismatched
    /// images record a [`PendingEntry`] and write `.new.png` (and `.diff.png` on pixel
    /// mismatch) into `review_root`.
    pub fn check(
        &mut self,
        profile: &GoldenProfile,
        name: &str,
        width: u32,
        height: u32,
        pixels: &[u32],
    ) -> Result<CheckOutcome, GoldenError> {
        validate_buffer(width, height, pixels)?;

        let id = Self::item_id(profile, name);
        let golden_path = self.baseline_path(profile, name);
        let can_approve = self.mode == GoldenMode::Approve
            && self
                .approve_filter
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&id));

        if !golden_path.exists() {
            if can_approve {
                self.write_baseline(&id, &golden_path, width, height, pixels)?;
                return Ok(CheckOutcome::Approved { path: golden_path });
            }
            let actual_png = self.write_review_png(profile, name, "new", width, height, pixels)?;
            self.pending.push(PendingEntry {
                id: id.clone(),
                profile_key: profile.key(),
                name: sanitize_segment(name),
                reason: PendingReason::Missing,
                golden_path: golden_path.clone(),
                actual_png: actual_png.clone(),
                diff_png: None,
            });
            return Err(GoldenError::MissingBaseline {
                id,
                golden_path,
                actual_png,
            });
        }

        let (exp_w, exp_h, exp_pixels) = read_rvg(&golden_path)?;
        if (exp_w, exp_h) != (width, height) {
            if can_approve {
                self.write_baseline(&id, &golden_path, width, height, pixels)?;
                return Ok(CheckOutcome::Approved { path: golden_path });
            }
            let reason = PendingReason::DimensionMismatch {
                expected: (exp_w, exp_h),
                actual: (width, height),
            };
            let actual_png = self.write_review_png(profile, name, "new", width, height, pixels)?;
            self.pending.push(PendingEntry {
                id: id.clone(),
                profile_key: profile.key(),
                name: sanitize_segment(name),
                reason: reason.clone(),
                golden_path: golden_path.clone(),
                actual_png: actual_png.clone(),
                diff_png: None,
            });
            return Err(GoldenError::Mismatch {
                id,
                reason,
                golden_path,
                actual_png,
                diff_png: None,
            });
        }

        let mut diff_pixels = 0usize;
        let mut diff_buf = vec![0u32; pixels.len()];
        for (i, (&exp, &act)) in exp_pixels.iter().zip(pixels.iter()).enumerate() {
            if (exp & 0x00FF_FFFF) != (act & 0x00FF_FFFF) {
                diff_pixels += 1;
                diff_buf[i] = 0x00FF_2A6D;
            } else {
                // Dimmed grayscale reference pixel so mismatches stand out clearly.
                let r = (exp >> 16) & 0xFF;
                let g = (exp >> 8) & 0xFF;
                let b = exp & 0xFF;
                let luma = (r * 3 + g * 6 + b) / 20;
                diff_buf[i] = (luma << 16) | (luma << 8) | luma;
            }
        }

        if diff_pixels == 0 {
            return Ok(CheckOutcome::Matched { path: golden_path });
        }

        if can_approve {
            self.write_baseline(&id, &golden_path, width, height, pixels)?;
            return Ok(CheckOutcome::Approved { path: golden_path });
        }

        let reason = PendingReason::PixelMismatch {
            diff_pixels,
            total_pixels: pixels.len(),
        };
        let actual_png = self.write_review_png(profile, name, "new", width, height, pixels)?;
        let diff_png = self.write_review_png(profile, name, "diff", width, height, &diff_buf)?;
        self.pending.push(PendingEntry {
            id: id.clone(),
            profile_key: profile.key(),
            name: sanitize_segment(name),
            reason: reason.clone(),
            golden_path: golden_path.clone(),
            actual_png: actual_png.clone(),
            diff_png: Some(diff_png.clone()),
        });
        Err(GoldenError::Mismatch {
            id,
            reason,
            golden_path,
            actual_png,
            diff_png: Some(diff_png),
        })
    }

    /// Pending baseline entries recorded during this session.
    pub fn pending(&self) -> &[PendingEntry] {
        &self.pending
    }

    /// Formats a human-readable pending approval manifest.
    pub fn format_pending_report(&self) -> String {
        if self.pending.is_empty() {
            return "No pending golden approvals.".to_string();
        }
        let mut out = format!("Pending golden approvals ({}):\n", self.pending.len());
        for entry in &self.pending {
            out.push_str(&format!("- {} [{:?}]\n", entry.id, entry.reason));
            out.push_str(&format!("  baseline:  {}\n", entry.golden_path.display()));
            out.push_str(&format!("  candidate: {}\n", entry.actual_png.display()));
            if let Some(dp) = &entry.diff_png {
                out.push_str(&format!("  diff:      {}\n", dp.display()));
            }
        }
        out
    }

    fn write_baseline(
        &self,
        id: &str,
        golden_path: &Path,
        width: u32,
        height: u32,
        pixels: &[u32],
    ) -> Result<(), GoldenError> {
        if self.in_ci {
            return Err(GoldenError::CiOverwriteForbidden { id: id.to_string() });
        }
        if let Some(parent) = golden_path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_rvg(golden_path, width, height, pixels)?;
        Ok(())
    }

    fn write_review_png(
        &self,
        profile: &GoldenProfile,
        name: &str,
        suffix: &str,
        width: u32,
        height: u32,
        pixels: &[u32],
    ) -> Result<PathBuf, GoldenError> {
        let dir = self.review_root.join(profile.rel_dir());
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.{suffix}.png", sanitize_segment(name)));
        crate::write_png_xrgb(&path, width, height, pixels)?;
        Ok(path)
    }
}

fn is_ci_env() -> bool {
    match std::env::var("CI") {
        Ok(v) => !v.is_empty() && !matches!(v.as_str(), "0" | "false" | "FALSE"),
        Err(_) => false,
    }
}

fn sanitize_segment(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() || s == "." || s == ".." {
        "default".to_string()
    } else {
        s
    }
}

fn validate_buffer(width: u32, height: u32, pixels: &[u32]) -> Result<(), GoldenError> {
    let expected = (width as usize).saturating_mul(height as usize);
    if width == 0 || height == 0 || expected != pixels.len() {
        return Err(GoldenError::InvalidDimensions {
            width,
            height,
            len: pixels.len(),
        });
    }
    Ok(())
}

fn write_rvg(path: &Path, width: u32, height: u32, pixels: &[u32]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(HEADER_LEN + pixels.len() * 4);
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&width.to_le_bytes());
    buf.extend_from_slice(&height.to_le_bytes());
    for &p in pixels {
        buf.extend_from_slice(&(p & 0x00FF_FFFF).to_le_bytes());
    }
    fs::write(path, buf)
}

fn read_rvg(path: &Path) -> Result<(u32, u32, Vec<u32>), GoldenError> {
    let bytes = fs::read(path)?;
    if bytes.len() < HEADER_LEN || &bytes[0..4] != MAGIC {
        return Err(GoldenError::CorruptBaseline {
            path: path.to_path_buf(),
            detail: "bad magic or truncated header".to_string(),
        });
    }
    let width = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let height = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let count = (width as usize).saturating_mul(height as usize);
    let expected_len = HEADER_LEN + count * 4;
    if bytes.len() != expected_len {
        return Err(GoldenError::CorruptBaseline {
            path: path.to_path_buf(),
            detail: format!("expected {expected_len} bytes, found {}", bytes.len()),
        });
    }
    let mut pixels = Vec::with_capacity(count);
    for &chunk in bytes[HEADER_LEN..].as_chunks::<4>().0 {
        pixels.push(u32::from_le_bytes(chunk));
    }
    Ok((width, height, pixels))
}
