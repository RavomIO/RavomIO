use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub const SCHEMA_VERSION: u32 = 1;
pub const SNAPSHOT_REL_PATH: &str = ".mio/explain-snapshot.json";
pub const CACHE_NOTE: &str =
    "增量加速主要来自 Cargo/rustc 构建缓存，不应将 Cargo 热缓存收益误算为 mio 自身加速。";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSnapshot {
    pub schema_version: u32,
    pub board: String,
    pub target: String,
    pub profile: String,
    pub catcat: bool,
    pub cargo_toml_hash: Option<String>,
    pub cargo_lock_hash: Option<String>,
    pub cargo_config_hash: Option<String>,
    pub linker_hashes: BTreeMap<String, String>,
    pub source_hashes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RebuildReason {
    ColdBuild,
    NoChange,
    BoardChanged {
        from: String,
        to: String,
    },
    TargetChanged {
        from: String,
        to: String,
    },
    ProfileChanged {
        from: String,
        to: String,
    },
    FeatureChanged {
        flag: String,
        from: bool,
        to: bool,
    },
    ManifestChanged {
        file: String,
    },
    LinkerOrConfigChanged {
        file: String,
    },
    SourceChanged {
        files: Vec<String>,
    },
    CargoDirtyCrates {
        crates: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplainReport {
    pub schema_version: u32,
    pub command: &'static str,
    pub status: &'static str,
    pub board: String,
    pub target: String,
    pub profile: String,
    pub catcat: bool,
    pub would_rebuild: bool,
    pub has_baseline: bool,
    pub snapshot_saved: bool,
    pub reasons: Vec<RebuildReason>,
    pub cache_note: &'static str,
}

pub fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn hash_file(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|b| fnv1a_hex(&b))
}

fn collect_rs_files(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(root, &path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs")
            && let Some(hash) = hash_file(&path)
        {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, hash);
        }
    }
}

pub fn snapshot_path(project_dir: &Path) -> PathBuf {
    project_dir.join(SNAPSHOT_REL_PATH)
}

pub fn collect_snapshot(
    project_dir: &Path,
    board: &str,
    target: &str,
    profile: &str,
    catcat: bool,
) -> BuildSnapshot {
    let mut linker_hashes = BTreeMap::new();
    for rel in ["memory.x", "build.rs", "link.x"] {
        if let Some(h) = hash_file(&project_dir.join(rel)) {
            linker_hashes.insert(rel.to_owned(), h);
        }
    }
    let mut source_hashes = BTreeMap::new();
    collect_rs_files(project_dir, &project_dir.join("src"), &mut source_hashes);

    BuildSnapshot {
        schema_version: SCHEMA_VERSION,
        board: board.to_owned(),
        target: target.to_owned(),
        profile: profile.to_owned(),
        catcat,
        cargo_toml_hash: hash_file(&project_dir.join("Cargo.toml")),
        cargo_lock_hash: hash_file(&project_dir.join("Cargo.lock")),
        cargo_config_hash: hash_file(&project_dir.join(".cargo/config.toml")),
        linker_hashes,
        source_hashes,
    }
}

pub fn load_snapshot(path: &Path) -> Result<Option<BuildSnapshot>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("无法读取基线快照 {}", path.display()))?;
    let snap: BuildSnapshot = serde_json::from_str(&raw)
        .with_context(|| format!("无法解析基线快照 {}", path.display()))?;
    Ok(Some(snap))
}

pub fn save_snapshot(path: &Path, snapshot: &BuildSnapshot) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("无法创建快照目录 {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(snapshot)?;
    fs::write(path, json).with_context(|| format!("无法写入基线快照 {}", path.display()))?;
    Ok(())
}

pub fn diff_snapshots(
    prev: Option<&BuildSnapshot>,
    curr: &BuildSnapshot,
    dirty_crates: &[String],
) -> Vec<RebuildReason> {
    let Some(prev) = prev else {
        return vec![RebuildReason::ColdBuild];
    };

    let mut reasons = Vec::new();

    if prev.board != curr.board {
        reasons.push(RebuildReason::BoardChanged {
            from: prev.board.clone(),
            to: curr.board.clone(),
        });
    }
    if prev.target != curr.target {
        reasons.push(RebuildReason::TargetChanged {
            from: prev.target.clone(),
            to: curr.target.clone(),
        });
    }
    if prev.profile != curr.profile {
        reasons.push(RebuildReason::ProfileChanged {
            from: prev.profile.clone(),
            to: curr.profile.clone(),
        });
    }
    if prev.catcat != curr.catcat {
        reasons.push(RebuildReason::FeatureChanged {
            flag: "catcat".to_owned(),
            from: prev.catcat,
            to: curr.catcat,
        });
    }
    if prev.cargo_toml_hash != curr.cargo_toml_hash {
        reasons.push(RebuildReason::ManifestChanged {
            file: "Cargo.toml".to_owned(),
        });
    }
    if prev.cargo_lock_hash != curr.cargo_lock_hash {
        reasons.push(RebuildReason::ManifestChanged {
            file: "Cargo.lock".to_owned(),
        });
    }
    if prev.cargo_config_hash != curr.cargo_config_hash {
        reasons.push(RebuildReason::LinkerOrConfigChanged {
            file: ".cargo/config.toml".to_owned(),
        });
    }
    for (file, hash) in &curr.linker_hashes {
        if prev.linker_hashes.get(file) != Some(hash) {
            reasons.push(RebuildReason::LinkerOrConfigChanged { file: file.clone() });
        }
    }
    for file in prev.linker_hashes.keys() {
        if !curr.linker_hashes.contains_key(file) {
            reasons.push(RebuildReason::LinkerOrConfigChanged { file: file.clone() });
        }
    }

    let mut changed_sources = Vec::new();
    for (file, hash) in &curr.source_hashes {
        if prev.source_hashes.get(file) != Some(hash) {
            changed_sources.push(file.clone());
        }
    }
    for file in prev.source_hashes.keys() {
        if !curr.source_hashes.contains_key(file) {
            changed_sources.push(file.clone());
        }
    }
    changed_sources.sort();
    if !changed_sources.is_empty() {
        reasons.push(RebuildReason::SourceChanged {
            files: changed_sources,
        });
    }

    if reasons.is_empty() {
        if !dirty_crates.is_empty() {
            reasons.push(RebuildReason::CargoDirtyCrates {
                crates: dirty_crates.to_vec(),
            });
        } else {
            reasons.push(RebuildReason::NoChange);
        }
    }

    reasons
}

pub fn build_report(
    curr: &BuildSnapshot,
    prev: Option<&BuildSnapshot>,
    dirty_crates: &[String],
    snapshot_saved: bool,
) -> ExplainReport {
    let reasons = diff_snapshots(prev, curr, dirty_crates);
    let would_rebuild = !matches!(reasons.as_slice(), [RebuildReason::NoChange]);
    ExplainReport {
        schema_version: SCHEMA_VERSION,
        command: "explain",
        status: "ok",
        board: curr.board.clone(),
        target: curr.target.clone(),
        profile: curr.profile.clone(),
        catcat: curr.catcat,
        would_rebuild,
        has_baseline: prev.is_some(),
        snapshot_saved,
        reasons,
        cache_note: CACHE_NOTE,
    }
}

pub fn format_human_report(report: &ExplainReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "mio explain · {} ({}) · profile={} · catcat={}\n",
        report.board, report.target, report.profile, report.catcat
    ));
    let verdict = if report.would_rebuild {
        "将触发重编译"
    } else {
        "无需重编译（输入与基线一致）"
    };
    out.push_str(&format!("结论：{verdict}\n"));
    for reason in &report.reasons {
        match reason {
            RebuildReason::ColdBuild => {
                out.push_str("  - [cold_build] 未找到基线快照，视为冷构建\n");
            }
            RebuildReason::NoChange => {
                out.push_str("  - [no_change] 板卡、profile、配置与源码均未变更\n");
            }
            RebuildReason::BoardChanged { from, to } => {
                out.push_str(&format!("  - [board_changed] 板卡变更：{from} -> {to}\n"));
            }
            RebuildReason::TargetChanged { from, to } => {
                out.push_str(&format!("  - [target_changed] 目标变更：{from} -> {to}\n"));
            }
            RebuildReason::ProfileChanged { from, to } => {
                out.push_str(&format!(
                    "  - [profile_changed] profile 变更：{from} -> {to}\n"
                ));
            }
            RebuildReason::FeatureChanged { flag, from, to } => {
                out.push_str(&format!(
                    "  - [feature_changed] 特性 `{flag}` 变更：{from} -> {to}\n"
                ));
            }
            RebuildReason::ManifestChanged { file } => {
                out.push_str(&format!("  - [manifest_changed] 依赖清单变更：{file}\n"));
            }
            RebuildReason::LinkerOrConfigChanged { file } => {
                out.push_str(&format!(
                    "  - [linker_or_config_changed] 链接或构建配置变更：{file}\n"
                ));
            }
            RebuildReason::SourceChanged { files } => {
                out.push_str(&format!(
                    "  - [source_changed] 源码变更（{} 个文件）：{}\n",
                    files.len(),
                    files.join(", ")
                ));
            }
            RebuildReason::CargoDirtyCrates { crates } => {
                out.push_str(&format!(
                    "  - [cargo_dirty_crates] Cargo 标记脏 crate：{}\n",
                    crates.join(", ")
                ));
            }
        }
    }
    if report.snapshot_saved {
        out.push_str(&format!("已更新基线快照：{SNAPSHOT_REL_PATH}\n"));
    }
    out.push_str(&format!("提示：{}\n", report.cache_note));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_snapshot() -> BuildSnapshot {
        let mut linker_hashes = BTreeMap::new();
        linker_hashes.insert("memory.x".into(), fnv1a_hex(b"MEMORY {}"));
        let mut source_hashes = BTreeMap::new();
        source_hashes.insert("src/main.rs".into(), fnv1a_hex(b"fn main() {}"));
        BuildSnapshot {
            schema_version: SCHEMA_VERSION,
            board: "esp32c3".into(),
            target: "riscv32imc-unknown-none-elf".into(),
            profile: "dev".into(),
            catcat: false,
            cargo_toml_hash: Some(fnv1a_hex(b"[package]")),
            cargo_lock_hash: Some(fnv1a_hex(b"version = 4")),
            cargo_config_hash: Some(fnv1a_hex(b"[build]")),
            linker_hashes,
            source_hashes,
        }
    }

    #[test]
    fn cold_build_when_no_baseline() {
        let curr = base_snapshot();
        let report = build_report(&curr, None, &[], false);
        assert!(report.would_rebuild);
        assert!(!report.has_baseline);
        assert_eq!(report.reasons, vec![RebuildReason::ColdBuild]);
    }

    #[test]
    fn no_change_when_snapshots_match() {
        let prev = base_snapshot();
        let curr = prev.clone();
        let report = build_report(&curr, Some(&prev), &[], false);
        assert!(!report.would_rebuild);
        assert!(report.has_baseline);
        assert_eq!(report.reasons, vec![RebuildReason::NoChange]);
    }

    #[test]
    fn detects_board_profile_feature_manifest_linker_and_source_changes() {
        let prev = base_snapshot();
        let mut curr = prev.clone();
        curr.board = "esp32s3".into();
        curr.profile = "release".into();
        curr.catcat = true;
        curr.cargo_toml_hash = Some(fnv1a_hex(b"[package]\nname = \"x\""));
        curr.cargo_config_hash = Some(fnv1a_hex(b"[build]\ntarget = \"y\""));
        curr.linker_hashes
            .insert("memory.x".into(), fnv1a_hex(b"MEMORY { RAM }"));
        curr.source_hashes
            .insert("src/main.rs".into(), fnv1a_hex(b"fn main() { let _ = 1; }"));

        let reasons = diff_snapshots(Some(&prev), &curr, &[]);
        assert!(reasons.contains(&RebuildReason::BoardChanged {
            from: "esp32c3".into(),
            to: "esp32s3".into(),
        }));
        assert!(reasons.contains(&RebuildReason::ProfileChanged {
            from: "dev".into(),
            to: "release".into(),
        }));
        assert!(reasons.contains(&RebuildReason::FeatureChanged {
            flag: "catcat".into(),
            from: false,
            to: true,
        }));
        assert!(reasons.contains(&RebuildReason::ManifestChanged {
            file: "Cargo.toml".into(),
        }));
        assert!(reasons.contains(&RebuildReason::LinkerOrConfigChanged {
            file: ".cargo/config.toml".into(),
        }));
        assert!(reasons.contains(&RebuildReason::LinkerOrConfigChanged {
            file: "memory.x".into(),
        }));
        assert!(reasons.contains(&RebuildReason::SourceChanged {
            files: vec!["src/main.rs".into()],
        }));
    }

    #[test]
    fn reports_cargo_dirty_crates_when_inputs_match() {
        let prev = base_snapshot();
        let curr = prev.clone();
        let dirty = vec!["my-firmware".to_owned()];
        let report = build_report(&curr, Some(&prev), &dirty, false);
        assert!(report.would_rebuild);
        assert_eq!(
            report.reasons,
            vec![RebuildReason::CargoDirtyCrates { crates: dirty }]
        );
    }

    #[test]
    fn snapshot_roundtrip_and_human_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = snapshot_path(dir.path());
        let snap = base_snapshot();
        save_snapshot(&path, &snap).unwrap();
        let loaded = load_snapshot(&path).unwrap().unwrap();
        assert_eq!(loaded, snap);

        let report = build_report(&snap, Some(&loaded), &[], true);
        let text = format_human_report(&report);
        assert!(text.contains("无需重编译"));
        assert!(text.contains(CACHE_NOTE));
    }
}
