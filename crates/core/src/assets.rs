use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path},
};

/// Default shared asset manifest filename at the project root.
pub const MANIFEST_FILE: &str = "mio-assets.toml";

/// Current schema version for `mio-assets.toml`.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Offline-generated asset category tracked in `mio-assets.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AssetKind {
    Font,
    Icon,
    UiDesc,
}

/// Single asset record shared by desktop preview and firmware builds.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssetEntry {
    pub id: String,
    pub kind: AssetKind,
    /// Project-relative POSIX path to the source input file.
    pub input: String,
    /// Project-relative POSIX path to the generated output artifact.
    pub output: String,
    /// Deterministic generation parameters (sorted by key).
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    /// Output binary/data format version.
    pub format_version: u32,
    /// Content digest of `input` (independent of mtime and absolute path).
    pub input_digest: String,
    /// Content digest of `output` (independent of mtime and absolute path).
    pub output_digest: String,
}

/// Shared asset manifest used before both `mio preview` and `mio build`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssetManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub assets: Vec<AssetEntry>,
}

const fn default_schema_version() -> u32 {
    MANIFEST_SCHEMA_VERSION
}

/// Reason why a tracked asset needs regeneration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetIssueKind {
    InvalidPath,
    MissingInput,
    InputChanged,
    MissingOutput,
    OutputChanged,
}

/// Actionable mismatch reported for a single asset entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetIssue {
    pub id: String,
    pub kind: AssetKind,
    pub output: String,
    pub reason: AssetIssueKind,
    pub detail: String,
}

/// Result of checking a project directory against an [`AssetManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetCheckReport {
    pub checked: usize,
    pub stale: Vec<AssetIssue>,
}

impl AssetCheckReport {
    pub fn is_ok(&self) -> bool {
        self.stale.is_empty()
    }

    pub fn format_summary(&self) -> String {
        let mut lines = Vec::with_capacity(self.stale.len() + 1);
        lines.push(format!(
            "资源清单检查未通过（已检查 {} 项，需更新 {} 项）：",
            self.checked,
            self.stale.len()
        ));
        for issue in &self.stale {
            lines.push(format!(
                "  - [{}] {} -> {} ({:?}): {}",
                issue.id,
                match issue.kind {
                    AssetKind::Font => "font",
                    AssetKind::Icon => "icon",
                    AssetKind::UiDesc => "ui-desc",
                },
                issue.output,
                issue.reason,
                issue.detail
            ));
        }
        lines.join("\n")
    }
}

/// Computes a deterministic content digest independent of mtime and file path.
pub fn content_digest(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("fnv1a64:{hash:016x}")
}

fn is_safe_relative_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let p = Path::new(path);
    !p.is_absolute()
        && p.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

impl AssetManifest {
    pub fn from_toml_str(text: &str) -> Result<Self> {
        let manifest: Self = toml::from_str(text).context("Invalid mio-assets.toml")?;
        ensure!(
            manifest.schema_version == MANIFEST_SCHEMA_VERSION,
            "Unsupported mio-assets.toml schema_version {} (expected {MANIFEST_SCHEMA_VERSION})",
            manifest.schema_version
        );
        Ok(manifest)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("Failed to read asset manifest {}", path.display()))?;
        Self::from_toml_str(&text)
    }

    /// Checks every entry in this manifest against files under `root`.
    /// Only file contents are hashed; mtime and absolute root path are ignored.
    pub fn check(&self, root: &Path) -> AssetCheckReport {
        let mut stale = Vec::new();
        for entry in &self.assets {
            if !is_safe_relative_path(&entry.input) || !is_safe_relative_path(&entry.output) {
                stale.push(AssetIssue {
                    id: entry.id.clone(),
                    kind: entry.kind,
                    output: entry.output.clone(),
                    reason: AssetIssueKind::InvalidPath,
                    detail: "input 和 output 必须是项目内相对路径".into(),
                });
                continue;
            }

            let input_path = root.join(&entry.input);
            match fs::read(&input_path) {
                Ok(bytes) => {
                    let actual = content_digest(&bytes);
                    if actual != entry.input_digest {
                        stale.push(AssetIssue {
                            id: entry.id.clone(),
                            kind: entry.kind,
                            output: entry.output.clone(),
                            reason: AssetIssueKind::InputChanged,
                            detail: format!(
                                "输入摘要变化（期望 {}，实际 {}）",
                                entry.input_digest, actual
                            ),
                        });
                    }
                }
                Err(err) => {
                    stale.push(AssetIssue {
                        id: entry.id.clone(),
                        kind: entry.kind,
                        output: entry.output.clone(),
                        reason: AssetIssueKind::MissingInput,
                        detail: format!("无法读取输入 {}：{err}", entry.input),
                    });
                }
            }

            let output_path = root.join(&entry.output);
            match fs::read(&output_path) {
                Ok(bytes) => {
                    let actual = content_digest(&bytes);
                    if actual != entry.output_digest {
                        stale.push(AssetIssue {
                            id: entry.id.clone(),
                            kind: entry.kind,
                            output: entry.output.clone(),
                            reason: AssetIssueKind::OutputChanged,
                            detail: format!(
                                "产物摘要变化（期望 {}，实际 {}）",
                                entry.output_digest, actual
                            ),
                        });
                    }
                }
                Err(err) => {
                    stale.push(AssetIssue {
                        id: entry.id.clone(),
                        kind: entry.kind,
                        output: entry.output.clone(),
                        reason: AssetIssueKind::MissingOutput,
                        detail: format!("无法读取产物 {}：{err}", entry.output),
                    });
                }
            }
        }

        AssetCheckReport {
            checked: self.assets.len(),
            stale,
        }
    }
}

/// Checks `<root>/mio-assets.toml` if present.
/// Returns `Ok(None)` when no manifest exists so existing projects keep default behavior.
pub fn check_project_assets(root: &Path) -> Result<Option<AssetCheckReport>> {
    let path = root.join(MANIFEST_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let manifest = AssetManifest::load(&path)?;
    Ok(Some(manifest.check(root)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_sample_project(root: &Path) -> AssetManifest {
        fs::create_dir_all(root.join("assets/src")).unwrap();
        fs::create_dir_all(root.join("assets/gen")).unwrap();

        let font_in = b"font-source-v1";
        let font_out = b"font-blob-v1";
        let icon_in = b"<svg>icon</svg>";
        let icon_out = b"icon-blob-v1";
        let ui_in = b"screen: home";
        let ui_out = b"ui-desc-v1";

        fs::write(root.join("assets/src/font.ttf"), font_in).unwrap();
        fs::write(root.join("assets/gen/font.bin"), font_out).unwrap();
        fs::write(root.join("assets/src/icon.svg"), icon_in).unwrap();
        fs::write(root.join("assets/gen/icon.bin"), icon_out).unwrap();
        fs::write(root.join("assets/src/home.ui"), ui_in).unwrap();
        fs::write(root.join("assets/gen/home.bin"), ui_out).unwrap();

        let manifest = AssetManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            assets: vec![
                AssetEntry {
                    id: "ui-font-16".into(),
                    kind: AssetKind::Font,
                    input: "assets/src/font.ttf".into(),
                    output: "assets/gen/font.bin".into(),
                    params: BTreeMap::from([("px".into(), "16".into())]),
                    format_version: 1,
                    input_digest: content_digest(font_in),
                    output_digest: content_digest(font_out),
                },
                AssetEntry {
                    id: "wifi-icon".into(),
                    kind: AssetKind::Icon,
                    input: "assets/src/icon.svg".into(),
                    output: "assets/gen/icon.bin".into(),
                    params: BTreeMap::from([("size".into(), "24".into())]),
                    format_version: 1,
                    input_digest: content_digest(icon_in),
                    output_digest: content_digest(icon_out),
                },
                AssetEntry {
                    id: "home-view".into(),
                    kind: AssetKind::UiDesc,
                    input: "assets/src/home.ui".into(),
                    output: "assets/gen/home.bin".into(),
                    params: BTreeMap::new(),
                    format_version: 1,
                    input_digest: content_digest(ui_in),
                    output_digest: content_digest(ui_out),
                },
            ],
        };
        let toml = toml::to_string(&manifest).unwrap();
        fs::write(root.join(MANIFEST_FILE), toml).unwrap();
        manifest
    }

    #[test]
    fn missing_manifest_preserves_default_behavior() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check_project_assets(dir.path()).unwrap().is_none());
    }

    #[test]
    fn single_input_change_pinpoints_only_affected_output() {
        let dir = tempfile::tempdir().unwrap();
        write_sample_project(dir.path());

        let clean = check_project_assets(dir.path()).unwrap().unwrap();
        assert!(clean.is_ok());
        assert_eq!(clean.checked, 3);

        // Modify only the icon input.
        fs::write(dir.path().join("assets/src/icon.svg"), b"<svg>icon-v2</svg>").unwrap();
        let report = check_project_assets(dir.path()).unwrap().unwrap();
        assert!(!report.is_ok());
        assert_eq!(report.stale.len(), 1);
        assert_eq!(report.stale[0].id, "wifi-icon");
        assert_eq!(report.stale[0].output, "assets/gen/icon.bin");
        assert_eq!(report.stale[0].reason, AssetIssueKind::InputChanged);
    }

    #[test]
    fn mtime_change_only_does_not_trigger_and_relocation_is_stable() {
        let dir1 = tempfile::tempdir().unwrap();
        write_sample_project(dir1.path());

        // Rewrite identical bytes (updates mtime) to simulate touch.
        fs::write(dir1.path().join("assets/src/font.ttf"), b"font-source-v1").unwrap();
        let after_touch = check_project_assets(dir1.path()).unwrap().unwrap();
        assert!(after_touch.is_ok());

        // Relocate project directory to a completely different path.
        let dir2 = tempfile::tempdir().unwrap();
        let relocated = dir2.path().join("moved-project");
        fs::create_dir_all(&relocated).unwrap();
        fs::rename(dir1.path().join("assets"), relocated.join("assets")).unwrap();
        fs::rename(
            dir1.path().join(MANIFEST_FILE),
            relocated.join(MANIFEST_FILE),
        )
        .unwrap();

        let after_move = check_project_assets(&relocated).unwrap().unwrap();
        assert!(after_move.is_ok());
        assert_eq!(after_move.checked, 3);
    }
}
