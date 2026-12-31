use crate::GuidedError;
use crate::terminal::{SelectOption, StepOutcome};
use anyhow::{Result, anyhow};
use std::collections::BTreeSet;
#[cfg(unix)]
use std::fs;

pub(crate) trait PortEnumerator {
    fn list_ports(&self) -> Result<Vec<String>>;
}

pub(crate) struct SystemEnumerator;

impl PortEnumerator for SystemEnumerator {
    fn list_ports(&self) -> Result<Vec<String>> {
        if let Ok(raw) = std::env::var("MIO_SERIAL_PORTS") {
            return Ok(parse_port_list(&raw));
        }
        Ok(scan_system_ports())
    }
}

pub(crate) fn parse_port_list(raw: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for part in raw.split([',', '\n', '\r']) {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_owned());
        }
    }
    set.into_iter().collect()
}

#[cfg(target_os = "linux")]
fn scan_system_ports() -> Vec<String> {
    let mut ports = BTreeSet::new();
    if let Ok(entries) = fs::read_dir("/dev") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("ttyUSB") || name.starts_with("ttyACM") {
                ports.insert(entry.path().to_string_lossy().into_owned());
            }
        }
    }
    ports.into_iter().collect()
}

#[cfg(target_os = "macos")]
fn scan_system_ports() -> Vec<String> {
    let mut ports = BTreeSet::new();
    if let Ok(entries) = fs::read_dir("/dev") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("cu.usb") || name.starts_with("cu.SLAB") {
                ports.insert(entry.path().to_string_lossy().into_owned());
            }
        }
    }
    ports.into_iter().collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn scan_system_ports() -> Vec<String> {
    Vec::new()
}

pub(crate) fn resolve_target_port(
    explicit: Option<String>,
    interactive: bool,
    enumerator: &dyn PortEnumerator,
    select: impl FnOnce(&str, &[SelectOption<'_>], &mut usize, bool) -> Result<StepOutcome<usize>>,
) -> Result<String> {
    if let Some(port) = explicit {
        if port.trim().is_empty() {
            return Err(anyhow!(GuidedError {
                summary: "指定的串口端口为空".into(),
                details: vec!["已停止执行，未尝试自动选择其他设备。".into()],
                hint: Some("请传入有效端口，例如 `--port /dev/ttyUSB0`".into()),
            }));
        }
        return Ok(port);
    }

    let ports = enumerator.list_ports()?;
    match ports.len() {
        0 => Err(anyhow!(GuidedError {
            summary: "未检测到可用的串口设备".into(),
            details: vec!["已停止执行，未调用 espflash。".into()],
            hint: Some("请连接开发板后重试，或使用 `--port <PORT>` 显式指定端口".into()),
        })),
        1 => Ok(ports[0].clone()),
        _ => {
            if !interactive {
                let mut details = vec!["候选设备：".into()];
                for port in &ports {
                    details.push(format!("  - {port}"));
                }
                details.push("非交互模式下已停止，未执行任何写入。".into());
                return Err(anyhow!(GuidedError {
                    summary: format!(
                        "检测到 {} 个候选串口设备，目标不唯一",
                        ports.len()
                    ),
                    details,
                    hint: Some("请使用 `--port <PORT>` 显式指定唯一目标设备".into()),
                }));
            }
            let options: Vec<SelectOption<'_>> = ports
                .iter()
                .map(|port| SelectOption {
                    label: port.as_str(),
                    hint: "候选串口设备",
                })
                .collect();
            let mut current = 0usize;
            match select("检测到多块开发板，请选择目标串口", &options, &mut current, false)? {
                StepOutcome::Confirmed(idx) => {
                    ports.get(idx).cloned().ok_or_else(|| {
                        anyhow!(GuidedError {
                            summary: "所选设备索引无效".into(),
                            details: vec!["已停止执行，未执行任何写入。".into()],
                            hint: Some("请重新运行并使用 `--port <PORT>` 显式指定".into()),
                        })
                    })
                }
                StepOutcome::Back | StepOutcome::Cancelled => Err(anyhow!(GuidedError {
                    summary: "已取消选择目标设备，未执行任何写入".into(),
                    details: vec![],
                    hint: Some("可重新运行，或使用 `--port <PORT>` 显式指定".into()),
                })),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct FakeEnumerator {
        ports: Vec<String>,
        calls: Cell<usize>,
    }

    impl FakeEnumerator {
        fn new(ports: &[&str]) -> Self {
            Self {
                ports: ports.iter().map(|s| (*s).to_owned()).collect(),
                calls: Cell::new(0),
            }
        }
    }

    impl PortEnumerator for FakeEnumerator {
        fn list_ports(&self) -> Result<Vec<String>> {
            self.calls.set(self.calls.get() + 1);
            Ok(self.ports.clone())
        }
    }

    #[test]
    fn explicit_port_is_returned_verbatim_without_enumerating() {
        let enumerator = FakeEnumerator::new(&["/dev/ttyUSB0", "/dev/ttyUSB1"]);
        let port = resolve_target_port(
            Some("/dev/ttyMISSING".into()),
            false,
            &enumerator,
            |_, _, _, _| panic!("selector must not be called for explicit port"),
        )
        .unwrap();
        assert_eq!(port, "/dev/ttyMISSING");
        assert_eq!(enumerator.calls.get(), 0);
    }

    #[test]
    fn empty_explicit_port_fails_without_enumerating() {
        let enumerator = FakeEnumerator::new(&["/dev/ttyUSB0"]);
        let err = resolve_target_port(
            Some("   ".into()),
            false,
            &enumerator,
            |_, _, _, _| panic!("selector must not be called"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("为空"));
        assert_eq!(enumerator.calls.get(), 0);
    }

    #[test]
    fn zero_ports_fails_with_clear_error() {
        let enumerator = FakeEnumerator::new(&[]);
        let err = resolve_target_port(None, false, &enumerator, |_, _, _, _| {
            panic!("selector must not be called for 0 ports")
        })
        .unwrap_err();
        assert!(err.to_string().contains("未检测到"));
    }

    #[test]
    fn single_port_is_selected_automatically() {
        let enumerator = FakeEnumerator::new(&["/dev/ttyACM0"]);
        let port = resolve_target_port(None, false, &enumerator, |_, _, _, _| {
            panic!("selector must not be called for 1 port")
        })
        .unwrap();
        assert_eq!(port, "/dev/ttyACM0");
        assert_eq!(enumerator.calls.get(), 1);
    }

    #[test]
    fn multiple_ports_fail_in_non_interactive_mode() {
        let enumerator = FakeEnumerator::new(&["/dev/ttyUSB0", "/dev/ttyUSB1"]);
        let err = resolve_target_port(None, false, &enumerator, |_, _, _, _| {
            panic!("selector must not be called in non-interactive mode")
        })
        .unwrap_err();
        assert!(err.to_string().contains("2 个候选"));
    }

    #[test]
    fn multiple_ports_interactive_selection_and_cancel() {
        let enumerator = FakeEnumerator::new(&["/dev/ttyUSB0", "/dev/ttyUSB1"]);
        let port = resolve_target_port(None, true, &enumerator, |_, opts, _, _| {
            assert_eq!(opts.len(), 2);
            Ok(StepOutcome::Confirmed(1))
        })
        .unwrap();
        assert_eq!(port, "/dev/ttyUSB1");

        let err = resolve_target_port(None, true, &enumerator, |_, _, _, _| {
            Ok(StepOutcome::Cancelled)
        })
        .unwrap_err();
        assert!(err.to_string().contains("已取消"));
    }

    #[test]
    fn parse_port_list_dedups_and_sorts() {
        let ports = parse_port_list("/dev/ttyUSB1, /dev/ttyUSB0\n/dev/ttyUSB1, ");
        assert_eq!(ports, vec!["/dev/ttyUSB0", "/dev/ttyUSB1"]);
    }
}
