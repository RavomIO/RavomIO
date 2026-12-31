use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// A map of relative template file paths to their UTF-8 contents.
pub type FileSnapshot = BTreeMap<String, String>;

/// Reason why a file cannot be automatically updated during a template upgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictKind {
    /// Both the user and the candidate template modified the file differently.
    BothModified,
    /// The user deleted a default template file that the candidate template modified.
    UserDeletedTemplateModified,
    /// The user modified a default template file that the candidate template removed.
    UserModifiedTemplateDeleted,
    /// Both the user and the candidate template added a file at the same path with different content.
    BothAddedDifferent,
}

/// Details of a single template upgrade conflict requiring manual resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateConflict {
    pub path: String,
    pub kind: ConflictKind,
    /// 1-indexed line numbers modified differently by both user and candidate (empty if not line-based).
    pub conflicting_lines: Vec<usize>,
    pub reason: String,
}

/// Three-way comparison result for upgrading a scaffolded project template.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateUpgradeReport {
    /// Files that can be safely updated to the candidate template without overwriting user edits.
    pub auto_update: Vec<String>,
    /// Files where the user's current version (or deletion) is preserved as-is.
    pub keep_user: Vec<String>,
    /// Files with conflicts that must not be overwritten and require manual review.
    pub manual_conflicts: Vec<TemplateConflict>,
}

/// Returns 1-indexed line numbers where both `current` and `candidate` changed the line
/// relative to `base` and produced different content.
pub fn find_conflicting_lines(base: &str, current: &str, candidate: &str) -> Vec<usize> {
    let base_lines: Vec<&str> = base.lines().collect();
    let cur_lines: Vec<&str> = current.lines().collect();
    let cand_lines: Vec<&str> = candidate.lines().collect();
    let max_len = base_lines.len().max(cur_lines.len()).max(cand_lines.len());
    let mut conflicts = Vec::new();
    for i in 0..max_len {
        let b = base_lines.get(i).copied();
        let u = cur_lines.get(i).copied();
        let c = cand_lines.get(i).copied();
        if u != b && c != b && u != c {
            conflicts.push(i + 1);
        }
    }
    conflicts
}

/// Performs a three-way comparison between the original template (`base`),
/// the user's current project files (`current`), and the candidate template (`candidate`).
pub fn plan_template_upgrade(
    base: &FileSnapshot,
    current: &FileSnapshot,
    candidate: &FileSnapshot,
) -> TemplateUpgradeReport {
    let mut all_paths = BTreeSet::new();
    all_paths.extend(base.keys().cloned());
    all_paths.extend(current.keys().cloned());
    all_paths.extend(candidate.keys().cloned());

    let mut report = TemplateUpgradeReport::default();

    for path in all_paths {
        let b = base.get(&path).map(String::as_str);
        let u = current.get(&path).map(String::as_str);
        let c = candidate.get(&path).map(String::as_str);

        match (b, u, c) {
            // Unchanged in candidate, or already matching candidate.
            (_, Some(uv), Some(cv)) if uv == cv => {
                report.keep_user.push(path);
            }
            // Present in base:
            (Some(bv), Some(uv), Some(cv)) => {
                if uv == bv {
                    // User didn't touch it; candidate updated it -> auto update.
                    report.auto_update.push(path);
                } else if cv == bv {
                    // Candidate didn't touch it; user edited it -> keep user version.
                    report.keep_user.push(path);
                } else {
                    // Both modified differently -> conflict.
                    let lines = find_conflicting_lines(bv, uv, cv);
                    let reason = if lines.is_empty() {
                        "both user and template modified file differently".to_owned()
                    } else {
                        format!(
                            "both user and template modified line(s): {}",
                            lines
                                .iter()
                                .map(usize::to_string)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    report.manual_conflicts.push(TemplateConflict {
                        path,
                        kind: ConflictKind::BothModified,
                        conflicting_lines: lines,
                        reason,
                    });
                }
            }
            // User deleted a default file:
            (Some(bv), None, Some(cv)) => {
                if cv == bv {
                    // Candidate didn't change the deleted default file -> respect user deletion.
                    report.keep_user.push(path);
                } else {
                    report.manual_conflicts.push(TemplateConflict {
                        path,
                        kind: ConflictKind::UserDeletedTemplateModified,
                        conflicting_lines: Vec::new(),
                        reason: "user deleted default file that candidate template modified"
                            .to_owned(),
                    });
                }
            }
            // Candidate removed a default file:
            (Some(bv), Some(uv), None) => {
                if uv == bv {
                    // Unmodified by user and removed by candidate -> keep absent / no conflict needed.
                    report.keep_user.push(path);
                } else {
                    report.manual_conflicts.push(TemplateConflict {
                        path,
                        kind: ConflictKind::UserModifiedTemplateDeleted,
                        conflicting_lines: Vec::new(),
                        reason: "user modified default file that candidate template removed"
                            .to_owned(),
                    });
                }
            }
            // Both user and candidate deleted it.
            (Some(_), None, None) => {}
            // User added a custom file not in base or candidate.
            (None, Some(_), None) => {
                report.keep_user.push(path);
            }
            // Candidate added a brand-new file not in base or current.
            (None, None, Some(_)) => {
                report.auto_update.push(path);
            }
            // Both user and candidate added a file with different contents.
            (None, Some(_), Some(_)) => {
                report.manual_conflicts.push(TemplateConflict {
                    path,
                    kind: ConflictKind::BothAddedDifferent,
                    conflicting_lines: Vec::new(),
                    reason: "both user and candidate template added file with different content"
                        .to_owned(),
                });
            }
            (None, None, None) => {}
        }
    }

    report
}

/// Applies only `report.auto_update` files from `candidate` into `dir`.
/// Files in `report.keep_user` and `report.manual_conflicts` are never overwritten.
pub fn apply_auto_updates(
    dir: &Path,
    candidate: &FileSnapshot,
    report: &TemplateUpgradeReport,
) -> Result<Vec<String>> {
    let mut written = Vec::new();
    for rel in &report.auto_update {
        if let Some(content) = candidate.get(rel) {
            let dest = dir.join(rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dest, content)?;
            written.push(rel.clone());
        }
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(pairs: &[(&str, &str)]) -> FileSnapshot {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn same_line_edit_is_reported_as_conflict_and_not_overwritten() {
        let base = snapshot(&[("src/main.rs", "fn main() {\n    let x = 1;\n}\n")]);
        let current = snapshot(&[("src/main.rs", "fn main() {\n    let x = 42;\n}\n")]);
        let candidate = snapshot(&[("src/main.rs", "fn main() {\n    let x = 2;\n}\n")]);

        let report = plan_template_upgrade(&base, &current, &candidate);
        assert!(report.auto_update.is_empty());
        assert!(report.keep_user.is_empty());
        assert_eq!(report.manual_conflicts.len(), 1);
        let conflict = &report.manual_conflicts[0];
        assert_eq!(conflict.path, "src/main.rs");
        assert_eq!(conflict.kind, ConflictKind::BothModified);
        assert_eq!(conflict.conflicting_lines, vec![2]);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src/main.rs");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, current["src/main.rs"].as_bytes()).unwrap();

        let written = apply_auto_updates(dir.path(), &candidate, &report).unwrap();
        assert!(written.is_empty());
        assert_eq!(fs::read_to_string(&file).unwrap(), current["src/main.rs"]);
    }

    #[test]
    fn custom_file_added_by_user_is_kept() {
        let base = snapshot(&[("mio.toml", "board = \"esp32-c3-devkitm-1\"\n")]);
        let current = snapshot(&[
            ("mio.toml", "board = \"esp32-c3-devkitm-1\"\n"),
            ("src/custom.rs", "pub fn helper() {}\n"),
        ]);
        let candidate = snapshot(&[
            (
                "mio.toml",
                "board = \"esp32-c3-devkitm-1\"\nmonitor_baud = 115200\n",
            ),
            ("preview/new.rs", "// new preview helper\n"),
        ]);

        let report = plan_template_upgrade(&base, &current, &candidate);
        assert_eq!(report.auto_update, vec!["mio.toml", "preview/new.rs"]);
        assert_eq!(report.keep_user, vec!["src/custom.rs"]);
        assert!(report.manual_conflicts.is_empty());
    }

    #[test]
    fn deleted_default_sample_respects_unchanged_and_conflicts_on_modified() {
        let base = snapshot(&[
            ("src/sample_unchanged.rs", "// old sample\n"),
            ("src/sample_updated.rs", "// v1 sample\n"),
        ]);
        let current = snapshot(&[]);
        let candidate = snapshot(&[
            ("src/sample_unchanged.rs", "// old sample\n"),
            ("src/sample_updated.rs", "// v2 sample\n"),
        ]);

        let report = plan_template_upgrade(&base, &current, &candidate);
        assert!(report.auto_update.is_empty());
        assert_eq!(report.keep_user, vec!["src/sample_unchanged.rs"]);
        assert_eq!(report.manual_conflicts.len(), 1);
        assert_eq!(report.manual_conflicts[0].path, "src/sample_updated.rs");
        assert_eq!(
            report.manual_conflicts[0].kind,
            ConflictKind::UserDeletedTemplateModified
        );
    }

    #[test]
    fn user_modified_file_is_kept_when_candidate_unchanged() {
        let base = snapshot(&[("src/model.rs", "pub struct State { pub v: u32 }\n")]);
        let current = snapshot(&[("src/model.rs", "pub struct State { pub v: u64 }\n")]);
        let candidate = snapshot(&[("src/model.rs", "pub struct State { pub v: u32 }\n")]);

        let report = plan_template_upgrade(&base, &current, &candidate);
        assert!(report.auto_update.is_empty());
        assert_eq!(report.keep_user, vec!["src/model.rs"]);
        assert!(report.manual_conflicts.is_empty());
    }
}
