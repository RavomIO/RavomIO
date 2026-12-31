//! Firmware binary reproducibility comparison helpers.
//!
//! Compares two build snapshots (e.g., from different paths or build times)
//! while recording the toolchain and `SOURCE_DATE_EPOCH`, and separating
//! loadable image differences from debug/metadata sections.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Classification of an ELF/firmware section for reproducibility checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SectionKind {
    /// Loadable runtime content (e.g., `.text`, `.rodata`, `.data`, `.vectors`).
    Loadable,
    /// Debug info, compiler comments, or symbol/string tables.
    Debug,
    /// Other non-loadable metadata sections.
    Other,
}

/// Returns `true` if `name` is a debug, comment, or symbol/string table section
/// that does not affect the loadable firmware image.
pub fn is_debug_section(name: &str) -> bool {
    name.starts_with(".debug_")
        || name.starts_with(".zdebug_")
        || matches!(
            name,
            ".comment" | ".symtab" | ".strtab" | ".shstrtab" | ".gdb_index"
        )
}

/// Classifies a section name into [`SectionKind`].
pub fn classify_section(name: &str) -> SectionKind {
    if is_debug_section(name) {
        SectionKind::Debug
    } else if matches!(
        name,
        ".note" | ".note.gnu.build-id" | ".ARM.attributes" | ".riscv.attributes"
    ) || name.starts_with(".note.")
    {
        SectionKind::Other
    } else {
        SectionKind::Loadable
    }
}

/// Build environment metadata recorded alongside a firmware snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildIdentity {
    pub toolchain: String,
    pub source_date_epoch: Option<String>,
    pub target: String,
}

/// A named snapshot of firmware section digests for one build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSnapshot {
    pub identity: BuildIdentity,
    /// Map from section name (e.g., `.text`, `.rodata`, `.debug_info`) to hex digest.
    pub sections: BTreeMap<String, String>,
}

/// Result of comparing two [`BuildSnapshot`] instances.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReproReport {
    pub same_toolchain: bool,
    pub same_source_date_epoch: bool,
    pub same_target: bool,
    /// `true` when every loadable section matches between baseline and candidate.
    pub loadable_reproducible: bool,
    /// `true` when all sections (loadable, debug, and other) match.
    pub byte_for_byte_reproducible: bool,
    pub loadable_diffs: Vec<String>,
    pub debug_diffs: Vec<String>,
    pub other_diffs: Vec<String>,
}

/// Compares `baseline` and `candidate` build snapshots and classifies differing sections.
///
/// Cross-toolchain equality is not required; callers can inspect `same_toolchain`
/// to distinguish same-toolchain checks from toolchain upgrades.
pub fn check_reproducibility(baseline: &BuildSnapshot, candidate: &BuildSnapshot) -> ReproReport {
    let mut loadable_diffs = Vec::new();
    let mut debug_diffs = Vec::new();
    let mut other_diffs = Vec::new();

    let mut all_names: Vec<&str> = baseline
        .sections
        .keys()
        .chain(candidate.sections.keys())
        .map(String::as_str)
        .collect();
    all_names.sort_unstable();
    all_names.dedup();

    for name in all_names {
        if baseline.sections.get(name) != candidate.sections.get(name) {
            match classify_section(name) {
                SectionKind::Loadable => loadable_diffs.push(name.to_owned()),
                SectionKind::Debug => debug_diffs.push(name.to_owned()),
                SectionKind::Other => other_diffs.push(name.to_owned()),
            }
        }
    }

    let loadable_reproducible = loadable_diffs.is_empty();
    let byte_for_byte_reproducible =
        loadable_reproducible && debug_diffs.is_empty() && other_diffs.is_empty();

    ReproReport {
        same_toolchain: baseline.identity.toolchain == candidate.identity.toolchain,
        same_source_date_epoch: baseline.identity.source_date_epoch
            == candidate.identity.source_date_epoch,
        same_target: baseline.identity.target == candidate.identity.target,
        loadable_reproducible,
        byte_for_byte_reproducible,
        loadable_diffs,
        debug_diffs,
        other_diffs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(toolchain: &str, epoch: Option<&str>, sections: &[(&str, &str)]) -> BuildSnapshot {
        BuildSnapshot {
            identity: BuildIdentity {
                toolchain: toolchain.to_owned(),
                source_date_epoch: epoch.map(str::to_owned),
                target: crate::TARGET.to_owned(),
            },
            sections: sections
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn identical_inputs_are_reproducible() {
        let a = snapshot(
            "rustc 1.89.0",
            Some("1700000000"),
            &[(".text", "aaa"), (".rodata", "bbb"), (".debug_info", "ccc")],
        );
        let b = a.clone();

        let report = check_reproducibility(&a, &b);
        assert!(report.same_toolchain);
        assert!(report.same_source_date_epoch);
        assert!(report.same_target);
        assert!(report.loadable_reproducible);
        assert!(report.byte_for_byte_reproducible);
        assert!(report.loadable_diffs.is_empty());
        assert!(report.debug_diffs.is_empty());
        assert!(report.other_diffs.is_empty());
    }

    #[test]
    fn modified_source_diff_in_loadable_section_fails_repro() {
        let a = snapshot(
            "rustc 1.89.0",
            Some("1700000000"),
            &[(".text", "aaa"), (".rodata", "progress")],
        );
        let b = snapshot(
            "rustc 1.89.0",
            Some("1700000000"),
            &[(".text", "aaa"), (".rodata", "edited")],
        );

        let report = check_reproducibility(&a, &b);
        assert!(!report.loadable_reproducible);
        assert!(!report.byte_for_byte_reproducible);
        assert_eq!(report.loadable_diffs, vec![".rodata"]);
        assert!(report.debug_diffs.is_empty());
    }

    #[test]
    fn debug_and_comment_only_diffs_keep_loadable_reproducible() {
        let a = snapshot(
            "rustc 1.89.0",
            Some("1700000000"),
            &[
                (".text", "aaa"),
                (".rodata", "bbb"),
                (".debug_info", "path-a"),
                (".comment", "build-1"),
            ],
        );
        let b = snapshot(
            "rustc 1.89.0",
            Some("1700000000"),
            &[
                (".text", "aaa"),
                (".rodata", "bbb"),
                (".debug_info", "path-b"),
                (".comment", "build-2"),
            ],
        );

        let report = check_reproducibility(&a, &b);
        assert!(report.loadable_reproducible);
        assert!(!report.byte_for_byte_reproducible);
        assert!(report.loadable_diffs.is_empty());
        assert_eq!(report.debug_diffs, vec![".comment", ".debug_info"]);
    }

    #[test]
    fn different_toolchain_and_epoch_are_recorded() {
        let a = snapshot("rustc 1.89.0", Some("1700000000"), &[(".text", "aaa")]);
        let b = snapshot("rustc 1.90.0", Some("1700000001"), &[(".text", "bbb")]);

        let report = check_reproducibility(&a, &b);
        assert!(!report.same_toolchain);
        assert!(!report.same_source_date_epoch);
        assert!(!report.loadable_reproducible);
        assert_eq!(report.loadable_diffs, vec![".text"]);
    }

    #[test]
    fn classify_section_distinguishes_kinds() {
        assert_eq!(classify_section(".text"), SectionKind::Loadable);
        assert_eq!(classify_section(".rodata"), SectionKind::Loadable);
        assert_eq!(classify_section(".debug_line"), SectionKind::Debug);
        assert_eq!(classify_section(".comment"), SectionKind::Debug);
        assert_eq!(classify_section(".symtab"), SectionKind::Debug);
        assert_eq!(classify_section(".note.gnu.build-id"), SectionKind::Other);
    }
}
