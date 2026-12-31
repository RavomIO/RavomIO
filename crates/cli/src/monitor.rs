use anyhow::{Context, Result};
use std::{
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// Stable hardware identity used to verify that a reconnected serial port
/// belongs to the same physical device rather than a different device that
/// reused the old port name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    pub serial: Option<String>,
}

impl DeviceIdentity {
    pub fn is_verifiable(&self) -> bool {
        self.serial.as_deref().is_some_and(|s| !s.is_empty())
            || (self.vid.is_some() && self.pid.is_some())
    }
}

/// Snapshot of a serial port and its observed device identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortSnapshot {
    pub port: String,
    pub identity: Option<DeviceIdentity>,
}

/// Bounded reconnect policy for `mio monitor --reconnect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub enabled: bool,
    pub max_retries: usize,
    pub interval: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_retries: 5,
            interval: Duration::from_millis(500),
        }
    }
}

/// Decision made after a serial disconnect by comparing the original device
/// identity against currently enumerated ports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconnectDecision {
    ResumeOnSamePort(String),
    ResumeOnRenamedPort { from: String, to: String },
    WaitForDevice { reason: String },
    StopPortOccupied { port: String, reason: String },
    StopIdentityUnconfirmed { reason: String },
}

/// Determines whether monitoring may resume after a disconnect.
pub fn decide_reconnect(
    original: &PortSnapshot,
    candidates: &[PortSnapshot],
) -> ReconnectDecision {
    let Some(orig_id) = original.identity.as_ref().filter(|id| id.is_verifiable()) else {
        return ReconnectDecision::StopIdentityUnconfirmed {
            reason: format!(
                "原设备 {} 缺少可确认的硬件身份（VID/PID 或序列号），已停止重连",
                original.port
            ),
        };
    };

    let matches: Vec<&PortSnapshot> = candidates
        .iter()
        .filter(|c| c.identity.as_ref() == Some(orig_id))
        .collect();

    if matches.len() == 1 {
        let target = matches[0];
        if target.port == original.port {
            return ReconnectDecision::ResumeOnSamePort(target.port.clone());
        }
        return ReconnectDecision::ResumeOnRenamedPort {
            from: original.port.clone(),
            to: target.port.clone(),
        };
    }

    if matches.len() > 1 {
        let ports: Vec<&str> = matches.iter().map(|c| c.port.as_str()).collect();
        return ReconnectDecision::StopIdentityUnconfirmed {
            reason: format!(
                "检测到多个端口匹配原设备身份（{}），身份不唯一，已停止重连",
                ports.join(", ")
            ),
        };
    }

    if let Some(occupant) = candidates.iter().find(|c| c.port == original.port) {
        return match occupant.identity.as_ref() {
            Some(other_id) if other_id != orig_id => ReconnectDecision::StopPortOccupied {
                port: original.port.clone(),
                reason: format!(
                    "原端口 {} 已被不同设备占用，拒绝重连",
                    original.port
                ),
            },
            _ => ReconnectDecision::StopIdentityUnconfirmed {
                reason: format!(
                    "原端口 {} 仍在枚举中但无法确认设备身份，已停止重连",
                    original.port
                ),
            },
        };
    }

    ReconnectDecision::WaitForDevice {
        reason: format!("原设备 {} 尚未重新枚举", original.port),
    }
}

/// Outcome of a single monitor session attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionExit {
    Clean,
    Disconnected(String),
    Interrupted,
}

/// Final outcome of the monitor loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorStopReason {
    CleanExit,
    Interrupted,
    RetriesExhausted { attempts: usize },
    PortOccupied { port: String, reason: String },
    IdentityUnconfirmed { reason: String },
    DisconnectedNoReconnect { reason: String },
}

/// Summary returned by [`run_monitor_loop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorReport {
    pub active_port: String,
    pub sessions: usize,
    pub retries: usize,
    pub renames: Vec<(String, String)>,
    pub stop_reason: MonitorStopReason,
}

/// Abstraction over serial port discovery and monitor streaming.
/// Implementations must release any open handle before returning from
/// `open_and_stream`.
pub trait MonitorBackend {
    fn probe(&mut self, port: &str) -> Result<PortSnapshot>;
    fn list_ports(&mut self) -> Result<Vec<PortSnapshot>>;
    fn open_and_stream(
        &mut self,
        port: &str,
        baud: u32,
        cancelled: &AtomicBool,
    ) -> Result<SessionExit>;
}

/// Runs the serial monitor loop without rebuilding or flashing firmware.
pub fn run_monitor_loop<B, S>(
    backend: &mut B,
    initial_port: &str,
    baud: u32,
    policy: ReconnectPolicy,
    cancelled: &AtomicBool,
    mut sleep_fn: S,
) -> Result<MonitorReport>
where
    B: MonitorBackend,
    S: FnMut(Duration),
{
    let mut current_port = initial_port.to_owned();
    let mut sessions = 0usize;
    let mut retries = 0usize;
    let mut renames = Vec::new();

    if !policy.enabled {
        sessions += 1;
        let stop_reason = match backend.open_and_stream(&current_port, baud, cancelled)? {
            SessionExit::Clean => MonitorStopReason::CleanExit,
            SessionExit::Interrupted => MonitorStopReason::Interrupted,
            SessionExit::Disconnected(reason) => {
                MonitorStopReason::DisconnectedNoReconnect { reason }
            }
        };
        return Ok(MonitorReport {
            active_port: current_port,
            sessions,
            retries,
            renames,
            stop_reason,
        });
    }

    let original = backend.probe(initial_port)?;

    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Ok(MonitorReport {
                active_port: current_port,
                sessions,
                retries,
                renames,
                stop_reason: MonitorStopReason::Interrupted,
            });
        }

        sessions += 1;
        match backend.open_and_stream(&current_port, baud, cancelled)? {
            SessionExit::Clean => {
                return Ok(MonitorReport {
                    active_port: current_port,
                    sessions,
                    retries,
                    renames,
                    stop_reason: MonitorStopReason::CleanExit,
                });
            }
            SessionExit::Interrupted => {
                return Ok(MonitorReport {
                    active_port: current_port,
                    sessions,
                    retries,
                    renames,
                    stop_reason: MonitorStopReason::Interrupted,
                });
            }
            SessionExit::Disconnected(_) => {
                if original.identity.as_ref().is_none_or(|id| !id.is_verifiable()) {
                    return Ok(MonitorReport {
                        active_port: current_port,
                        sessions,
                        retries,
                        renames,
                        stop_reason: MonitorStopReason::IdentityUnconfirmed {
                            reason: format!(
                                "原设备 {} 缺少可确认的硬件身份（VID/PID 或序列号），已停止重连",
                                original.port
                            ),
                        },
                    });
                }

                let target_port = loop {
                    if cancelled.load(Ordering::SeqCst) {
                        return Ok(MonitorReport {
                            active_port: current_port,
                            sessions,
                            retries,
                            renames,
                            stop_reason: MonitorStopReason::Interrupted,
                        });
                    }
                    if retries >= policy.max_retries {
                        return Ok(MonitorReport {
                            active_port: current_port,
                            sessions,
                            retries,
                            renames,
                            stop_reason: MonitorStopReason::RetriesExhausted { attempts: retries },
                        });
                    }
                    retries += 1;
                    sleep_fn(policy.interval);
                    if cancelled.load(Ordering::SeqCst) {
                        return Ok(MonitorReport {
                            active_port: current_port,
                            sessions,
                            retries,
                            renames,
                            stop_reason: MonitorStopReason::Interrupted,
                        });
                    }

                    let candidates = backend.list_ports()?;
                    match decide_reconnect(&original, &candidates) {
                        ReconnectDecision::ResumeOnSamePort(port) => break port,
                        ReconnectDecision::ResumeOnRenamedPort { from, to } => {
                            renames.push((from, to.clone()));
                            break to;
                        }
                        ReconnectDecision::WaitForDevice { .. } => continue,
                        ReconnectDecision::StopPortOccupied { port, reason } => {
                            return Ok(MonitorReport {
                                active_port: current_port,
                                sessions,
                                retries,
                                renames,
                                stop_reason: MonitorStopReason::PortOccupied { port, reason },
                            });
                        }
                        ReconnectDecision::StopIdentityUnconfirmed { reason } => {
                            return Ok(MonitorReport {
                                active_port: current_port,
                                sessions,
                                retries,
                                renames,
                                stop_reason: MonitorStopReason::IdentityUnconfirmed { reason },
                            });
                        }
                    }
                };
                current_port = target_port;
            }
        }
    }
}

/// Real `espflash monitor` backend.
pub struct EspflashMonitorBackend;

impl EspflashMonitorBackend {
    pub fn run_with_policy(
        port: &str,
        baud: u32,
        policy: ReconnectPolicy,
    ) -> Result<MonitorReport> {
        let mut backend = Self;
        let cancelled = Arc::new(AtomicBool::new(false));
        run_monitor_loop(&mut backend, port, baud, policy, &cancelled, thread::sleep)
    }
}

impl MonitorBackend for EspflashMonitorBackend {
    fn probe(&mut self, port: &str) -> Result<PortSnapshot> {
        Ok(PortSnapshot {
            port: port.to_owned(),
            identity: None,
        })
    }

    fn list_ports(&mut self) -> Result<Vec<PortSnapshot>> {
        Ok(Vec::new())
    }

    fn open_and_stream(
        &mut self,
        port: &str,
        baud: u32,
        cancelled: &AtomicBool,
    ) -> Result<SessionExit> {
        if cancelled.load(Ordering::SeqCst) {
            return Ok(SessionExit::Interrupted);
        }
        let mut cmd = Command::new("espflash");
        cmd.args([
            "monitor",
            "--chip",
            "esp32c3",
            "--port",
            port,
            "--monitor-baud",
            &baud.to_string(),
        ]);
        let status = cmd
            .status()
            .with_context(|| format!("无法启动外部命令 {cmd:?}"))?;
        if status.success() {
            Ok(SessionExit::Clean)
        } else {
            Ok(SessionExit::Disconnected(format!(
                "espflash monitor 退出非零：{status}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn esp32_id(serial: &str) -> DeviceIdentity {
        DeviceIdentity {
            vid: Some(0x303a),
            pid: Some(0x1001),
            serial: Some(serial.to_owned()),
        }
    }

    struct FakeSerialBackend {
        original: PortSnapshot,
        sessions: VecDeque<SessionExit>,
        port_scans: VecDeque<Vec<PortSnapshot>>,
        opened_ports: Vec<String>,
        handle_open: bool,
        cancel_after_retry: Option<(usize, Arc<AtomicBool>)>,
        scan_count: usize,
    }

    impl FakeSerialBackend {
        fn new(
            original: PortSnapshot,
            sessions: Vec<SessionExit>,
            port_scans: Vec<Vec<PortSnapshot>>,
        ) -> Self {
            Self {
                original,
                sessions: sessions.into(),
                port_scans: port_scans.into(),
                opened_ports: Vec::new(),
                handle_open: false,
                cancel_after_retry: None,
                scan_count: 0,
            }
        }
    }

    impl MonitorBackend for FakeSerialBackend {
        fn probe(&mut self, _port: &str) -> Result<PortSnapshot> {
            Ok(self.original.clone())
        }

        fn list_ports(&mut self) -> Result<Vec<PortSnapshot>> {
            self.scan_count += 1;
            if let Some((target, flag)) = &self.cancel_after_retry
                && self.scan_count >= *target
            {
                flag.store(true, Ordering::SeqCst);
            }
            Ok(self.port_scans.pop_front().unwrap_or_default())
        }

        fn open_and_stream(
            &mut self,
            port: &str,
            _baud: u32,
            cancelled: &AtomicBool,
        ) -> Result<SessionExit> {
            assert!(!self.handle_open, "previous handle was not released");
            self.handle_open = true;
            self.opened_ports.push(port.to_owned());
            let result = if cancelled.load(Ordering::SeqCst) {
                SessionExit::Interrupted
            } else {
                self.sessions.pop_front().unwrap_or(SessionExit::Clean)
            };
            self.handle_open = false;
            Ok(result)
        }
    }

    #[test]
    fn default_disabled_policy_runs_single_session() {
        let orig = PortSnapshot {
            port: "/dev/ttyACM0".into(),
            identity: Some(esp32_id("SER-1")),
        };
        let mut backend = FakeSerialBackend::new(
            orig,
            vec![SessionExit::Disconnected("unplugged".into())],
            vec![],
        );
        let cancelled = AtomicBool::new(false);
        let report = run_monitor_loop(
            &mut backend,
            "/dev/ttyACM0",
            115200,
            ReconnectPolicy::default(),
            &cancelled,
            |_| {},
        )
        .unwrap();

        assert_eq!(report.sessions, 1);
        assert_eq!(report.retries, 0);
        assert!(!backend.handle_open);
        assert_eq!(
            report.stop_reason,
            MonitorStopReason::DisconnectedNoReconnect {
                reason: "unplugged".into()
            }
        );
    }

    #[test]
    fn unplug_and_replug_same_device_resumes() {
        let id = esp32_id("SER-1");
        let orig = PortSnapshot {
            port: "/dev/ttyACM0".into(),
            identity: Some(id.clone()),
        };
        let mut backend = FakeSerialBackend::new(
            orig.clone(),
            vec![
                SessionExit::Disconnected("usb unplug".into()),
                SessionExit::Clean,
            ],
            vec![vec![], vec![orig]],
        );
        let cancelled = AtomicBool::new(false);
        let policy = ReconnectPolicy {
            enabled: true,
            max_retries: 5,
            interval: Duration::from_millis(1),
        };
        let report =
            run_monitor_loop(&mut backend, "/dev/ttyACM0", 115200, policy, &cancelled, |_| {})
                .unwrap();

        assert_eq!(report.stop_reason, MonitorStopReason::CleanExit);
        assert_eq!(report.sessions, 2);
        assert_eq!(report.retries, 2);
        assert!(report.renames.is_empty());
        assert_eq!(backend.opened_ports, vec!["/dev/ttyACM0", "/dev/ttyACM0"]);
        assert!(!backend.handle_open);
    }

    #[test]
    fn port_rename_for_same_device_resumes_on_new_port() {
        let id = esp32_id("SER-1");
        let orig = PortSnapshot {
            port: "/dev/ttyACM0".into(),
            identity: Some(id.clone()),
        };
        let renamed = PortSnapshot {
            port: "/dev/ttyACM1".into(),
            identity: Some(id),
        };
        let mut backend = FakeSerialBackend::new(
            orig,
            vec![
                SessionExit::Disconnected("re-enumerated".into()),
                SessionExit::Clean,
            ],
            vec![vec![renamed]],
        );
        let cancelled = AtomicBool::new(false);
        let policy = ReconnectPolicy {
            enabled: true,
            max_retries: 3,
            interval: Duration::from_millis(1),
        };
        let report =
            run_monitor_loop(&mut backend, "/dev/ttyACM0", 115200, policy, &cancelled, |_| {})
                .unwrap();

        assert_eq!(report.stop_reason, MonitorStopReason::CleanExit);
        assert_eq!(report.active_port, "/dev/ttyACM1");
        assert_eq!(
            report.renames,
            vec![("/dev/ttyACM0".into(), "/dev/ttyACM1".into())]
        );
        assert_eq!(backend.opened_ports, vec!["/dev/ttyACM0", "/dev/ttyACM1"]);
        assert!(!backend.handle_open);
    }

    #[test]
    fn different_device_occupying_old_port_stops_reconnect() {
        let orig = PortSnapshot {
            port: "/dev/ttyACM0".into(),
            identity: Some(esp32_id("SER-1")),
        };
        let intruder = PortSnapshot {
            port: "/dev/ttyACM0".into(),
            identity: Some(esp32_id("SER-OTHER")),
        };
        let mut backend = FakeSerialBackend::new(
            orig,
            vec![SessionExit::Disconnected("usb unplug".into())],
            vec![vec![intruder]],
        );
        let cancelled = AtomicBool::new(false);
        let policy = ReconnectPolicy {
            enabled: true,
            max_retries: 5,
            interval: Duration::from_millis(1),
        };
        let report =
            run_monitor_loop(&mut backend, "/dev/ttyACM0", 115200, policy, &cancelled, |_| {})
                .unwrap();

        assert_eq!(report.sessions, 1);
        assert_eq!(report.retries, 1);
        assert!(!backend.handle_open);
        assert!(matches!(
            report.stop_reason,
            MonitorStopReason::PortOccupied { ref port, .. } if port == "/dev/ttyACM0"
        ));
    }

    #[test]
    fn unconfirmed_identity_stops_immediately() {
        let orig = PortSnapshot {
            port: "/dev/ttyACM0".into(),
            identity: None,
        };
        let mut backend = FakeSerialBackend::new(
            orig,
            vec![SessionExit::Disconnected("usb unplug".into())],
            vec![],
        );
        let cancelled = AtomicBool::new(false);
        let policy = ReconnectPolicy {
            enabled: true,
            max_retries: 5,
            interval: Duration::from_millis(1),
        };
        let report =
            run_monitor_loop(&mut backend, "/dev/ttyACM0", 115200, policy, &cancelled, |_| {})
                .unwrap();

        assert_eq!(report.sessions, 1);
        assert_eq!(report.retries, 0);
        assert!(!backend.handle_open);
        assert!(matches!(
            report.stop_reason,
            MonitorStopReason::IdentityUnconfirmed { .. }
        ));
    }

    #[test]
    fn user_interrupt_stops_and_releases_handle() {
        let orig = PortSnapshot {
            port: "/dev/ttyACM0".into(),
            identity: Some(esp32_id("SER-1")),
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut backend = FakeSerialBackend::new(
            orig,
            vec![SessionExit::Disconnected("usb unplug".into())],
            vec![vec![], vec![]],
        );
        backend.cancel_after_retry = Some((1, Arc::clone(&cancelled)));
        let policy = ReconnectPolicy {
            enabled: true,
            max_retries: 5,
            interval: Duration::from_millis(1),
        };
        let report =
            run_monitor_loop(&mut backend, "/dev/ttyACM0", 115200, policy, &cancelled, |_| {})
                .unwrap();

        assert_eq!(report.stop_reason, MonitorStopReason::Interrupted);
        assert_eq!(report.retries, 1);
        assert!(!backend.handle_open);
    }

    #[test]
    fn bounded_retries_exhaust_and_release_handle() {
        let orig = PortSnapshot {
            port: "/dev/ttyACM0".into(),
            identity: Some(esp32_id("SER-1")),
        };
        let mut backend = FakeSerialBackend::new(
            orig,
            vec![SessionExit::Disconnected("usb unplug".into())],
            vec![vec![], vec![], vec![]],
        );
        let cancelled = AtomicBool::new(false);
        let policy = ReconnectPolicy {
            enabled: true,
            max_retries: 2,
            interval: Duration::from_millis(1),
        };
        let report =
            run_monitor_loop(&mut backend, "/dev/ttyACM0", 115200, policy, &cancelled, |_| {})
                .unwrap();

        assert_eq!(
            report.stop_reason,
            MonitorStopReason::RetriesExhausted { attempts: 2 }
        );
        assert_eq!(report.retries, 2);
        assert!(!backend.handle_open);
    }
}
