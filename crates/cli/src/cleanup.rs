//! Interrupt (Ctrl-C) handling, subprocess group cleanup, and terminal restoration.

use anyhow::{Context, Result, ensure};
use crossterm::{cursor, execute, terminal};
use std::{
    io,
    process::{Child, Command, ExitStatus},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// Standard POSIX exit code for `SIGINT` (128 + 2).
pub const EXIT_CODE_INTERRUPTED: u8 = 130;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Execution stage used to choose cleanup grace period and recovery hints on Ctrl-C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptStage {
    Build,
    Flash,
    Monitor,
    Preview,
    Generic,
}

impl InterruptStage {
    /// Human-readable recovery hint printed after an interrupted stage.
    pub fn recovery_message(self) -> &'static str {
        match self {
            Self::Build => "构建已中断（Ctrl-C）。已清理子进程，未写入设备。",
            Self::Flash => {
                "设备写入阶段已中断（Ctrl-C）。写入状态不明：未声称成功，也不会自动重试；请检查设备连接后手动重新执行 mio flash。"
            }
            Self::Monitor => "串口监视已中断（Ctrl-C）。已释放子进程与串口连接。",
            Self::Preview => "桌面预览已中断（Ctrl-C）。已清理子进程。",
            Self::Generic => "操作已中断（Ctrl-C）。已清理子进程。",
        }
    }

    fn grace_period(self) -> Duration {
        match self {
            // Give the flashing tool slightly longer to honor its own interrupt cleanup.
            Self::Flash => Duration::from_millis(500),
            _ => Duration::from_millis(200),
        }
    }
}

/// Error returned when an operation is cancelled by `SIGINT` (Ctrl-C).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptedError {
    pub stage: InterruptStage,
}

impl std::fmt::Display for InterruptedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.stage.recovery_message())
    }
}

impl std::error::Error for InterruptedError {}

/// Best-effort restoration of terminal cursor visibility and canonical echo mode.
pub fn restore_terminal() {
    let _ = execute!(io::stderr(), cursor::Show);
    let _ = terminal::disable_raw_mode();
}

/// Marks the process as interrupted (used by signal handler and unit tests).
#[cfg(any(unix, test))]
pub fn request_interrupt() {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Clears the interrupted flag.
pub fn clear_interrupt() {
    INTERRUPTED.store(false, Ordering::SeqCst);
}

/// Returns `true` if an interrupt has been requested.
pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

#[cfg(unix)]
mod sys {
    use super::request_interrupt;

    pub const SIGINT: i32 = 2;
    pub const SIGTERM: i32 = 15;
    pub const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    extern "C" fn handle_sigint(_sig: i32) {
        request_interrupt();
    }

    pub fn install_sigint_handler() {
        // SAFETY: `handle_sigint` only performs an async-signal-safe atomic store.
        unsafe {
            signal(SIGINT, handle_sigint as *const () as usize);
        }
    }

    pub fn kill_process_group(pid: u32, sig: i32) {
        if let Ok(pgid) = i32::try_from(pid)
            && pgid > 0
        {
            // Negative PID targets the entire process group created via `process_group(0)`.
            unsafe {
                kill(-pgid, sig);
            }
        }
    }
}

/// Installs the process-wide `SIGINT` handler (Unix only; no-op elsewhere).
pub fn install_signal_handler() {
    #[cfg(unix)]
    sys::install_sigint_handler();
}

/// Terminates a child process (and its process group on Unix), waits for it to exit,
/// and restores terminal state.
pub fn terminate_child(child: &mut Child, stage: InterruptStage) {
    let pid = child.id();
    #[cfg(unix)]
    {
        let first_sig = match stage {
            InterruptStage::Flash => sys::SIGINT,
            _ => sys::SIGTERM,
        };
        sys::kill_process_group(pid, first_sig);
        let deadline = Instant::now() + stage.grace_period();
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                restore_terminal();
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        sys::kill_process_group(pid, sys::SIGKILL);
        let _ = child.wait();
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        let _ = stage;
        let _ = child.kill();
        let _ = child.wait();
    }
    restore_terminal();
}

/// Runs `cmd` in its own process group (on Unix) so Ctrl-C cleanly terminates
/// the child and all its descendants and restores terminal state.
pub fn run_command_cancellable(cmd: &mut Command, stage: InterruptStage) -> Result<ExitStatus> {
    install_signal_handler();
    clear_interrupt();

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("无法启动外部命令 {cmd:?}"))?;

    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("等待外部命令状态失败 {cmd:?}"))?
        {
            if is_interrupted() {
                restore_terminal();
                return Err(InterruptedError { stage }.into());
            }
            return Ok(status);
        }
        if is_interrupted() {
            terminate_child(&mut child, stage);
            return Err(InterruptedError { stage }.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Convenience wrapper matching `execute()` semantics with interrupt cleanup.
pub fn execute_cancellable(cmd: &mut Command, stage: InterruptStage) -> Result<()> {
    let status = run_command_cancellable(cmd, stage)?;
    ensure!(status.success(), "命令退出非零 {cmd:?}: {status}");
    Ok(())
}

/// Runs `cmd` with stdout (and optionally stderr) piped, returning `std::process::Output`
/// or `InterruptedError` if `SIGINT` arrives while waiting.
pub fn output_cancellable(
    cmd: &mut Command,
    stage: InterruptStage,
) -> std::result::Result<std::process::Output, OutputError> {
    use std::io::Read;
    use std::process::Stdio;

    install_signal_handler();
    clear_interrupt();

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.stdout(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| OutputError::Launch(e.to_string()))?;

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout.take() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr.take() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if is_interrupted() {
                    terminate_child(&mut child, stage);
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(OutputError::Interrupted(InterruptedError { stage }));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                terminate_child(&mut child, stage);
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(OutputError::Launch(e.to_string()));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    if is_interrupted() {
        restore_terminal();
        return Err(OutputError::Interrupted(InterruptedError { stage }));
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Error returned by [`output_cancellable`].
#[derive(Debug)]
pub enum OutputError {
    Launch(String),
    Interrupted(InterruptedError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Serialize tests that mutate the global `INTERRUPTED` flag.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn recovery_messages_are_clear_and_flash_disclaims_success() {
        assert!(InterruptStage::Build.recovery_message().contains("未写入设备"));
        let flash_msg = InterruptStage::Flash.recovery_message();
        assert!(flash_msg.contains("写入状态不明"));
        assert!(flash_msg.contains("未声称成功"));
        assert!(flash_msg.contains("不会自动重试"));
        assert!(InterruptStage::Monitor.recovery_message().contains("串口"));
        assert!(InterruptStage::Preview.recovery_message().contains("预览"));
    }

    #[test]
    fn interrupted_error_display_matches_stage_message() {
        let err = InterruptedError {
            stage: InterruptStage::Flash,
        };
        assert_eq!(err.to_string(), InterruptStage::Flash.recovery_message());
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_command_kills_child_and_grandchild_on_interrupt() {
        let _guard = TEST_LOCK.lock().unwrap();
        clear_interrupt();

        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let pid_file_str = pid_file.display().to_string();

        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "sleep 60 & echo $! > '{pid_file_str}'; wait"
        ));

        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            request_interrupt();
        });

        let res = run_command_cancellable(&mut cmd, InterruptStage::Monitor);
        killer.join().unwrap();

        let err = res.expect_err("expected InterruptedError");
        let interrupted = err
            .downcast_ref::<InterruptedError>()
            .expect("error should be InterruptedError");
        assert_eq!(interrupted.stage, InterruptStage::Monitor);

        // Give OS a brief moment to finalize process termination.
        std::thread::sleep(Duration::from_millis(50));
        let grandchild_pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid file should exist")
            .trim()
            .parse()
            .expect("grandchild pid should be numeric");

        let alive = unsafe { libc::kill(grandchild_pid, 0) == 0 };
        assert!(!alive, "grandchild process {grandchild_pid} should be dead after interrupt");

        clear_interrupt();
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_command_returns_success_when_not_interrupted() {
        let _guard = TEST_LOCK.lock().unwrap();
        clear_interrupt();

        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("exit 0");
        let status = run_command_cancellable(&mut cmd, InterruptStage::Build).unwrap();
        assert!(status.success());
    }

    #[cfg(unix)]
    #[test]
    fn flash_stage_interrupt_returns_flash_interrupted_error() {
        let _guard = TEST_LOCK.lock().unwrap();
        clear_interrupt();

        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 60");

        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            request_interrupt();
        });

        let res = run_command_cancellable(&mut cmd, InterruptStage::Flash);
        killer.join().unwrap();

        let err = res.expect_err("expected InterruptedError");
        let interrupted = err
            .downcast_ref::<InterruptedError>()
            .expect("error should be InterruptedError");
        assert_eq!(interrupted.stage, InterruptStage::Flash);
        assert!(err.to_string().contains("写入状态不明"));

        clear_interrupt();
    }
}
