use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub mod int01;

pub const BOARD: &str = "esp32-c3-devkitm-1";
pub const TARGET: &str = "riscv32imc-unknown-none-elf";

/// Static rendering tier selected in `mio.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RenderTierKind {
    /// Profile A: low-RAM software strip rendering (`StripBuffer` + `DisplaySink`).
    LowRamStrip,
    /// Profile A: ultra-low-RAM 1-bit monochrome vertical-page rendering (`MonoPageBuffer`).
    LowRamMonoPage,
    /// Profile B: 2.5D hardware blitter + PSRAM + ping-pong async DMA (`AccelDmaBackend`).
    AccelPsramDma,
}

/// Hardware capability bounds for a supported target board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardCapabilities {
    pub board: &'static str,
    pub max_sram_bytes: usize,
    pub max_psram_bytes: usize,
    pub supports_hw_2d: bool,
    pub supports_async_dma: bool,
}

impl BoardCapabilities {
    /// Returns known hardware capability bounds for `board`, if registered.
    pub const fn for_board(board: &str) -> Option<Self> {
        if matches_str(board, BOARD) {
            Some(Self {
                board: BOARD,
                max_sram_bytes: 400 * 1024,
                max_psram_bytes: 0,
                supports_hw_2d: false,
                supports_async_dma: true,
            })
        } else {
            None
        }
    }
}

const fn matches_str(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Declared rendering capability and static buffer budget in `mio.toml` (`[render]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenderConfig {
    pub tier: RenderTierKind,
    pub sram_budget_bytes: usize,
    #[serde(default)]
    pub psram_bytes: usize,
    #[serde(default)]
    pub hw_2d: bool,
    #[serde(default)]
    pub async_dma: bool,
    pub strip_buffer_bytes: usize,
}

impl RenderConfig {
    /// Validates static buffer budget and hardware capability bounds.
    pub fn validate(&self, board_caps: Option<&BoardCapabilities>) -> Result<()> {
        ensure!(
            self.sram_budget_bytes > 0,
            "render.sram_budget_bytes must be positive"
        );
        ensure!(
            self.strip_buffer_bytes > 0,
            "render.strip_buffer_bytes must be positive"
        );

        if let Some(caps) = board_caps {
            ensure!(
                self.sram_budget_bytes <= caps.max_sram_bytes,
                "render.sram_budget_bytes ({}) exceeds board `{}` SRAM limit ({})",
                self.sram_budget_bytes,
                caps.board,
                caps.max_sram_bytes
            );
            ensure!(
                self.psram_bytes <= caps.max_psram_bytes,
                "render.psram_bytes ({}) exceeds board `{}` PSRAM limit ({})",
                self.psram_bytes,
                caps.board,
                caps.max_psram_bytes
            );
            if self.hw_2d {
                ensure!(
                    caps.supports_hw_2d,
                    "board `{}` does not support 2D hardware blitter acceleration",
                    caps.board
                );
            }
            if self.async_dma {
                ensure!(
                    caps.supports_async_dma,
                    "board `{}` does not support async DMA display transfers",
                    caps.board
                );
            }
        }

        match self.tier {
            RenderTierKind::LowRamStrip | RenderTierKind::LowRamMonoPage => {
                ensure!(
                    !self.hw_2d && !self.async_dma,
                    "Profile A ({:?}) must not enable hw_2d or async_dma",
                    self.tier
                );
                ensure!(
                    self.psram_bytes == 0,
                    "Profile A ({:?}) requires psram_bytes == 0",
                    self.tier
                );
                ensure!(
                    self.strip_buffer_bytes <= self.sram_budget_bytes,
                    "static buffer budget exceeded: strip_buffer_bytes ({}) > sram_budget_bytes ({})",
                    self.strip_buffer_bytes,
                    self.sram_budget_bytes
                );
            }
            RenderTierKind::AccelPsramDma => {
                ensure!(
                    self.hw_2d && self.async_dma,
                    "Profile B (accel-psram-dma) requires hw_2d = true and async_dma = true"
                );
                let total = self.sram_budget_bytes.saturating_add(self.psram_bytes);
                ensure!(
                    self.strip_buffer_bytes <= total,
                    "static buffer budget exceeded: strip_buffer_bytes ({}) > total budget ({})",
                    self.strip_buffer_bytes,
                    total
                );
            }
        }

        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub board: String,
    pub monitor_baud: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render: Option<RenderConfig>,
}

impl Project {
    pub fn load() -> Result<Self> {
        let text = fs::read_to_string("mio.toml")
            .context("Run mio from a project root containing mio.toml")?;
        Self::from_toml_str(&text)
    }

    pub fn from_toml_str(text: &str) -> Result<Self> {
        let project: Self = toml::from_str(text).context("Invalid mio.toml")?;
        project.validate()?;
        Ok(project)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.board == BOARD, "Only {BOARD} is supported");
        ensure!(self.monitor_baud > 0, "monitor_baud must be positive");
        if let Some(render) = &self.render {
            render.validate(BoardCapabilities::for_board(&self.board).as_ref())?;
        }
        Ok(())
    }
}

pub fn validate_scaffold_target(dir: &Path, board: &str, init: bool) -> Result<String> {
    ensure!(
        board == BOARD,
        "不支持开发板 `{board}`（当前仅支持 `{BOARD}`）"
    );
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("需要有效的项目目录名称")?;
    ensure!(
        name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "项目目录名 `{name}` 需以英文字母开头，且仅包含 ASCII 字母、数字、`-` 或 `_`"
    );
    if init {
        ensure!(
            fs::read_dir(dir)?.next().is_none(),
            "当前目录 {} 非空；`mio init` 仅允许空目录（已有文件未修改）",
            dir.display()
        );
    } else {
        ensure!(
            !dir.exists(),
            "目标路径 {} 已存在（已有文件未修改）",
            dir.display()
        );
        if let Some(parent) = dir.parent()
            && !parent.as_os_str().is_empty()
        {
            ensure!(
                parent.is_dir(),
                "父目录 {} 不存在",
                parent.display()
            );
        }
    }
    Ok(name.to_owned())
}

struct ScaffoldLedger {
    created_files: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
    committed: bool,
}

impl ScaffoldLedger {
    fn new() -> Self {
        Self {
            created_files: Vec::new(),
            created_dirs: Vec::new(),
            committed: false,
        }
    }

    fn create_dir(&mut self, path: &Path) -> Result<()> {
        fs::create_dir(path)?;
        self.created_dirs.push(path.to_path_buf());
        Ok(())
    }

    fn create_dir_all(&mut self, path: &Path) -> Result<()> {
        let mut missing = Vec::new();
        let mut cur = Some(path);
        while let Some(p) = cur {
            if p.exists() {
                break;
            }
            missing.push(p.to_path_buf());
            cur = p.parent().filter(|parent| !parent.as_os_str().is_empty());
        }
        for dir in missing.into_iter().rev() {
            self.create_dir(&dir)?;
        }
        Ok(())
    }

    fn write_new_file(&mut self, path: &Path, data: &[u8]) -> Result<()> {
        use std::io::Write;
        let mut file = fs::File::create_new(path)?;
        self.created_files.push(path.to_path_buf());
        file.write_all(data)?;
        Ok(())
    }

    fn commit(mut self) {
        self.committed = true;
    }

    fn rollback(&mut self) {
        for path in self.created_files.drain(..).rev() {
            let _ = fs::remove_file(path);
        }
        for path in self.created_dirs.drain(..).rev() {
            let _ = fs::remove_dir(path);
        }
    }
}

impl Drop for ScaffoldLedger {
    fn drop(&mut self) {
        if !self.committed {
            self.rollback();
        }
    }
}

pub fn scaffold(dir: &Path, board: String, init: bool, ui: bool) -> Result<()> {
    scaffold_with_injector(dir, board, init, ui, |_| Ok(()))
}

fn scaffold_with_injector(
    dir: &Path,
    board: String,
    init: bool,
    ui: bool,
    mut fail_at: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let name = validate_scaffold_target(dir, &board, init)?;
    let config = toml::to_string(&Project {
        board,
        monitor_baud: 115200,
        render: None,
    })?;
    let mut ledger = ScaffoldLedger::new();
    if !init {
        ledger
            .create_dir(dir)
            .with_context(|| format!("无法创建项目目录 {}；目标路径必须不存在", dir.display()))?;
    }
    write_scaffold_files_with_ledger(dir, &name, config, ui, &mut ledger, &mut fail_at)
        .with_context(|| format!("写入工程中断，已自动清理本次新增文件与目录：{}", dir.display()))?;
    ledger.commit();
    Ok(())
}

fn write_scaffold_files_with_ledger(
    dir: &Path,
    name: &str,
    config: String,
    ui: bool,
    ledger: &mut ScaffoldLedger,
    fail_at: &mut impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    ledger.create_dir(&dir.join("src"))?;
    ledger.create_dir(&dir.join(".cargo"))?;
    let mut manifest = include_str!("../template/manifest.toml").replace("@name@", name);
    if ui {
        manifest
            .push_str("exclude = [\"runtime\"]\n\n[dependencies.ravomio-ui]\npath = \"runtime/crates/ui\"\n\n[dependencies.ravomio-hal]\npath = \"runtime/crates/hal\"\n\n[dependencies.embedded-hal]\nversion = \"1\"\noptional = true\n\n[features]\ncatcat = [\"dep:embedded-hal\"]\n");
    }
    let mut files: Vec<(&str, String)> = vec![
        ("mio.toml", config),
        ("Cargo.toml", manifest),
        (
            "src/main.rs",
            if ui {
                include_str!("../template/dashboard.rs")
            } else {
                include_str!("../template/main.rs")
            }
            .into(),
        ),
        (
            ".cargo/config.toml",
            format!(
                "[build]\ntarget = \"{TARGET}\"\n\n[target.{TARGET}]\nrustflags = [\"-C\", \"link-arg=-Tlinkall.x\"]\n"
            ),
        ),
        (".gitignore", "target/\n".into()),
    ];
    if ui {
        ledger.create_dir(&dir.join("preview"))?;
        let runtime: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/runtime.rs"));
        for &(path, source) in runtime {
            fail_at(path)?;
            let dest = dir.join(path);
            ledger.create_dir_all(dest.parent().unwrap())?;
            ledger.write_new_file(&dest, source.as_bytes())?;
        }
        let mut workspace: toml::Table = toml::from_str(include_str!("../../../Cargo.toml"))?;
        workspace["workspace"]["members"] = toml::Value::try_from(["crates/*"])?;
        files.extend([
            ("runtime/Cargo.toml", toml::to_string(&workspace)?),
            ("src/view.rs", include_str!("../template/view.rs").into()),
            (
                "src/catcat.rs",
                include_str!("../template/catcat.rs").into(),
            ),
            ("src/model.rs", include_str!("../template/model.rs").into()),
            (
                "preview/Cargo.toml",
                include_str!("../template/preview.toml").into(),
            ),
            ("preview/sim.rs", include_str!("../template/sim.rs").into()),
            (
                "preview/main.rs",
                include_str!("../template/preview.rs").into(),
            ),
        ]);
    }
    for (path, data) in files {
        fail_at(path)?;
        ledger.write_new_file(&dir.join(path), data.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_without_render_section_remains_valid() {
        let toml = r#"
board = "esp32-c3-devkitm-1"
monitor_baud = 115200
"#;
        let project = Project::from_toml_str(toml).unwrap();
        assert!(project.render.is_none());
    }

    #[test]
    fn profile_a_low_ram_budget_validated_on_parse() {
        let valid_toml = r#"
board = "esp32-c3-devkitm-1"
monitor_baud = 115200

[render]
tier = "low-ram-strip"
sram_budget_bytes = 4096
strip_buffer_bytes = 2272
"#;
        let project = Project::from_toml_str(valid_toml).unwrap();
        let render = project.render.unwrap();
        assert_eq!(render.tier, RenderTierKind::LowRamStrip);
        assert_eq!(render.strip_buffer_bytes, 2272);

        let overflow_toml = r#"
board = "esp32-c3-devkitm-1"
monitor_baud = 115200

[render]
tier = "low-ram-strip"
sram_budget_bytes = 2048
strip_buffer_bytes = 2272
"#;
        assert!(Project::from_toml_str(overflow_toml).is_err());
    }

    #[test]
    fn board_capability_bounds_reject_unsupported_hw_2d_and_psram() {
        let unsupported_hw = r#"
board = "esp32-c3-devkitm-1"
monitor_baud = 115200

[render]
tier = "accel-psram-dma"
sram_budget_bytes = 16384
psram_bytes = 2097152
hw_2d = true
async_dma = true
strip_buffer_bytes = 9088
"#;
        assert!(Project::from_toml_str(unsupported_hw).is_err());

        // Custom board with 2.5D GPU + PSRAM passes RenderConfig::validate
        let custom_caps = BoardCapabilities {
            board: "stm32h7-psram",
            max_sram_bytes: 512 * 1024,
            max_psram_bytes: 8 * 1024 * 1024,
            supports_hw_2d: true,
            supports_async_dma: true,
        };
        let cfg = RenderConfig {
            tier: RenderTierKind::AccelPsramDma,
            sram_budget_bytes: 32 * 1024,
            psram_bytes: 2 * 1024 * 1024,
            hw_2d: true,
            async_dma: true,
            strip_buffer_bytes: 64 * 1024,
        };
        assert!(cfg.validate(Some(&custom_caps)).is_ok());
    }

    #[test]
    fn ui_scaffold_includes_anti_jank_runtime_template() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("demo_ui");
        scaffold(&project_dir, BOARD.into(), false, true).unwrap();

        assert!(
            project_dir
                .join("runtime/crates/hal/src/runtime.rs")
                .is_file(),
            "embedded runtime must include ravomio-hal runtime.rs"
        );

        let manifest = fs::read_to_string(project_dir.join("Cargo.toml")).unwrap();
        assert!(manifest.contains("[dependencies.ravomio-hal]"));
        assert!(manifest.contains("path = \"runtime/crates/hal\""));

        let main_rs = fs::read_to_string(project_dir.join("src/main.rs")).unwrap();
        assert!(main_rs.contains("DeferredPersist"));
        assert!(main_rs.contains("FramePacer"));
        assert!(main_rs.contains("避坑检查清单"));

        let catcat_rs = fs::read_to_string(project_dir.join("src/catcat.rs")).unwrap();
        assert!(catcat_rs.contains("DeferredPersist"));
        assert!(catcat_rs.contains("PwmFadeState"));
        assert!(catcat_rs.contains("FramePacer"));
        assert!(catcat_rs.contains("避坑检查清单"));
    }

    #[test]
    fn scaffold_new_rolls_back_on_write_failure_and_allows_retry() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("demo_new");

        for stage in ["Cargo.toml", "src/main.rs", ".cargo/config.toml"] {
            let err = scaffold_with_injector(&project_dir, BOARD.into(), false, false, |path| {
                if path == stage {
                    anyhow::bail!("injected failure at {path}");
                }
                Ok(())
            })
            .unwrap_err();
            assert!(err.to_string().contains("已自动清理"));
            assert!(
                !project_dir.exists(),
                "failed `new` at {stage} must remove newly created directory"
            );
        }

        // Retry succeeds cleanly after rollback
        scaffold(&project_dir, BOARD.into(), false, false).unwrap();
        assert!(project_dir.join("mio.toml").is_file());
        assert!(project_dir.join("src/main.rs").is_file());
    }

    #[test]
    fn scaffold_init_rolls_back_only_created_entries_and_preserves_existing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("demo_init");
        fs::create_dir(&project_dir).unwrap();

        let err = scaffold_with_injector(&project_dir, BOARD.into(), true, true, |path| {
            if path == "src/view.rs" {
                anyhow::bail!("injected failure at {path}");
            }
            Ok(())
        })
        .unwrap_err();
        assert!(err.to_string().contains("已自动清理"));
        assert!(project_dir.is_dir(), "existing dir for `init` must remain");
        assert!(
            fs::read_dir(&project_dir).unwrap().next().is_none(),
            "all newly created files and subdirs must be removed"
        );

        // Retry succeeds cleanly
        scaffold(&project_dir, BOARD.into(), true, true).unwrap();
        assert!(project_dir.join("src/view.rs").is_file());
    }

    #[test]
    fn scaffold_conflict_preserves_user_file_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("demo_conflict");
        fs::create_dir(&project_dir).unwrap();
        let user_file = project_dir.join("mio.toml");
        let original = b"user-owned-bytes\x00\xff";
        fs::write(&user_file, original).unwrap();

        assert!(scaffold(&project_dir, BOARD.into(), true, false).is_err());
        assert_eq!(fs::read(&user_file).unwrap(), original);
    }
}
