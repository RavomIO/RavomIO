use crate::{BOARD, Project, TARGET};
use serde::Serialize;

/// Planned monitor step after flashing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MonitorPlan {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baud: Option<u32>,
    pub detail: String,
}

/// Read-only flash execution plan produced without touching hardware or opening serial ports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FlashPlan {
    pub schema_version: u32,
    pub command: &'static str,
    pub dry_run: bool,
    pub touches_device: bool,
    pub board: String,
    pub target: &'static str,
    pub chip: &'static str,
    pub profile: &'static str,
    pub catcat: bool,
    pub firmware_source: String,
    pub artifact: Option<String>,
    pub port: Option<String>,
    pub port_selection: String,
    pub overwrite_region: String,
    pub flash_command: Vec<String>,
    pub monitor: MonitorPlan,
}

/// Arguments passed to `espflash` for a given action, chip, and optional port.
pub fn espflash_args(
    action: &str,
    chip: &str,
    port: Option<&str>,
    monitor_baud: Option<u32>,
) -> Vec<String> {
    let mut args = vec![action.to_owned(), "--chip".to_owned(), chip.to_owned()];
    if let Some(p) = port {
        args.push("--port".to_owned());
        args.push(p.to_owned());
    }
    if let Some(baud) = monitor_baud {
        args.push("--monitor".to_owned());
        args.push("--monitor-baud".to_owned());
        args.push(baud.to_string());
    }
    args
}

/// Builds a read-only [`FlashPlan`] from project config and CLI options.
///
/// This function never spawns external tools, builds firmware, probes ports, or writes to devices.
pub fn build_flash_plan(
    project: &Project,
    command: &'static str,
    release: bool,
    catcat: bool,
    port: Option<&str>,
    monitor: bool,
) -> FlashPlan {
    let profile = if release { "release" } else { "dev" };
    let chip = if project.board == BOARD {
        "esp32c3"
    } else {
        "unknown"
    };

    let mut build_cmd = vec![
        "cargo".to_owned(),
        "build".to_owned(),
        "--target".to_owned(),
        TARGET.to_owned(),
    ];
    if catcat {
        build_cmd.push("--features".to_owned());
        build_cmd.push("catcat".to_owned());
    }
    if release {
        build_cmd.push("--release".to_owned());
    }
    let firmware_source = format!("{} (dry-run: not built)", build_cmd.join(" "));

    let port_selection = match port {
        Some(p) => format!("explicit (--port {p})"),
        None => "auto (espflash default discovery; not probed in dry-run)".to_owned(),
    };

    let mut flash_command = vec!["espflash".to_owned()];
    flash_command.extend(espflash_args(
        "flash",
        chip,
        port,
        monitor.then_some(project.monitor_baud),
    ));
    flash_command.push("<firmware-artifact>".to_owned());

    let monitor_plan = if monitor {
        MonitorPlan {
            enabled: true,
            baud: Some(project.monitor_baud),
            detail: format!("espflash --monitor --monitor-baud {}", project.monitor_baud),
        }
    } else {
        MonitorPlan {
            enabled: false,
            baud: None,
            detail: "skipped (use `mio monitor` or `mio run` to open serial monitor)".to_owned(),
        }
    };

    FlashPlan {
        schema_version: 1,
        command,
        dry_run: true,
        touches_device: false,
        board: project.board.clone(),
        target: TARGET,
        chip,
        profile,
        catcat,
        firmware_source,
        artifact: None,
        port: port.map(str::to_owned),
        port_selection,
        overwrite_region: "unknown (determined by espflash bootloader/partition table at flash time)"
            .to_owned(),
        flash_command,
        monitor: monitor_plan,
    }
}

/// Formats a [`FlashPlan`] as human-readable text.
pub fn format_flash_plan(plan: &FlashPlan) -> String {
    let artifact = plan
        .artifact
        .as_deref()
        .unwrap_or("unknown (dry-run skips build)");
    let port = plan.port.as_deref().unwrap_or("auto (unspecified)");
    let monitor_line = if plan.monitor.enabled {
        format!("enabled ({})", plan.monitor.detail)
    } else {
        plan.monitor.detail.clone()
    };

    format!(
        "\
dry-run plan: mio {command} (read-only; no port opened, no device written)
  board:            {board} (chip: {chip}, target: {target})
  profile:          {profile} (catcat: {catcat})
  firmware source:  {firmware_source}
  artifact:         {artifact}
  port:             {port}
  port selection:   {port_selection}
  overwrite region: {overwrite_region}
  flash command:    {flash_cmd}
  monitor step:     {monitor_line}
",
        command = plan.command,
        board = plan.board,
        chip = plan.chip,
        target = plan.target,
        profile = plan.profile,
        catcat = plan.catcat,
        firmware_source = plan.firmware_source,
        artifact = artifact,
        port = port,
        port_selection = plan.port_selection,
        overwrite_region = plan.overwrite_region,
        flash_cmd = plan.flash_command.join(" "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_project() -> Project {
        Project {
            display: None,
            pins: None,
            board: BOARD.to_owned(),
            monitor_baud: 115200,
            render: None,
        }
    }

    #[test]
    fn flash_dry_run_plan_has_unknown_artifact_and_region_and_no_monitor() {
        let plan = build_flash_plan(&sample_project(), "flash", false, false, None, false);
        assert!(plan.dry_run);
        assert!(!plan.touches_device);
        assert_eq!(plan.command, "flash");
        assert_eq!(plan.board, BOARD);
        assert_eq!(plan.chip, "esp32c3");
        assert_eq!(plan.profile, "dev");
        assert!(!plan.catcat);
        assert!(plan.artifact.is_none());
        assert!(plan.port.is_none());
        assert!(plan.port_selection.contains("auto"));
        assert!(plan.overwrite_region.starts_with("unknown"));
        assert!(!plan.monitor.enabled);
        assert_eq!(
            plan.flash_command,
            vec!["espflash", "flash", "--chip", "esp32c3", "<firmware-artifact>"]
        );
    }

    #[test]
    fn run_dry_run_plan_matches_espflash_args_with_port_and_monitor() {
        let plan = build_flash_plan(
            &sample_project(),
            "run",
            true,
            true,
            Some("/dev/ttyACM0"),
            true,
        );
        assert!(plan.dry_run);
        assert!(!plan.touches_device);
        assert_eq!(plan.profile, "release");
        assert!(plan.catcat);
        assert!(plan.firmware_source.contains("--features catcat"));
        assert!(plan.firmware_source.contains("--release"));
        assert_eq!(plan.port.as_deref(), Some("/dev/ttyACM0"));
        assert!(plan.port_selection.contains("explicit (--port /dev/ttyACM0)"));
        assert!(plan.monitor.enabled);
        assert_eq!(plan.monitor.baud, Some(115200));
        assert_eq!(
            plan.flash_command,
            vec![
                "espflash",
                "flash",
                "--chip",
                "esp32c3",
                "--port",
                "/dev/ttyACM0",
                "--monitor",
                "--monitor-baud",
                "115200",
                "<firmware-artifact>",
            ]
        );

        let text = format_flash_plan(&plan);
        assert!(text.contains("no port opened, no device written"));
        assert!(text.contains("overwrite region: unknown"));
        assert!(text.contains("espflash --monitor --monitor-baud 115200"));
    }
}
