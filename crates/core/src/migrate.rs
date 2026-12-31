use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use crate::{BoardCapabilities, Project, RenderConfig};

/// Highest supported `mio.toml` schema version.
pub const CURRENT_CONFIG_VERSION: u32 = 1;

/// Preview result of migrating a `mio.toml` document to [`CURRENT_CONFIG_VERSION`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigratePlan {
    pub from_version: u32,
    pub to_version: u32,
    pub changed: bool,
    pub original: String,
    pub migrated: String,
    pub diff: String,
}

/// Result of applying a migration on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateReport {
    pub plan: MigratePlan,
    pub backup_path: Option<PathBuf>,
}

/// Returns the default backup path for `manifest_path` (e.g. `mio.toml.bak`).
pub fn default_backup_path(manifest_path: &Path) -> PathBuf {
    let mut os = manifest_path.as_os_str().to_os_string();
    os.push(".bak");
    PathBuf::from(os)
}

/// Computes a non-destructive migration plan for the given `mio.toml` text.
///
/// Comments, blank lines, formatting, and custom TOML sections are preserved verbatim.
/// Unknown future versions (`> CURRENT_CONFIG_VERSION`) are rejected without downgrading.
pub fn plan_migration(text: &str) -> Result<MigratePlan> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let version_line = find_top_level_config_version(text)?;

    let (from_version, migrated) = match version_line {
        Some((line_idx, version)) => {
            if version > CURRENT_CONFIG_VERSION {
                bail!(
                    "未知的配置版本 v{version}（当前支持最高版本 v{CURRENT_CONFIG_VERSION}），拒绝降级"
                );
            }
            if version == CURRENT_CONFIG_VERSION {
                (version, text.to_owned())
            } else {
                (
                    version,
                    replace_config_version_line(text, line_idx, CURRENT_CONFIG_VERSION),
                )
            }
        }
        None => (0, insert_config_version(text, CURRENT_CONFIG_VERSION, eol)),
    };

    // Validate the candidate manifest before reporting it as safe to apply.
    validate_candidate_toml(&migrated)?;

    let changed = migrated != text;
    let diff = if changed {
        simple_diff(text, &migrated)
    } else {
        String::new()
    };

    Ok(MigratePlan {
        from_version,
        to_version: CURRENT_CONFIG_VERSION,
        changed,
        original: text.to_owned(),
        migrated,
        diff,
    })
}

/// Applies the migration to `manifest_path` after validating the candidate config.
///
/// When changes are needed:
/// 1. The original file is saved to `backup_path` (default: `<manifest_path>.bak`).
/// 2. The migrated text is written to a sibling temp file, synced, and atomically renamed
///    into place so a write failure leaves the original file intact and usable.
///
/// Running this twice on an already-migrated file is a no-op (`changed == false`, no backup written).
pub fn apply_migration(manifest_path: &Path, backup_path: Option<&Path>) -> Result<MigrateReport> {
    let text = fs::read_to_string(manifest_path)
        .with_context(|| format!("读取配置文件失败：{}", manifest_path.display()))?;
    let plan = plan_migration(&text)?;
    if !plan.changed {
        return Ok(MigrateReport {
            plan,
            backup_path: None,
        });
    }

    let backup = backup_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_backup_path(manifest_path));

    // Write backup of original content before modifying the target file.
    atomic_write(&backup, text.as_bytes())
        .with_context(|| format!("写入备份文件失败：{}", backup.display()))?;

    // Atomically replace the target manifest; original remains intact on any failure.
    atomic_write(manifest_path, plan.migrated.as_bytes())
        .with_context(|| format!("写入迁移配置失败：{}（原文件未损坏，备份位于 {}）", manifest_path.display(), backup.display()))?;

    Ok(MigrateReport {
        plan,
        backup_path: Some(backup),
    })
}

/// Restores `manifest_path` from `backup_path` (default: `<manifest_path>.bak`).
pub fn restore_backup(manifest_path: &Path, backup_path: Option<&Path>) -> Result<PathBuf> {
    let backup = backup_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_backup_path(manifest_path));
    ensure!(
        backup.is_file(),
        "未找到备份文件：{}",
        backup.display()
    );
    let content = fs::read(&backup)
        .with_context(|| format!("读取备份文件失败：{}", backup.display()))?;
    atomic_write(manifest_path, &content)
        .with_context(|| format!("从备份恢复失败：{}", manifest_path.display()))?;
    Ok(backup)
}

fn find_top_level_config_version(text: &str) -> Result<Option<(usize, u32)>> {
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Stop scanning top-level keys at the first TOML table header.
        if trimmed.starts_with('[') {
            break;
        }
        if let Some((key, rest)) = trimmed.split_once('=')
            && key.trim() == "config_version"
        {
            let value_part = rest.split('#').next().unwrap_or("").trim();
            let parsed = value_part.parse::<u32>().with_context(|| {
                format!("第 {} 行 config_version 不是有效的非负整数：`{value_part}`", idx + 1)
            })?;
            return Ok(Some((idx, parsed)));
        }
    }
    Ok(None)
}

fn replace_config_version_line(text: &str, target_idx: usize, new_version: u32) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for (idx, chunk) in text.split_inclusive('\n').enumerate() {
        if idx == target_idx {
            let (body, ending) = split_line_ending(chunk);
            if let Some(eq_pos) = body.find('=') {
                let prefix = &body[..=eq_pos];
                let after_eq = &body[eq_pos + 1..];
                let comment_part = after_eq
                    .find('#')
                    .map(|c| &after_eq[c..])
                    .unwrap_or("");
                out.push_str(prefix);
                out.push(' ');
                out.push_str(&new_version.to_string());
                if !comment_part.is_empty() {
                    out.push(' ');
                    out.push_str(comment_part);
                }
                out.push_str(ending);
                continue;
            }
        }
        out.push_str(chunk);
    }
    // Handle file without trailing newline when target_idx is the last line.
    if !text.ends_with('\n') && text.lines().count() == target_idx + 1 {
        let last_start = text.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let body = &text[last_start..];
        if let Some(eq_pos) = body.find('=') {
            let replaced = {
                let mut s = String::new();
                s.push_str(&text[..last_start]);
                s.push_str(&body[..=eq_pos]);
                s.push(' ');
                s.push_str(&new_version.to_string());
                let after_eq = &body[eq_pos + 1..];
                if let Some(c) = after_eq.find('#') {
                    s.push(' ');
                    s.push_str(&after_eq[c..]);
                }
                s
            };
            return replaced;
        }
    }
    out
}

fn insert_config_version(text: &str, new_version: u32, eol: &str) -> String {
    let header_line = format!("config_version = {new_version}{eol}");
    let mut insert_at = 0usize;
    for chunk in text.split_inclusive('\n') {
        let trimmed = chunk.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            insert_at += chunk.len();
        } else {
            break;
        }
    }
    let mut out = String::with_capacity(text.len() + header_line.len());
    out.push_str(&text[..insert_at]);
    out.push_str(&header_line);
    out.push_str(&text[insert_at..]);
    out
}

fn split_line_ending(chunk: &str) -> (&str, &str) {
    if let Some(stripped) = chunk.strip_suffix("\r\n") {
        (stripped, "\r\n")
    } else if let Some(stripped) = chunk.strip_suffix('\n') {
        (stripped, "\n")
    } else {
        (chunk, "")
    }
}

/// Validates known `Project` fields in `candidate` while allowing custom user TOML sections.
fn validate_candidate_toml(candidate: &str) -> Result<()> {
    let value: toml::Value = toml::from_str(candidate).context("候选配置不是合法的 TOML")?;
    let table = value
        .as_table()
        .context("候选配置根节点必须是 TOML 表")?;

    let board = table
        .get("board")
        .and_then(|v| v.as_str())
        .context("候选配置缺少字符串字段 `board`")?
        .to_owned();
    let monitor_baud = table
        .get("monitor_baud")
        .and_then(|v| v.as_integer())
        .context("候选配置缺少整数字段 `monitor_baud`")?;
    ensure!(monitor_baud > 0, "monitor_baud must be positive");
    let monitor_baud = u32::try_from(monitor_baud).context("monitor_baud 超出 u32 范围")?;

    let render = if let Some(r) = table.get("render") {
        Some(r.clone().try_into::<RenderConfig>().context("候选配置 [render] 段无效")?)
    } else {
        None
    };

    let config_version = match table.get("config_version") {
        Some(v) => {
            let n = v
                .as_integer()
                .context("候选配置 `config_version` 必须是整数")?;
            Some(u32::try_from(n).context("候选配置 `config_version` 超出 u32 范围")?)
        }
        None => None,
    };

    let project = Project {
        display: None,
        pins: None,
        board,
        monitor_baud,
        render,
    };
    project.validate()?;
    if let Some(ref r) = project.render {
        r.validate(BoardCapabilities::for_board(&project.board).as_ref())?;
    }
    Ok(())
}

fn simple_diff(old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut out = String::new();
    let mut i = 0usize;
    let mut j = 0usize;
    while i < old_lines.len() || j < new_lines.len() {
        match (old_lines.get(i), new_lines.get(j)) {
            (Some(a), Some(b)) if a == b => {
                i += 1;
                j += 1;
            }
            (Some(a), Some(b)) => {
                // Single-line insertion check (look ahead 1).
                if new_lines.get(j + 1) == Some(a) {
                    out.push_str(&format!("+ {b}\n"));
                    j += 1;
                } else if old_lines.get(i + 1) == Some(b) {
                    out.push_str(&format!("- {a}\n"));
                    i += 1;
                } else {
                    out.push_str(&format!("- {a}\n"));
                    out.push_str(&format!("+ {b}\n"));
                    i += 1;
                    j += 1;
                }
            }
            (Some(a), None) => {
                out.push_str(&format!("- {a}\n"));
                i += 1;
            }
            (None, Some(b)) => {
                out.push_str(&format!("+ {b}\n"));
                j += 1;
            }
            (None, None) => break,
        }
    }
    out
}

fn atomic_write(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("mio.toml");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));

    let write_res = (|| -> Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, target)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn migrates_legacy_manifest_preserving_comments_and_custom_sections() {
        let legacy = "\
# 项目配置注释
board = \"esp32-c3-devkitm-1\"
monitor_baud = 115200

# 自定义用户段
[custom.meta]
owner = \"ravomio\"
note = \"keep me\"
";
        let plan = plan_migration(legacy).unwrap();
        assert_eq!(plan.from_version, 0);
        assert_eq!(plan.to_version, CURRENT_CONFIG_VERSION);
        assert!(plan.changed);
        assert!(plan.migrated.contains("config_version = 1\n"));
        assert!(plan.migrated.contains("# 项目配置注释"));
        assert!(plan.migrated.contains("# 自定义用户段"));
        assert!(plan.migrated.contains("[custom.meta]"));
        assert!(plan.migrated.contains("owner = \"ravomio\""));
        assert!(plan.diff.contains("+ config_version = 1"));
    }

    #[test]
    fn migration_is_idempotent() {
        let legacy = "board = \"esp32-c3-devkitm-1\"\nmonitor_baud = 115200\n";
        let first = plan_migration(legacy).unwrap();
        assert!(first.changed);

        let second = plan_migration(&first.migrated).unwrap();
        assert!(!second.changed);
        assert_eq!(second.migrated, first.migrated);
        assert!(second.diff.is_empty());
    }

    #[test]
    fn rejects_unknown_future_version_without_downgrade() {
        let future = "config_version = 99\nboard = \"esp32-c3-devkitm-1\"\nmonitor_baud = 115200\n";
        let err = plan_migration(future).unwrap_err();
        assert!(err.to_string().contains("v99"));
        assert!(err.to_string().contains("拒绝降级"));
    }

    #[test]
    fn rejects_invalid_candidate_config() {
        let invalid = "board = \"unknown-board\"\nmonitor_baud = 115200\n";
        let err = plan_migration(invalid).unwrap_err();
        assert!(err.to_string().contains("Only esp32-c3-devkitm-1 is supported"));
    }

    #[test]
    fn apply_creates_backup_and_restore_recovers_original() {
        let dir = tempdir().unwrap();
        let manifest = dir.path().join("mio.toml");
        let original = "# header\nboard = \"esp32-c3-devkitm-1\"\nmonitor_baud = 115200\n";
        fs::write(&manifest, original).unwrap();

        let report = apply_migration(&manifest, None).unwrap();
        assert!(report.plan.changed);
        let backup = report.backup_path.expect("backup should be created");
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
        assert!(fs::read_to_string(&manifest).unwrap().contains("config_version = 1"));

        // Second apply is a no-op.
        let report2 = apply_migration(&manifest, None).unwrap();
        assert!(!report2.plan.changed);
        assert!(report2.backup_path.is_none());

        // Restore brings back the exact original bytes.
        restore_backup(&manifest, None).unwrap();
        assert_eq!(fs::read_to_string(&manifest).unwrap(), original);
    }

    #[test]
    fn failed_write_leaves_original_usable() {
        let dir = tempdir().unwrap();
        let manifest = dir.path().join("mio.toml");
        let original = "board = \"esp32-c3-devkitm-1\"\nmonitor_baud = 115200\n";
        fs::write(&manifest, original).unwrap();

        // Force backup path to be a directory so writing backup fails before touching manifest.
        let bad_backup = dir.path().join("is-a-dir");
        fs::create_dir(&bad_backup).unwrap();

        let err = apply_migration(&manifest, Some(&bad_backup)).unwrap_err();
        assert!(err.to_string().contains("写入备份文件失败"));
        assert_eq!(fs::read_to_string(&manifest).unwrap(), original);
    }
}
