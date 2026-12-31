use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetOwnership {
    Project,
    SharedExternal,
    OtherProject,
    ExternalSymlink,
    Missing,
}

impl TargetOwnership {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Project => "当前工程",
            Self::SharedExternal => "共享/外部目录",
            Self::OtherProject => "其他工程目录",
            Self::ExternalSymlink => "外部符号链接",
            Self::Missing => "不存在",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanPlan {
    pub project_root: PathBuf,
    pub target_path: PathBuf,
    pub canonical_path: Option<PathBuf>,
    pub exists: bool,
    pub is_symlink: bool,
    pub symlink_target: Option<PathBuf>,
    pub ownership: TargetOwnership,
    pub is_shared: bool,
    pub package: Option<String>,
    pub estimated_bytes: u64,
    pub dry_run: bool,
}

impl CleanPlan {
    pub fn requires_confirmation(&self) -> bool {
        !self.dry_run && self.exists && self.is_shared && self.package.is_none()
    }
}

pub fn resolve_target_dir(project_root: &Path, cargo_target_dir: Option<&Path>) -> PathBuf {
    match cargo_target_dir {
        Some(dir) if dir.is_absolute() => dir.to_path_buf(),
        Some(dir) => project_root.join(dir),
        None => project_root.join("target"),
    }
}

pub fn dir_size_no_follow(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| dir_size_no_follow(&entry.path()))
        .sum()
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

pub fn inspect_clean_plan(
    project_root: &Path,
    cargo_target_dir: Option<&Path>,
    package: Option<String>,
    dry_run: bool,
) -> CleanPlan {
    let canonical_root = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let target_path = resolve_target_dir(project_root, cargo_target_dir);

    let sym_meta = fs::symlink_metadata(&target_path).ok();
    let is_symlink = sym_meta
        .as_ref()
        .is_some_and(|m| m.file_type().is_symlink());
    let symlink_target = if is_symlink {
        fs::read_link(&target_path).ok()
    } else {
        None
    };

    let canonical_path = fs::canonicalize(&target_path).ok();
    let exists = sym_meta.is_some();

    let (ownership, is_shared) = if !exists {
        (TargetOwnership::Missing, false)
    } else if let Some(ref canon) = canonical_path {
        if canon.starts_with(&canonical_root) {
            (TargetOwnership::Project, false)
        } else if is_symlink {
            (TargetOwnership::ExternalSymlink, true)
        } else if canon
            .parent()
            .is_some_and(|p| p.join("Cargo.toml").is_file() && p != canonical_root)
        {
            (TargetOwnership::OtherProject, true)
        } else {
            (TargetOwnership::SharedExternal, true)
        }
    } else if is_symlink {
        // Broken symlink pointing somewhere unreadable/missing
        (TargetOwnership::ExternalSymlink, true)
    } else {
        (TargetOwnership::Missing, false)
    };

    let estimated_bytes = if exists {
        if let Some(ref canon) = canonical_path {
            dir_size_no_follow(canon)
        } else {
            0
        }
    } else {
        0
    };

    CleanPlan {
        project_root: canonical_root,
        target_path,
        canonical_path,
        exists,
        is_symlink,
        symlink_target,
        ownership,
        is_shared,
        package,
        estimated_bytes,
        dry_run,
    }
}

pub fn print_clean_plan(plan: &CleanPlan) {
    let mode = if plan.dry_run { "预览（不删除）" } else { "清理" };
    println!("构建目录{mode}：");
    println!("  路径: {}", plan.target_path.display());
    if let Some(ref canon) = plan.canonical_path
        && canon != &plan.target_path
    {
        println!("  实际指向: {}", canon.display());
    }
    if let Some(ref link_target) = plan.symlink_target {
        println!("  符号链接: {}", link_target.display());
    }
    println!("  归属: {}", plan.ownership.label());
    if let Some(ref pkg) = plan.package {
        println!("  范围: 仅包 `{pkg}`");
    } else {
        println!("  范围: 整个 target 目录");
    }
    println!("  空间估算: {}", format_bytes(plan.estimated_bytes));
    if plan.is_shared && plan.dry_run {
        println!("  提示: 检测到共享或外部构建目录；实际清理需指定 `--allow-shared` 或 `-p <pkg>`。");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn missing_target_is_safe_and_zero_bytes() {
        let dir = tempdir().unwrap();
        let plan = inspect_clean_plan(dir.path(), None, None, true);
        assert!(!plan.exists);
        assert_eq!(plan.ownership, TargetOwnership::Missing);
        assert!(!plan.is_shared);
        assert_eq!(plan.estimated_bytes, 0);
        assert!(!plan.requires_confirmation());
    }

    #[test]
    fn local_target_belongs_to_project() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("artifact.bin"), vec![0u8; 2048]).unwrap();

        let plan = inspect_clean_plan(dir.path(), None, None, false);
        assert!(plan.exists);
        assert_eq!(plan.ownership, TargetOwnership::Project);
        assert!(!plan.is_shared);
        assert_eq!(plan.estimated_bytes, 2048);
        assert!(!plan.requires_confirmation());
    }

    #[test]
    fn shared_cargo_target_dir_requires_confirmation() {
        let proj_a = tempdir().unwrap();
        let shared = tempdir().unwrap();
        fs::write(shared.path().join("shared.rlib"), vec![1u8; 1024]).unwrap();

        let dry_plan = inspect_clean_plan(proj_a.path(), Some(shared.path()), None, true);
        assert!(dry_plan.exists);
        assert_eq!(dry_plan.ownership, TargetOwnership::SharedExternal);
        assert!(dry_plan.is_shared);
        assert!(!dry_plan.requires_confirmation());
        assert_eq!(dry_plan.estimated_bytes, 1024);

        let real_plan = inspect_clean_plan(proj_a.path(), Some(shared.path()), None, false);
        assert!(real_plan.requires_confirmation());

        // Scoped to a package does not require full shared-dir confirmation
        let pkg_plan = inspect_clean_plan(
            proj_a.path(),
            Some(shared.path()),
            Some("app".to_string()),
            false,
        );
        assert!(!pkg_plan.requires_confirmation());
        // Dry-run never deletes files
        assert!(shared.path().join("shared.rlib").exists());
    }

    #[test]
    fn target_inside_other_project_is_detected() {
        let proj_a = tempdir().unwrap();
        let proj_b = tempdir().unwrap();
        fs::write(proj_b.path().join("Cargo.toml"), "[package]\nname = \"b\"\n").unwrap();
        let target_b = proj_b.path().join("target");
        fs::create_dir_all(&target_b).unwrap();
        fs::write(target_b.join("out.elf"), vec![2u8; 512]).unwrap();

        let plan = inspect_clean_plan(proj_a.path(), Some(&target_b), None, false);
        assert_eq!(plan.ownership, TargetOwnership::OtherProject);
        assert!(plan.is_shared);
        assert!(plan.requires_confirmation());
        assert_eq!(plan.estimated_bytes, 512);
    }

    #[cfg(unix)]
    #[test]
    fn external_symlink_target_is_detected() {
        use std::os::unix::fs::symlink;

        let proj = tempdir().unwrap();
        let external = tempdir().unwrap();
        fs::write(external.path().join("cache.o"), vec![3u8; 256]).unwrap();
        symlink(external.path(), proj.path().join("target")).unwrap();

        let plan = inspect_clean_plan(proj.path(), None, None, false);
        assert!(plan.is_symlink);
        assert_eq!(plan.ownership, TargetOwnership::ExternalSymlink);
        assert!(plan.is_shared);
        assert!(plan.requires_confirmation());
        assert_eq!(plan.estimated_bytes, 256);
    }
}
