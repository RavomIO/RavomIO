//! Static dependency and source checks verifying that default MCU templates
//! do not accidentally pull in `std` or a heap allocator.
//!
//! Host preview builds (`preview/`) are explicitly exempt so desktop
//! simulation is never flagged as a false positive.

use anyhow::{Context, Result};
use std::{fmt, fs, path::Path};

/// Layer where an allocation or `std` requirement originates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationLayer {
    /// Core framework crates (`ravomio-ui`, `ravomio-hal`): `no_std`, no allocator.
    Framework,
    /// Optional asset/font/image decoder dependencies or features.
    OptionalDecoder,
    /// Application code or direct dependencies in the project manifest.
    Application,
}

impl fmt::Display for AllocationLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Framework => write!(f, "framework"),
            Self::OptionalDecoder => write!(f, "optional-decoder"),
            Self::Application => write!(f, "application"),
        }
    }
}

/// Target kind controlling whether `no_std` / no-allocator rules apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckTargetKind {
    /// Bare-metal MCU build target (enforces no unexpected `std` or allocator).
    Embedded,
    /// Desktop host preview / simulator target (`std` and allocator allowed).
    HostPreview,
}

/// A single finding reported by [`check_project`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub layer: AllocationLayer,
    pub path: String,
    pub detail: String,
}

/// Aggregated result of checking a generated project directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateCheckReport {
    pub target: CheckTargetKind,
    pub findings: Vec<Finding>,
}

impl TemplateCheckReport {
    /// Returns `true` when no unexpected `std` or allocator usage was found.
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    /// Formats a human-readable summary separating framework, optional decoder,
    /// and application allocation requirements.
    pub fn format_report(&self) -> String {
        if self.is_clean() {
            return match self.target {
                CheckTargetKind::Embedded => {
                    "template-check (embedded): clean — no unexpected std or allocator dependencies".into()
                }
                CheckTargetKind::HostPreview => {
                    "template-check (host-preview): skipped — std and allocator are allowed on host".into()
                }
            };
        }
        let mut out = format!(
            "template-check ({:?}): {} finding(s)\n",
            self.target,
            self.findings.len()
        );
        for f in &self.findings {
            out.push_str(&format!("  [{}] {}: {}\n", f.layer, f.path, f.detail));
        }
        out
    }
}

const ALLOCATOR_CRATES: &[&str] = &[
    "esp-alloc",
    "embedded-alloc",
    "alloc-cortex-m",
    "talc",
    "linked_list_allocator",
];

const DECODER_CRATES: &[&str] = &[
    "image",
    "png",
    "jpeg",
    "zune-jpeg",
    "rusttype",
    "ab_glyph",
];

const FRAMEWORK_CRATES: &[&str] = &["ravomio-ui", "ravomio-hal"];

/// Checks a generated project at `project_dir` for unexpected `std` or allocator usage.
pub fn check_project(project_dir: &Path, target: CheckTargetKind) -> Result<TemplateCheckReport> {
    if target == CheckTargetKind::HostPreview {
        return Ok(TemplateCheckReport {
            target,
            findings: Vec::new(),
        });
    }

    let mut findings = Vec::new();
    let manifest_path = project_dir.join("Cargo.toml");
    let manifest_text = fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    check_manifest(&manifest_text, &mut findings);

    let src_dir = project_dir.join("src");
    if src_dir.is_dir() {
        check_src_dir(&src_dir, &mut findings)?;
    }

    Ok(TemplateCheckReport { target, findings })
}

fn check_manifest(manifest_text: &str, findings: &mut Vec<Finding>) {
    let Ok(doc) = toml::from_str::<toml::Table>(manifest_text) else {
        findings.push(Finding {
            layer: AllocationLayer::Application,
            path: "Cargo.toml".into(),
            detail: "failed to parse Cargo.toml".into(),
        });
        return;
    };

    let Some(deps) = doc.get("dependencies").and_then(|v| v.as_table()) else {
        return;
    };

    for (name, spec) in deps {
        let dep_path = format!("Cargo.toml -> dependencies.{name}");
        let layer = if FRAMEWORK_CRATES.contains(&name.as_str()) {
            AllocationLayer::Framework
        } else if DECODER_CRATES.contains(&name.as_str()) {
            AllocationLayer::OptionalDecoder
        } else {
            AllocationLayer::Application
        };

        if ALLOCATOR_CRATES.contains(&name.as_str()) {
            findings.push(Finding {
                layer: AllocationLayer::Application,
                path: dep_path.clone(),
                detail: format!("allocator crate `{name}` enabled in embedded dependencies"),
            });
        }

        if DECODER_CRATES.contains(&name.as_str()) {
            findings.push(Finding {
                layer: AllocationLayer::OptionalDecoder,
                path: dep_path.clone(),
                detail: format!("optional decoder crate `{name}` may require alloc/std"),
            });
        }

        if let Some(features) = spec
            .as_table()
            .and_then(|t| t.get("features"))
            .and_then(|f| f.as_array())
        {
            for feat in features.iter().filter_map(|v| v.as_str()) {
                if feat == "alloc" || feat == "std" {
                    findings.push(Finding {
                        layer,
                        path: format!("{dep_path} -> features[{feat}]"),
                        detail: format!("feature `{feat}` enabled on `{name}`"),
                    });
                }
            }
        }
    }
}

fn check_src_dir(src_dir: &Path, findings: &mut Vec<Finding>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(src_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    entries.sort();

    for path in entries {
        let text = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let rel = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown.rs");
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            let code_part = trimmed.split("//").next().unwrap_or("");
            if code_part.contains("#[global_allocator]") {
                findings.push(Finding {
                    layer: AllocationLayer::Application,
                    path: format!("src/{rel}:{}", idx + 1),
                    detail: "found `#[global_allocator]` in embedded source".into(),
                });
            }
            if code_part.contains("extern crate alloc") {
                findings.push(Finding {
                    layer: AllocationLayer::Application,
                    path: format!("src/{rel}:{}", idx + 1),
                    detail: "found `extern crate alloc` in embedded source".into(),
                });
            }
            if code_part.contains("use std::") || code_part.contains("std::") {
                findings.push(Finding {
                    layer: AllocationLayer::Application,
                    path: format!("src/{rel}:{}", idx + 1),
                    detail: "found `std::` reference in embedded source".into(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BOARD, scaffold};

    #[test]
    fn default_minimal_and_ui_templates_are_clean_on_embedded() {
        let dir = tempfile::tempdir().unwrap();
        let minimal_dir = dir.path().join("minimal_app");
        scaffold(&minimal_dir, BOARD.into(), false, false).unwrap();
        let minimal_report = check_project(&minimal_dir, CheckTargetKind::Embedded).unwrap();
        assert!(
            minimal_report.is_clean(),
            "minimal template should be clean, got: {}",
            minimal_report.format_report()
        );

        let ui_dir = dir.path().join("ui_app");
        scaffold(&ui_dir, BOARD.into(), false, true).unwrap();
        let ui_report = check_project(&ui_dir, CheckTargetKind::Embedded).unwrap();
        assert!(
            ui_report.is_clean(),
            "ui template should be clean, got: {}",
            ui_report.format_report()
        );
    }

    #[test]
    fn detects_allocator_crate_and_alloc_feature_with_dependency_path() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("alloc_app");
        scaffold(&app_dir, BOARD.into(), false, false).unwrap();

        let manifest_path = app_dir.join("Cargo.toml");
        let manifest = fs::read_to_string(&manifest_path)
            .unwrap()
            .replace(
                "[dependencies]",
                "[dependencies]\nesp-alloc = \"0.7\"\n",
            )
            + "\n[dependencies.ravomio-ui]\npath = \"runtime/crates/ui\"\nfeatures = [\"alloc\"]\n";
        fs::write(&manifest_path, manifest).unwrap();

        let main_path = app_dir.join("src/main.rs");
        let mut main_rs = fs::read_to_string(&main_path).unwrap();
        main_rs.push_str("\nextern crate alloc;\n");
        fs::write(&main_path, main_rs).unwrap();

        let report = check_project(&app_dir, CheckTargetKind::Embedded).unwrap();
        assert!(!report.is_clean());
        let formatted = report.format_report();
        assert!(
            formatted.contains("Cargo.toml -> dependencies.esp-alloc"),
            "missing esp-alloc dep path: {formatted}"
        );
        assert!(
            formatted.contains("Cargo.toml -> dependencies.ravomio-ui -> features[alloc]"),
            "missing ravomio-ui alloc feature path: {formatted}"
        );
        assert!(
            formatted.contains("src/main.rs:"),
            "missing source location for extern crate alloc: {formatted}"
        );
    }

    #[test]
    fn host_preview_target_never_false_positives() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("host_app");
        scaffold(&app_dir, BOARD.into(), false, true).unwrap();

        let report = check_project(&app_dir, CheckTargetKind::HostPreview).unwrap();
        assert!(report.is_clean());
        assert!(report.format_report().contains("skipped"));
    }
}
