use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Stable resource identifier independent of the asset's relative file path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssetUid(String);

impl AssetUid {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for AssetUid {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AssetUid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One version-controlled mapping from a stable [`AssetUid`] to a normalized relative path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetEntry {
    pub uid: AssetUid,
    pub path: String,
    pub fingerprint: String,
}

/// Classification of an asset filesystem change relative to the registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetChangeKind {
    Moved {
        uid: AssetUid,
        old_path: String,
        new_path: String,
    },
    Copied {
        source_uid: AssetUid,
        new_uid: AssetUid,
        source_path: String,
        new_path: String,
    },
    ReplacedSameName {
        uid: AssetUid,
        path: String,
    },
    Added {
        uid: AssetUid,
        path: String,
    },
    Missing {
        uid: AssetUid,
        old_path: String,
    },
}

/// A layout page widget reference bound to a stable [`AssetUid`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutPageRef {
    pub page: String,
    pub widget: String,
    pub uid: AssetUid,
}

/// Conflict or integrity issue discovered in the registry or layout references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictKind {
    DuplicateUid { uid: AssetUid, paths: Vec<String> },
    DuplicatePath { path: String, uids: Vec<AssetUid> },
    MissingUid { uid: AssetUid },
}

/// Diagnostic reporting a conflict together with every affected layout page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetDiagnostic {
    pub conflict: ConflictKind,
    pub affected_pages: Vec<String>,
    pub message: String,
}

/// Version-controlled table mapping stable [`AssetUid`] values to relative asset paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetRegistry {
    pub version: u32,
    #[serde(default)]
    pub next_seq: u64,
    #[serde(default)]
    pub entries: Vec<AssetEntry>,
}

impl Default for AssetRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AssetRegistry {
    pub fn new() -> Self {
        Self {
            version: 1,
            next_seq: 1,
            entries: Vec::new(),
        }
    }

    /// Parses a registry from TOML (e.g. checked-in `assets.uid.toml`).
    pub fn from_toml_str(input: &str) -> Result<Self> {
        toml::from_str(input).context("failed to parse asset UID registry TOML")
    }

    /// Serializes the registry in deterministic sorted order for clean VCS diffs.
    pub fn to_toml_string(&self) -> Result<String> {
        let mut normalized = self.clone();
        normalized
            .entries
            .sort_by(|a, b| a.uid.cmp(&b.uid).then_with(|| a.path.cmp(&b.path)));
        toml::to_string_pretty(&normalized).context("failed to serialize asset UID registry TOML")
    }

    /// Registers a new asset path and returns its stable UID.
    /// If `path` is already uniquely registered, its existing UID is returned.
    pub fn register(&mut self, path: &str, content: &[u8]) -> AssetUid {
        let norm = normalize_rel_path(path);
        if let Some(entry) = self.entries.iter().find(|e| e.path == norm) {
            return entry.uid.clone();
        }
        let uid = self.allocate_uid(&norm, content);
        self.entries.push(AssetEntry {
            uid: uid.clone(),
            path: norm,
            fingerprint: fnv1a_64_hex(content),
        });
        uid
    }

    /// Resolves a UID to its current relative path.
    ///
    /// Returns `None` if the UID is missing or duplicated (never falls back to
    /// matching by filename).
    pub fn resolve(&self, uid: &AssetUid) -> Option<&str> {
        let mut matches = self.entries.iter().filter(|e| &e.uid == uid);
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(first.path.as_str())
    }

    /// Records a rename/move while keeping the original [`AssetUid`] unchanged.
    pub fn move_asset(&mut self, old_path: &str, new_path: &str) -> Option<AssetChangeKind> {
        let old_norm = normalize_rel_path(old_path);
        let new_norm = normalize_rel_path(new_path);
        let entry = self.entries.iter_mut().find(|e| e.path == old_norm)?;
        entry.path = new_norm.clone();
        Some(AssetChangeKind::Moved {
            uid: entry.uid.clone(),
            old_path: old_norm,
            new_path: new_norm,
        })
    }

    /// Records a copy of an existing asset, assigning a brand-new independent [`AssetUid`].
    pub fn copy_asset(
        &mut self,
        source_path: &str,
        new_path: &str,
        content: &[u8],
    ) -> Option<AssetChangeKind> {
        let src_norm = normalize_rel_path(source_path);
        let dst_norm = normalize_rel_path(new_path);
        let source_uid = self
            .entries
            .iter()
            .find(|e| e.path == src_norm)?
            .uid
            .clone();
        let new_uid = self.allocate_uid(&dst_norm, content);
        self.entries.push(AssetEntry {
            uid: new_uid.clone(),
            path: dst_norm.clone(),
            fingerprint: fnv1a_64_hex(content),
        });
        Some(AssetChangeKind::Copied {
            source_uid,
            new_uid,
            source_path: src_norm,
            new_path: dst_norm,
        })
    }

    /// Records a same-name content replacement at `path`.
    /// Updates the fingerprint for that entry without rebinding any other UID.
    pub fn replace_same_name(&mut self, path: &str, new_content: &[u8]) -> Option<AssetChangeKind> {
        let norm = normalize_rel_path(path);
        let entry = self.entries.iter_mut().find(|e| e.path == norm)?;
        entry.fingerprint = fnv1a_64_hex(new_content);
        Some(AssetChangeKind::ReplacedSameName {
            uid: entry.uid.clone(),
            path: norm,
        })
    }

    /// Validates the registry and layout references, reporting duplicate UIDs,
    /// duplicate paths, and missing UIDs along with affected layout pages.
    ///
    /// Never silently substitutes a missing or conflicting UID by filename.
    pub fn diagnose(&self, page_refs: &[LayoutPageRef]) -> Vec<AssetDiagnostic> {
        let mut pages_by_uid: BTreeMap<&AssetUid, BTreeSet<String>> = BTreeMap::new();
        for r in page_refs {
            pages_by_uid
                .entry(&r.uid)
                .or_default()
                .insert(r.page.clone());
        }

        let mut paths_by_uid: BTreeMap<&AssetUid, Vec<String>> = BTreeMap::new();
        let mut uids_by_path: BTreeMap<&str, Vec<AssetUid>> = BTreeMap::new();
        for e in &self.entries {
            paths_by_uid.entry(&e.uid).or_default().push(e.path.clone());
            uids_by_path
                .entry(e.path.as_str())
                .or_default()
                .push(e.uid.clone());
        }

        let mut diagnostics = Vec::new();

        for (uid, mut paths) in paths_by_uid {
            if paths.len() > 1 {
                paths.sort();
                let affected_pages: Vec<String> = pages_by_uid
                    .get(uid)
                    .map(|s| s.iter().cloned().collect())
                    .unwrap_or_default();
                let message = format!(
                    "duplicate asset UID `{uid}` maps to paths [{}]; affected pages: [{}]",
                    paths.join(", "),
                    affected_pages.join(", ")
                );
                diagnostics.push(AssetDiagnostic {
                    conflict: ConflictKind::DuplicateUid {
                        uid: uid.clone(),
                        paths,
                    },
                    affected_pages,
                    message,
                });
            }
        }

        for (path, mut uids) in uids_by_path {
            if uids.len() > 1 {
                uids.sort();
                let mut affected = BTreeSet::new();
                for u in &uids {
                    if let Some(pages) = pages_by_uid.get(u) {
                        affected.extend(pages.iter().cloned());
                    }
                }
                let affected_pages: Vec<String> = affected.into_iter().collect();
                let uid_list: Vec<String> = uids.iter().map(ToString::to_string).collect();
                let message = format!(
                    "path `{path}` is claimed by multiple asset UIDs [{}]; affected pages: [{}]",
                    uid_list.join(", "),
                    affected_pages.join(", ")
                );
                diagnostics.push(AssetDiagnostic {
                    conflict: ConflictKind::DuplicatePath {
                        path: path.to_string(),
                        uids,
                    },
                    affected_pages,
                    message,
                });
            }
        }

        for (uid, pages) in pages_by_uid {
            let exists = self.entries.iter().any(|e| &e.uid == uid);
            if !exists {
                let affected_pages: Vec<String> = pages.into_iter().collect();
                let message = format!(
                    "missing asset UID `{uid}` (no silent filename fallback); affected pages: [{}]",
                    affected_pages.join(", ")
                );
                diagnostics.push(AssetDiagnostic {
                    conflict: ConflictKind::MissingUid { uid: uid.clone() },
                    affected_pages,
                    message,
                });
            }
        }

        diagnostics
    }

    fn allocate_uid(&mut self, norm_path: &str, content: &[u8]) -> AssetUid {
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut seed = Vec::with_capacity(norm_path.len() + 8 + content.len());
        seed.extend_from_slice(&seq.to_le_bytes());
        seed.extend_from_slice(norm_path.as_bytes());
        seed.extend_from_slice(content);
        let hash = fnv1a_64_hex(&seed);
        AssetUid::new(format!("uid://{hash}-{seq:04x}"))
    }
}

fn normalize_rel_path(path: &str) -> String {
    let trimmed = path.trim().replace('\\', "/");
    trimmed.trim_start_matches("./").to_string()
}

fn fnv1a_64_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_preserves_uid_and_copy_generates_independent_uid() {
        let mut reg = AssetRegistry::new();
        let bytes = b"png-icon-home";
        let uid = reg.register("./assets\\icons/home.png", bytes);
        assert_eq!(reg.resolve(&uid), Some("assets/icons/home.png"));

        let moved = reg
            .move_asset("assets/icons/home.png", "assets/nav/home_v2.png")
            .expect("move should succeed");
        assert_eq!(
            moved,
            AssetChangeKind::Moved {
                uid: uid.clone(),
                old_path: "assets/icons/home.png".to_string(),
                new_path: "assets/nav/home_v2.png".to_string(),
            }
        );
        assert_eq!(reg.resolve(&uid), Some("assets/nav/home_v2.png"));

        let copied = reg
            .copy_asset("assets/nav/home_v2.png", "assets/nav/home_copy.png", bytes)
            .expect("copy should succeed");
        match copied {
            AssetChangeKind::Copied {
                source_uid,
                new_uid,
                source_path,
                new_path,
            } => {
                assert_eq!(source_uid, uid);
                assert_ne!(new_uid, uid);
                assert_eq!(source_path, "assets/nav/home_v2.png");
                assert_eq!(new_path, "assets/nav/home_copy.png");
                assert_eq!(reg.resolve(&uid), Some("assets/nav/home_v2.png"));
                assert_eq!(reg.resolve(&new_uid), Some("assets/nav/home_copy.png"));
            }
            other => panic!("expected Copied, got {other:?}"),
        }
    }

    #[test]
    fn same_name_replacement_updates_fingerprint_without_rebinding() {
        let mut reg = AssetRegistry::new();
        let uid = reg.register("assets/logo.png", b"v1");
        let old_fp = reg.entries[0].fingerprint.clone();

        let change = reg
            .replace_same_name("assets/logo.png", b"v2")
            .expect("replacement should succeed");
        assert_eq!(
            change,
            AssetChangeKind::ReplacedSameName {
                uid: uid.clone(),
                path: "assets/logo.png".to_string(),
            }
        );
        assert_eq!(reg.resolve(&uid), Some("assets/logo.png"));
        assert_ne!(reg.entries[0].fingerprint, old_fp);
    }

    #[test]
    fn duplicate_uid_merge_conflict_lists_affected_pages_and_blocks_resolve() {
        let mut reg = AssetRegistry::new();
        let shared = AssetUid::new("uid://deadbeef-0001");
        reg.entries.push(AssetEntry {
            uid: shared.clone(),
            path: "assets/branch_a/icon.png".to_string(),
            fingerprint: "aaa".to_string(),
        });
        reg.entries.push(AssetEntry {
            uid: shared.clone(),
            path: "assets/branch_b/icon.png".to_string(),
            fingerprint: "bbb".to_string(),
        });

        assert_eq!(reg.resolve(&shared), None);

        let refs = vec![
            LayoutPageRef {
                page: "pages/settings.mio".to_string(),
                widget: "icon_wifi".to_string(),
                uid: shared.clone(),
            },
            LayoutPageRef {
                page: "pages/home.mio".to_string(),
                widget: "btn_settings".to_string(),
                uid: shared.clone(),
            },
        ];

        let diags = reg.diagnose(&refs);
        assert_eq!(diags.len(), 1);
        assert_eq!(
            diags[0].affected_pages,
            vec!["pages/home.mio".to_string(), "pages/settings.mio".to_string()]
        );
        assert!(matches!(
            &diags[0].conflict,
            ConflictKind::DuplicateUid { uid, paths }
                if uid == &shared && paths == &vec![
                    "assets/branch_a/icon.png".to_string(),
                    "assets/branch_b/icon.png".to_string(),
                ]
        ));
    }

    #[test]
    fn missing_uid_does_not_silently_fallback_to_same_filename() {
        let mut reg = AssetRegistry::new();
        let _other = reg.register("assets/home.png", b"new-unrelated-file");
        let missing = AssetUid::new("uid://missing-9999");

        assert_eq!(reg.resolve(&missing), None);

        let refs = vec![LayoutPageRef {
            page: "pages/home.mio".to_string(),
            widget: "bg".to_string(),
            uid: missing.clone(),
        }];
        let diags = reg.diagnose(&refs);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].affected_pages, vec!["pages/home.mio".to_string()]);
        assert_eq!(
            diags[0].conflict,
            ConflictKind::MissingUid { uid: missing }
        );
        assert!(diags[0].message.contains("no silent filename fallback"));
    }

    #[test]
    fn toml_roundtrip_is_stable() {
        let mut reg = AssetRegistry::new();
        let uid = reg.register("assets/font.bin", b"font-bytes");
        let serialized = reg.to_toml_string().expect("serialize");
        let parsed = AssetRegistry::from_toml_str(&serialized).expect("parse");
        assert_eq!(parsed, reg);
        assert_eq!(parsed.resolve(&uid), Some("assets/font.bin"));
    }
}
