mod clean;
mod cleanup;
mod log_filter;
mod monitor_log;
mod monitor;
mod device;
mod explain;
mod terminal;
mod timings;

use anyhow::{Context, Result, anyhow, bail, ensure};
use cargo_metadata::Message;
use clap::{Args, Parser, Subcommand};
use ravomio_core::{BOARD, Project, TARGET, scaffold, validate_scaffold_target};
use serde::Serialize;
use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};
use terminal::{SelectOption, StepOutcome};

const AFTER_HELP: &str = "\
任务分组：
  建工程
    mio new [path] [--ui]   创建工程（交互终端省略 path 可启动引导向导）
    mio init                在当前空目录初始化串口固件工程

  看界面（不访问烧录器、不写设备）
    mio preview             使用主机目标打开桌面界面预览
    mio sim [--speed N]     使用受控虚拟时钟模拟应用状态

  构建与上板
    mio build               仅交叉编译并输出唯一固件路径（不写入设备）
    mio flash               编译固件并写入目标设备
    mio run [--timings]     编译、写入设备，成功后进入串口监视（可选分阶段计时）
    mio monitor             仅打开串口监视（不重新编译、不写入设备）

  排障与维护
    mio doctor [--json]     检查主机工具链与 RV32 编译目标
    mio explain [--save]    解释触发重编译的原因（可选保存基线快照）
    mio clean               清理 Cargo 构建产物（不删除工程源码）

退出码：
  0    执行成功
  非0  参数缺失、配置/构建/设备操作失败，或用户在确认前取消";

#[derive(Parser)]
#[command(
    name = "mio",
    version,
    about = "RavomIO · ESP32-C3 Rust 固件与桌面界面预览工具链",
    after_help = AFTER_HELP
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// 创建 ESP32-C3 工程（交互终端省略路径时启动向导）
    #[command(visible_alias = "n")]
    New {
        /// 目标工程目录（省略时在交互终端启动引导向导）
        path: Option<PathBuf>,
        /// 包含桌面预览、虚拟时钟模拟与共享界面模型
        #[arg(long)]
        ui: bool,
        /// 目标开发板标识
        #[arg(long, default_value = BOARD)]
        board: String,
    },
    /// 在当前空目录初始化串口固件工程
    #[command(visible_alias = "i")]
    Init {
        #[arg(long, default_value = BOARD)]
        board: String,
    },
    /// 打开当前工程的桌面界面预览（不接触设备）
    Preview,
    /// 在桌面窗口中以受控虚拟时钟模拟应用
    Sim {
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=100))]
        speed: u32,
    },
    /// 仅编译固件并输出唯一产物路径（不写入设备）
    #[command(visible_alias = "b")]
    Build {
        /// 启用 CATCAT ST7789 屏幕与实体按键特性
        #[arg(long)]
        catcat: bool,
        #[arg(long)]
        release: bool,
        /// 以带版本号的 JSON 文档输出构建结果
        #[arg(long)]
        json: bool,
    },
    /// 编译固件并写入目标设备
    #[command(visible_alias = "f")]
    Flash(Upload),
    /// 编译、写入目标设备并进入串口监视
    #[command(visible_alias = "r")]
    Run {
        #[command(flatten)]
        upload: Upload,
        /// 输出分阶段构建、烧录与首条输出耗时报告
        #[arg(long)]
        timings: bool,
        /// 等待首条应用输出的超时秒数（仅配合 --timings 使用）
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..))]
        timings_timeout: u64,
        /// 匹配首条应用输出的子串（默认匹配首条非引导/工具链日志行）
        #[arg(long)]
        expect: Option<String>,
        /// 以带版本号的 JSON 文档输出计时报告（配合 --timings 使用）
        #[arg(long)]
        json: bool,
    },
    /// 仅打开串口监视（不编译、不写入设备）
    #[command(visible_alias = "m")]
    Monitor {
        #[arg(short, long)]
        port: Option<String>,
        #[arg(short, long, value_parser = clap::value_parser!(u32).range(1..))]
        baud: Option<u32>,
    },
    /// 清理 Cargo 构建产物（保留工程源码）
    #[command(visible_alias = "c")]
    Clean,
    /// 检查主机工具链与编译目标（不会自动安装或修改系统）
    Doctor {
        /// 以带版本号的 JSON 文档输出检查结果
        #[arg(long)]
        json: bool,
    },
    /// 解释触发重编译的原因（对比 .mio/explain-snapshot.json 基线快照）
    Explain {
        /// 启用 CATCAT ST7789 屏幕与实体按键特性
        #[arg(long)]
        catcat: bool,
        #[arg(long)]
        release: bool,
        /// 将当前构建输入指纹保存为新的基线快照
        #[arg(long)]
        save: bool,
        /// 以带版本号的 JSON 文档输出诊断报告
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
struct Upload {
    /// 启用 CATCAT ST7789 屏幕与实体按键特性
    #[arg(long)]
    catcat: bool,
    #[arg(long)]
    release: bool,
    #[arg(short, long)]
    port: Option<String>,
    /// 烧录前用于校验应用镜像容量的本地分区表 TOML 路径（按需开启）
    #[arg(long)]
    partition_table: Option<PathBuf>,
    /// 配合 --partition-table 使用的目标应用分区名（默认 app）
    #[arg(long, default_value = "app")]
    partition: String,
}

#[derive(Debug)]
struct GuidedError {
    summary: String,
    details: Vec<String>,
    hint: Option<String>,
}

impl std::fmt::Display for GuidedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.summary)
    }
}

impl std::error::Error for GuidedError {}

#[derive(Debug)]
struct SilentExit;

impl std::fmt::Display for SilentExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "command failed")
    }
}

impl std::error::Error for SilentExit {}

#[derive(Serialize)]
struct DoctorCheck {
    name: String,
    group: &'static str,
    kind: &'static str,
    required: bool,
    ok: bool,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    remedy: Option<String>,
}

#[derive(Serialize)]
struct DoctorReport {
    schema_version: u32,
    command: &'static str,
    status: &'static str,
    healthy: bool,
    checks: Vec<DoctorCheck>,
    remedies: Vec<String>,
}

#[derive(Serialize)]
struct BuildReport {
    schema_version: u32,
    command: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    board: Option<String>,
    target: &'static str,
    profile: &'static str,
    catcat: bool,
    variant: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn load_project_guided() -> Result<Project> {
    Project::load().map_err(|err| {
        if !Path::new("mio.toml").is_file() {
            anyhow!(GuidedError {
                summary: "未找到 mio.toml：当前目录不是 RavomIO 工程根目录".into(),
                details: vec![err.to_string()],
                hint: Some("先进入工程目录，或执行 `mio new dashboard --ui` 创建新工程".into()),
            })
        } else {
            anyhow!(GuidedError {
                summary: format!("mio.toml 配置无效：{err:#}"),
                details: vec![format!("支持板卡：{BOARD}，monitor_baud 须为正整数。")],
                hint: Some("修正 mio.toml 字段后重试".into()),
            })
        }
    })
}

fn execute(cmd: &mut Command) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("无法启动外部命令 {cmd:?}"))?;
    ensure!(status.success(), "命令退出非零 {cmd:?}: {status}");
    Ok(())
}

#[derive(Debug)]
enum BuildError {
    CargoLaunch(String),
    CargoFailed(String),
    ArtifactCount(usize),
    StreamParse(String),
}

impl BuildError {
    fn stage(&self) -> &'static str {
        match self {
            Self::CargoLaunch(_) | Self::CargoFailed(_) => "cargo_build",
            Self::ArtifactCount(_) | Self::StreamParse(_) => "artifact_resolution",
        }
    }

    fn message(&self) -> String {
        match self {
            Self::CargoLaunch(e) => format!("无法启动 Cargo：{e}"),
            Self::CargoFailed(detail) => {
                if detail.is_empty() {
                    "Cargo 编译失败".into()
                } else {
                    format!("Cargo 编译失败：{detail}")
                }
            }
            Self::ArtifactCount(n) => {
                format!("期望唯一固件二进制产物，实际检测到 {n} 个")
            }
            Self::StreamParse(e) => format!("无法解析 Cargo 构建产物 JSON 流：{e}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BuildSpec {
    target: &'static str,
    release: bool,
    catcat: bool,
}

impl BuildSpec {
    fn new(release: bool, catcat: bool) -> Self {
        Self {
            target: TARGET,
            release,
            catcat,
        }
    }

    fn variant_id(self) -> String {
        let feature = if self.catcat { "catcat" } else { "default" };
        let profile = if self.release { "release" } else { "dev" };
        format!("{feature}-{profile}")
    }

    fn isolated_target_dir(self, base: &Path) -> PathBuf {
        base.join("mio").join(self.variant_id())
    }
}

fn base_target_dir() -> PathBuf {
    env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target"))
}

fn resolve_firmware_artifact(
    stdout: &[u8],
    spec: BuildSpec,
) -> std::result::Result<PathBuf, BuildError> {
    let mut images = Vec::new();
    for msg in Message::parse_stream(stdout) {
        let parsed = msg.map_err(|e| BuildError::StreamParse(e.to_string()))?;
        if let Message::CompilerArtifact(a) = parsed
            && a.target.is_bin()
            && a.features.iter().any(|f| f == "catcat") == spec.catcat
            && let Some(path) = a.executable
        {
            images.push(path.into_std_path_buf());
        }
    }
    if images.len() != 1 {
        return Err(BuildError::ArtifactCount(images.len()));
    }
    Ok(images.remove(0))
}

fn build_firmware(release: bool, catcat: bool, inherit_stderr: bool) -> std::result::Result<PathBuf, BuildError> {
    let spec = BuildSpec::new(release, catcat);
    let target_dir = spec.isolated_target_dir(&base_target_dir());
    let mut cargo = Command::new("cargo");
    cargo
        .args([
            "build",
            "--target",
            spec.target,
            "--message-format=json-render-diagnostics",
            "--target-dir",
        ])
        .arg(&target_dir);
    if spec.catcat {
        cargo.args(["--features", "catcat"]);
    }
    if spec.release {
        cargo.arg("--release");
    }
    if inherit_stderr {
        cargo.stderr(Stdio::inherit());
    } else {
        cargo.stderr(Stdio::piped());
    }
    let output = cargo
        .output()
        .map_err(|e| BuildError::CargoLaunch(e.to_string()))?;
    if !output.status.success() {
        let stderr_tail = String::from_utf8_lossy(&output.stderr)
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim()
            .to_owned();
        return Err(BuildError::CargoFailed(stderr_tail));
    }
    resolve_firmware_artifact(output.stdout.as_slice(), spec)
}

fn device(action: &str, port: Option<String>) -> Command {
    let mut cmd = Command::new("espflash");
    cmd.args([action, "--chip", "esp32c3"]);
    if let Some(p) = port {
        cmd.arg("--port").arg(p);
    }
    cmd
}

fn preflight_partition_check(opts: &Upload, image: &Path, quiet: bool) -> Result<()> {
    if let Some(table_path) = opts.partition_table.as_deref() {
        let report =
            ravomio_core::partition::check_image_file_fit(table_path, &opts.partition, image)?;
        if !quiet {
            println!("{}", ravomio_core::partition::format_fit_report(&report));
        }
    }
    Ok(())
}

fn upload(opts: Upload, monitor: bool) -> Result<()> {
    let project = load_project_guided()?;
    let image = build_firmware(opts.release, opts.catcat, true)
        .map_err(|e| anyhow!("{}", e.message()))?;
    preflight_partition_check(&opts, &image, false)?;
    let mut cmd = device("flash", opts.port);
    if monitor {
        cmd.args(["--monitor", "--monitor-baud"])
            .arg(project.monitor_baud.to_string());
    }
    execute(cmd.arg(image))
}

fn emit_timings_report(report: &timings::RunTimingsReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(report)?);
    } else {
        print!("{}", timings::format_human_report(report));
    }
    Ok(())
}

fn run_with_timings(
    opts: Upload,
    timeout_secs: u64,
    expect: Option<String>,
    json: bool,
) -> Result<()> {
    use std::time::{Duration, Instant};

    let total_start = Instant::now();
    let profile = if opts.release { "release" } else { "dev" };

    let cli_start = Instant::now();
    let project = match load_project_guided() {
        Ok(p) => p,
        Err(err) => {
            let cli_ms = cli_start.elapsed().as_millis() as u64;
            let report = timings::build_report(timings::TimingsInput {
                board: None,
                target: TARGET,
                profile,
                catcat: opts.catcat,
                total_ms: total_start.elapsed().as_millis() as u64,
                cli_ms: Some(cli_ms),
                cli_failed: true,
                build_ms: None,
                build_failed: false,
                flash_ms: None,
                flash_failed: false,
                boot: timings::BootOutcome::Skipped,
                error: Some(format!("{err:#}")),
            });
            emit_timings_report(&report, json)?;
            if json {
                bail!(SilentExit);
            }
            return Err(err);
        }
    };
    let cli_ms = Some(cli_start.elapsed().as_millis() as u64);

    let build_start = Instant::now();
    let image = match build_firmware(opts.release, opts.catcat, !json) {
        Ok(img) => img,
        Err(err) => {
            let build_ms = build_start.elapsed().as_millis() as u64;
            let msg = err.message();
            let report = timings::build_report(timings::TimingsInput {
                board: Some(project.board),
                target: TARGET,
                profile,
                catcat: opts.catcat,
                total_ms: total_start.elapsed().as_millis() as u64,
                cli_ms,
                cli_failed: false,
                build_ms: Some(build_ms),
                build_failed: true,
                flash_ms: None,
                flash_failed: false,
                boot: timings::BootOutcome::Skipped,
                error: Some(msg.clone()),
            });
            emit_timings_report(&report, json)?;
            if json {
                bail!(SilentExit);
            }
            bail!("{msg}");
        }
    };
    let build_ms = Some(build_start.elapsed().as_millis() as u64);

    if let Err(err) = preflight_partition_check(&opts, &image, json) {
        let report = timings::build_report(timings::TimingsInput {
            board: Some(project.board),
            target: TARGET,
            profile,
            catcat: opts.catcat,
            total_ms: total_start.elapsed().as_millis() as u64,
            cli_ms,
            cli_failed: false,
            build_ms,
            build_failed: false,
            flash_ms: None,
            flash_failed: true,
            boot: timings::BootOutcome::Skipped,
            error: Some(format!("{err:#}")),
        });
        emit_timings_report(&report, json)?;
        if json {
            bail!(SilentExit);
        }
        return Err(err);
    }

    let flash_start = Instant::now();
    let mut flash_cmd = device("flash", opts.port.clone());
    flash_cmd.arg(&image);
    let flash_res = if json {
        flash_cmd
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("无法启动外部命令 {flash_cmd:?}"))
            .and_then(|o| {
                if o.status.success() {
                    Ok(())
                } else {
                    let tail = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                    if tail.is_empty() {
                        bail!("espflash 烧录失败（{}）", o.status);
                    }
                    bail!("espflash 烧录失败（{}）：{tail}", o.status);
                }
            })
    } else {
        execute(&mut flash_cmd)
    };
    let flash_ms = Some(flash_start.elapsed().as_millis() as u64);
    if let Err(err) = flash_res {
        let report = timings::build_report(timings::TimingsInput {
            board: Some(project.board),
            target: TARGET,
            profile,
            catcat: opts.catcat,
            total_ms: total_start.elapsed().as_millis() as u64,
            cli_ms,
            cli_failed: false,
            build_ms,
            build_failed: false,
            flash_ms,
            flash_failed: true,
            boot: timings::BootOutcome::Skipped,
            error: Some(format!("{err:#}")),
        });
        emit_timings_report(&report, json)?;
        if json {
            bail!(SilentExit);
        }
        return Err(err);
    }

    let mut monitor_cmd = device("monitor", opts.port);
    monitor_cmd
        .arg("--monitor-baud")
        .arg(project.monitor_baud.to_string());
    let boot = timings::wait_for_first_output(
        &mut monitor_cmd,
        Duration::from_secs(timeout_secs),
        expect.as_deref(),
        !json,
    );

    let boot_err = match &boot {
        timings::BootOutcome::Matched { .. } => None,
        timings::BootOutcome::Timeout { timeout_secs } => Some(format!(
            "等待首条应用输出超时（{timeout_secs}s），已标记为 timeout（不补零）"
        )),
        timings::BootOutcome::Unmeasured { reason } => Some(reason.clone()),
        timings::BootOutcome::Skipped => Some("未启动串口监视".into()),
    };

    let report = timings::build_report(timings::TimingsInput {
        board: Some(project.board),
        target: TARGET,
        profile,
        catcat: opts.catcat,
        total_ms: total_start.elapsed().as_millis() as u64,
        cli_ms,
        cli_failed: false,
        build_ms,
        build_failed: false,
        flash_ms,
        flash_failed: false,
        boot,
        error: boot_err.clone(),
    });
    emit_timings_report(&report, json)?;

    if let Some(msg) = boot_err {
        if json {
            bail!(SilentExit);
        }
        return Err(anyhow!(GuidedError {
            summary: msg,
            details: vec!["请检查串口连接、波特率或使用 `--expect` / `--timings-timeout` 调整检测条件。".into()],
            hint: None,
        }));
    }
    Ok(())
}

const MSRV_MINOR: u32 = 89;

fn parse_tool_minor_version(output: &str) -> Option<(u32, u32)> {
    // Expects formats like "rustc 1.89.0 (...)" or "cargo 1.89.0 (...)"
    let ver = output.split_whitespace().nth(1)?;
    let mut parts = ver.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor_str = parts.next()?;
    let minor: u32 = minor_str.split('-').next()?.parse().ok()?;
    Some((major, minor))
}

fn check_tool(name: &str, group: &'static str, required: bool, remedy: &str, min_minor: Option<u32>) -> DoctorCheck {
    let out = Command::new(name).arg("--version").output();
    let (ok, detail, check_remedy) = match out {
        Ok(o) if o.status.success() => {
            let ver = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            if let Some(req_minor) = min_minor
                && let Some((major, minor)) = parse_tool_minor_version(&ver)
                && (major < 1 || (major == 1 && minor < req_minor))
            {
                let msg = format!("{ver} (below MSRV 1.{req_minor})");
                (
                    false,
                    msg,
                    Some(format!("升级工具链：rustup update stable（最低要求 1.{req_minor}）")),
                )
            } else {
                (true, if ver.is_empty() { "OK".into() } else { ver }, None)
            }
        }
        _ => (false, "missing or unavailable".into(), Some(remedy.to_owned())),
    };
    DoctorCheck {
        name: name.to_owned(),
        group,
        kind: "tool",
        required,
        ok,
        detail,
        remedy: check_remedy,
    }
}

fn run_doctor(json: bool) -> Result<()> {
    let mut checks = Vec::new();
    let mut remedies = Vec::new();

    for (tool, group, required, remedy, min_minor) in [
        ("cargo", "core", true, "通过 https://rustup.rs 安装 Rust 工具链（含 cargo）", Some(MSRV_MINOR)),
        ("rustc", "core", true, "通过 https://rustup.rs 安装 rustc 编译器", Some(MSRV_MINOR)),
        ("espflash", "core", true, "安装烧录工具：cargo install espflash", None),
        ("cc", "linker", false, "安装系统 C 链接器（如 gcc / clang）用于主机预览与 build.rs", None),
        ("fontconv", "assets", false, "安装字体转换工具：cargo install --path tools/fontconv", None),
    ] {
        let c = check_tool(tool, group, required, remedy, min_minor);
        if c.required && !c.ok
            && let Some(r) = &c.remedy
        {
            remedies.push(r.clone());
        }
        checks.push(c);
    }

    let target_remedy = format!("rustup target add {TARGET}");
    let (target_ok, target_detail) = match Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
    {
        Ok(o) if o.status.success() => {
            let has = String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|s| s.trim() == TARGET);
            if has {
                (true, "installed".into())
            } else {
                (false, format!("missing target ({target_remedy})"))
            }
        }
        Ok(o) => (
            false,
            format!("rustup target list failed ({})", o.status),
        ),
        Err(e) => (false, format!("cannot run rustup ({e})")),
    };
    if !target_ok {
        remedies.push(target_remedy.clone());
    }
    checks.push(DoctorCheck {
        name: TARGET.to_owned(),
        group: "target",
        kind: "rustup_target",
        required: true,
        ok: target_ok,
        detail: target_detail,
        remedy: (!target_ok).then_some(target_remedy),
    });

    #[cfg(target_os = "linux")]
    let (display_ok, display_detail, display_remedy) = {
        let has_display = env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        let has_wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if has_wayland {
            (true, "wayland".into(), None)
        } else if has_display {
            (true, "x11".into(), None)
        } else {
            (
                false,
                "no display server (headless: DISPLAY/WAYLAND_DISPLAY unset)".into(),
                Some("无窗口 CI 可忽略；桌面预览需设置 DISPLAY 或 WAYLAND_DISPLAY".into()),
            )
        }
    };
    #[cfg(not(target_os = "linux"))]
    let (display_ok, display_detail, display_remedy): (bool, String, Option<String>) =
        (true, "native display".into(), None);

    checks.push(DoctorCheck {
        name: "display".to_owned(),
        group: "host_graphics",
        kind: "display",
        required: false,
        ok: display_ok,
        detail: display_detail,
        remedy: display_remedy,
    });

    let healthy = checks.iter().filter(|c| c.required).all(|c| c.ok);

    if json {
        let report = DoctorReport {
            schema_version: 1,
            command: "doctor",
            status: if healthy { "ok" } else { "error" },
            healthy,
            checks,
            remedies,
        };
        println!("{}", serde_json::to_string(&report)?);
        if healthy {
            return Ok(());
        }
        bail!(SilentExit);
    }

    for c in &checks {
        let tag = if c.required { "" } else { " [optional]" };
        if c.ok {
            println!("[{}] {}{}: OK ({})", c.group, c.name, tag, c.detail);
        } else if let Some(r) = &c.remedy {
            println!("[{}] {}{}: {} -> {}", c.group, c.name, tag, c.detail, r);
        } else {
            println!("[{}] {}{}: {}", c.group, c.name, tag, c.detail);
        }
    }
    if !healthy {
        let hint = remedies.join("；");
        return Err(anyhow!(GuidedError {
            summary: "环境自检未通过：缺少必需工具或编译目标".into(),
            details: vec!["自检不会自动安装或修改系统配置。".into()],
            hint: (!hint.is_empty()).then_some(hint),
        }));
    }
    Ok(())
}

fn run_build(release: bool, catcat: bool, json: bool) -> Result<()> {
    let spec = BuildSpec::new(release, catcat);
    let profile = if release { "release" } else { "dev" };
    let variant = spec.variant_id();
    if json {
        let project = match Project::load() {
            Ok(p) => p,
            Err(err) => {
                let report = BuildReport {
                    schema_version: 1,
                    command: "build",
                    status: "error",
                    board: None,
                    target: TARGET,
                    profile,
                    catcat,
                    variant,
                    artifact: None,
                    stage: Some("config"),
                    error: Some(format!("{err:#}")),
                };
                println!("{}", serde_json::to_string(&report)?);
                bail!(SilentExit);
            }
        };
        match build_firmware(release, catcat, false) {
            Ok(image) => {
                let report = BuildReport {
                    schema_version: 1,
                    command: "build",
                    status: "ok",
                    board: Some(project.board),
                    target: TARGET,
                    profile,
                    catcat,
                    variant,
                    artifact: Some(image.display().to_string()),
                    stage: None,
                    error: None,
                };
                println!("{}", serde_json::to_string(&report)?);
                Ok(())
            }
            Err(err) => {
                let report = BuildReport {
                    schema_version: 1,
                    command: "build",
                    status: "error",
                    board: Some(project.board),
                    target: TARGET,
                    profile,
                    catcat,
                    variant,
                    artifact: None,
                    stage: Some(err.stage()),
                    error: Some(err.message()),
                };
                println!("{}", serde_json::to_string(&report)?);
                bail!(SilentExit);
            }
        }
    } else {
        load_project_guided()?;
        let image = build_firmware(release, catcat, true)
            .map_err(|e| anyhow!("{}", e.message()))?;
        println!("{}", image.display());
        Ok(())
    }
}

fn print_next_steps(dir: &Path, ui: bool) {
    if !terminal::is_interactive() {
        return;
    }
    let next_cmd = if ui { "mio preview" } else { "mio build" };
    terminal::print_confirmed(
        "下一步",
        &format!("cd {}\n{next_cmd}", dir.display()),
    );
    terminal::print_outro("工程已创建。尚未编译或写入设备。");
}

fn run_new_wizard(board: String, cli_ui_forced: bool) -> Result<()> {
    ensure!(
        board == BOARD,
        "不支持开发板 `{board}`（当前仅支持 `{BOARD}`）"
    );
    if !terminal::is_interactive() {
        return Err(anyhow!(GuidedError {
            summary: "非交互模式缺少项目目录参数 <PATH>".into(),
            details: vec!["当前终端处于管道、重定向或 CI 环境，已禁用交互问答。".into()],
            hint: Some("用法：mio new <path> [--ui]，例如 `mio new dashboard --ui`".into()),
        }));
    }

    terminal::print_intro("RavomIO · 新建工程");
    terminal::print_confirmed("开发板", &format!("ESP32-C3 DevKitM-1 ({BOARD})"));
    if cli_ui_forced {
        terminal::print_confirmed("工程模板", "图形界面 (--ui)");
    }

    let mut dir_buf = String::new();
    let mut tmpl_idx: usize = 1; // 默认高亮“图形界面”便于首次带屏体验
    let mut step: usize = 0;

    loop {
        match step {
            0 => {
                let default_dir = if cli_ui_forced {
                    "./dashboard"
                } else {
                    "./my-device"
                };
                let res = terminal::prompt_text(
                    "项目目录",
                    default_dir,
                    &mut dir_buf,
                    false,
                    |candidate| {
                        let p = PathBuf::from(candidate);
                        validate_scaffold_target(&p, &board, false)
                            .map(|_| p)
                            .map_err(|e| format!("{e:#}"))
                    },
                )?;
                match res {
                    StepOutcome::Confirmed(_) => {
                        step = if cli_ui_forced { 2 } else { 1 };
                    }
                    StepOutcome::Back | StepOutcome::Cancelled => bail!(SilentExit),
                }
            }
            1 => {
                let options = [
                    SelectOption {
                        label: "串口示例",
                        hint: "验证构建和串口输出",
                    },
                    SelectOption {
                        label: "图形界面",
                        hint: "桌面预览、虚拟时钟和屏端示例",
                    },
                ];
                match terminal::prompt_select("想从哪个模板开始？", &options, &mut tmpl_idx, true)? {
                    StepOutcome::Confirmed(_) => step = 2,
                    StepOutcome::Back => step = 0,
                    StepOutcome::Cancelled => bail!(SilentExit),
                }
            }
            2 => {
                let selected_ui = cli_ui_forced || tmpl_idx == 1;
                let tmpl_name = if selected_ui { "图形界面" } else { "串口示例" };
                let summary_q = format!("确认创建：{dir_buf} · ESP32-C3 · {tmpl_name}？");
                let confirm_opts = [
                    SelectOption {
                        label: "确认创建",
                        hint: "写入源码与配置，不自动编译或写入设备",
                    },
                    SelectOption {
                        label: "返回修改",
                        hint: "回到上一步调整目录或模板",
                    },
                ];
                let mut confirm_idx = 0;
                match terminal::prompt_select(&summary_q, &confirm_opts, &mut confirm_idx, true)? {
                    StepOutcome::Confirmed(0) => {
                        let target = PathBuf::from(dir_buf.trim());
                        terminal::run_task("检查目标目录", true, || {
                            validate_scaffold_target(&target, &board, false).map(|_| ())
                        })?;
                        let write_label = if selected_ui {
                            "写入工程、配置与自包含运行时及许可"
                        } else {
                            "写入工程与配置"
                        };
                        terminal::run_task(write_label, true, || {
                            scaffold(&target, board.clone(), false, selected_ui)
                        })?;
                        print_next_steps(&target, selected_ui);
                        return Ok(());
                    }
                    StepOutcome::Confirmed(_) | StepOutcome::Back => {
                        step = if cli_ui_forced { 0 } else { 1 };
                    }
                    StepOutcome::Cancelled => bail!(SilentExit),
                }
            }
            _ => unreachable!(),
        }
    }
}

fn run_preview_or_sim(sim_speed: Option<u32>) -> Result<()> {
    load_project_guided()?;
    let manifest = "preview/Cargo.toml";
    if !Path::new(manifest).is_file() {
        return Err(anyhow!(GuidedError {
            summary: format!("无法预览：当前目录没有 {manifest}"),
            details: vec!["这是串口工程，已有文件未修改。".into()],
            hint: Some("可在新的空路径创建界面工程：mio new dashboard --ui".into()),
        }));
    }
    if sim_speed.is_some() && !Path::new("preview/sim.rs").is_file() {
        return Err(anyhow!(GuidedError {
            summary: "无法启动虚拟时钟模拟：当前工程缺少 preview/sim.rs".into(),
            details: vec!["已有文件未修改。".into()],
            hint: Some("可在新的空路径创建新版界面工程：mio new dashboard --ui".into()),
        }));
    }
    #[cfg(target_os = "linux")]
    let headless_linux =
        env::var_os("DISPLAY").is_none() && env::var_os("WAYLAND_DISPLAY").is_none();
    #[cfg(not(target_os = "linux"))]
    let headless_linux = false;

    let host = Command::new("rustc")
        .args(["--print", "host-tuple"])
        .output()
        .context("无法调用 rustc 检测主机目标")?;
    ensure!(host.status.success(), "rustc --print host-tuple 执行失败");
    let host_triple = std::str::from_utf8(&host.stdout)?.trim();

    let preview_target_dir = base_target_dir().join("mio").join("preview-host");
    let mut cargo = Command::new("cargo");
    cargo
        .args([
            "run",
            "--manifest-path",
            manifest,
            "--target",
            host_triple,
            "--target-dir",
        ])
        .arg(&preview_target_dir);
    if let Some(speed) = sim_speed {
        cargo.args(["--", "--sim"]).arg(speed.to_string());
    }
    let status = cargo
        .status()
        .with_context(|| format!("无法启动预览进程 {cargo:?}"))?;
    if !status.success() {
        if headless_linux {
            return Err(anyhow!(GuidedError {
                summary: "桌面预览退出：当前主机未检测到图形会话（DISPLAY / WAYLAND_DISPLAY 为空）".into(),
                details: vec![format!("主机目标 `{host_triple}` 进程退出状态：{status}")],
                hint: Some("请在带图形窗口的桌面会话运行 `mio preview`，或在无窗口环境运行 `mio build` 验证固件编译".into()),
            }));
        }
        bail!("桌面预览进程退出非零：{status}");
    }
    Ok(())
}

fn run_cli() -> Result<()> {
    match Cli::parse().command {
        Action::New { path, board, ui } => match path {
            Some(dir) => {
                terminal::run_task(
                    if ui {
                        "创建自包含界面工程"
                    } else {
                        "创建串口固件工程"
                    },
                    terminal::is_interactive(),
                    || scaffold(&dir, board, false, ui),
                )?;
                print_next_steps(&dir, ui);
                Ok(())
            }
            None => run_new_wizard(board, ui),
        },
        Action::Init { board } => {
            let cwd = env::current_dir()?;
            terminal::run_task(
                "在当前空目录初始化固件工程",
                terminal::is_interactive(),
                || scaffold(&cwd, board, true, false),
            )?;
            print_next_steps(Path::new("."), false);
            Ok(())
        }
        Action::Preview => run_preview_or_sim(None),
        Action::Sim { speed } => run_preview_or_sim(Some(speed)),
        Action::Doctor { json } => run_doctor(json),
        Action::Explain {
            catcat,
            release,
            save,
            json,
        } => {
            let project = load_project_guided()?;
            let cwd = env::current_dir()?;
            let profile = if release { "release" } else { "dev" };
            let snap_path = explain::snapshot_path(&cwd);
            let prev = explain::load_snapshot(&snap_path)?;
            let curr = explain::collect_snapshot(&cwd, &project.board, TARGET, profile, catcat);
            if save {
                explain::save_snapshot(&snap_path, &curr)?;
            }
            let report = explain::build_report(&curr, prev.as_ref(), &[], save);
            if json {
                println!("{}", serde_json::to_string(&report)?);
            } else {
                print!("{}", explain::format_human_report(&report));
            }
            Ok(())
        }
        Action::Build {
            release,
            catcat,
            json,
        } => run_build(release, catcat, json),
        Action::Flash(opts) => upload(opts, false),
        Action::Run {
            upload: opts,
            timings: use_timings,
            timings_timeout,
            expect,
            json,
        } => {
            if use_timings {
                run_with_timings(opts, timings_timeout, expect, json)
            } else {
                ensure!(!json, "`--json` 需配合 `--timings` 使用");
                upload(opts, true)
            }
        }
        Action::Monitor { port, baud } => {
            let project = load_project_guided()?;
            execute(
                device("monitor", port)
                    .arg("--monitor-baud")
                    .arg(baud.unwrap_or(project.monitor_baud).to_string()),
            )
        }
        Action::Clean => {
            load_project_guided()?;
            execute(Command::new("cargo").arg("clean"))
        }
    }
}

fn main() -> ExitCode {
    match run_cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if err.downcast_ref::<SilentExit>().is_some() {
                return ExitCode::FAILURE;
            }
            if let Some(guided) = err.downcast_ref::<GuidedError>() {
                terminal::print_error(&guided.summary, &guided.details, guided.hint.as_deref());
            } else {
                terminal::print_error(&format!("{err:#}"), &[], None);
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artifact_line(exe: &str, features: &[&str]) -> String {
        let feats: Vec<String> = features.iter().map(|f| format!("\"{f}\"")).collect();
        format!(
            r#"{{"reason":"compiler-artifact","package_id":"demo 0.1.0 (path+file:///tmp/demo)","manifest_path":"/tmp/demo/Cargo.toml","target":{{"kind":["bin"],"crate_types":["bin"],"name":"demo","src_path":"/tmp/demo/src/main.rs","edition":"2024","doc":false,"doctest":false,"test":false}},"profile":{{"opt_level":"0","debuginfo":2,"debug_assertions":true,"overflow_checks":true,"test":false}},"features":[{}],"filenames":["{exe}"],"executable":"{exe}","fresh":false}}"#,
            feats.join(",")
        )
    }

    #[test]
    fn variant_id_and_target_dir_are_distinct() {
        let base = Path::new("/tmp/target");
        let default_dev = BuildSpec::new(false, false);
        let default_rel = BuildSpec::new(true, false);
        let catcat_dev = BuildSpec::new(false, true);
        let catcat_rel = BuildSpec::new(true, true);

        let ids = [
            default_dev.variant_id(),
            default_rel.variant_id(),
            catcat_dev.variant_id(),
            catcat_rel.variant_id(),
        ];
        assert_eq!(ids, ["default-dev", "default-release", "catcat-dev", "catcat-release"]);

        let dirs = [
            default_dev.isolated_target_dir(base),
            default_rel.isolated_target_dir(base),
            catcat_dev.isolated_target_dir(base),
            catcat_rel.isolated_target_dir(base),
        ];
        for i in 0..dirs.len() {
            for j in (i + 1)..dirs.len() {
                assert_ne!(dirs[i], dirs[j]);
            }
        }
    }

    #[test]
    fn resolve_firmware_artifact_filters_by_catcat_feature() {
        let default_exe = "/tmp/target/mio/default-dev/riscv32imc-unknown-none-elf/debug/demo";
        let catcat_exe = "/tmp/target/mio/catcat-dev/riscv32imc-unknown-none-elf/debug/demo";
        let stream = format!(
            "{}\n{}\n",
            artifact_line(default_exe, &[]),
            artifact_line(catcat_exe, &["catcat"])
        );

        let got_default =
            resolve_firmware_artifact(stream.as_bytes(), BuildSpec::new(false, false)).unwrap();
        assert_eq!(got_default, PathBuf::from(default_exe));

        let got_catcat =
            resolve_firmware_artifact(stream.as_bytes(), BuildSpec::new(false, true)).unwrap();
        assert_eq!(got_catcat, PathBuf::from(catcat_exe));
    }

    #[test]
    fn resolve_firmware_artifact_rejects_missing_or_ambiguous_artifacts() {
        let only_default = format!(
            "{}\n",
            artifact_line("/tmp/target/mio/default-dev/debug/demo", &[])
        );
        let err = resolve_firmware_artifact(only_default.as_bytes(), BuildSpec::new(false, true));
        assert!(matches!(err, Err(BuildError::ArtifactCount(0))));

        let two_catcat = format!(
            "{}\n{}\n",
            artifact_line("/tmp/a/demo", &["catcat"]),
            artifact_line("/tmp/b/demo", &["catcat"])
        );
        let err = resolve_firmware_artifact(two_catcat.as_bytes(), BuildSpec::new(false, true));
        assert!(matches!(err, Err(BuildError::ArtifactCount(2))));
    }
}
