use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ravomio_host::export::{
    partial_path, ExportEvent, ExportFrameSnapshot, ExportHandle, ExportOutcome, ExportSubmitError,
};

struct SlowWriter {
    delay: Duration,
    bytes: usize,
}

impl Write for SlowWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        thread::sleep(self.delay);
        self.bytes += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FailingWriter {
    fail_after_bytes: usize,
    written: usize,
}

impl Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.written >= self.fail_after_bytes {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "disk full"));
        }
        self.written += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn unique_temp_path(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("ravomio-export-{name}-{nanos}.bin"))
}

#[test]
fn slow_writer_respects_bounded_queue_and_keeps_submit_fast() {
    let notifications = Arc::new(AtomicUsize::new(0));
    let notify_cb = Arc::clone(&notifications);
    let writer = SlowWriter {
        delay: Duration::from_millis(12),
        bytes: 0,
    };

    let handle = ExportHandle::spawn_writer(1, 2, writer, move |_| {
        notify_cb.fetch_add(1, Ordering::Relaxed);
    });

    let start = Instant::now();
    let mut full_hits = 0usize;
    for idx in 0..12 {
        let snap = ExportFrameSnapshot::from_pixels(idx, 2, 2, &[0x1122_3344; 4]);
        if let Err(ExportSubmitError::QueueFull) = handle.try_submit(snap) {
            full_hits += 1;
        }
    }
    let submit_elapsed = start.elapsed();

    assert!(
        submit_elapsed < Duration::from_millis(50),
        "main thread submit blocked for {submit_elapsed:?}"
    );
    assert!(full_hits > 0, "expected bounded queue to push back");
    assert!(handle.peak_queue_depth() <= 3);

    let events = handle.finish();
    assert!(notifications.load(Ordering::Relaxed) >= 1);
    assert!(matches!(
        events.last(),
        Some(ExportEvent::Finished {
            job_id: 1,
            outcome: ExportOutcome::Completed { .. },
            ..
        })
    ));
}

#[test]
fn write_failure_reports_failed_not_completed() {
    let writer = FailingWriter {
        fail_after_bytes: 8,
        written: 0,
    };
    let handle = ExportHandle::spawn_writer(2, 4, writer, |_| {});
    let snap = ExportFrameSnapshot::from_pixels(0, 2, 2, &[0xAA55_AA55; 4]);
    handle.try_submit(snap).unwrap();

    let events = handle.finish();
    assert!(matches!(
        events.last(),
        Some(ExportEvent::Finished {
            job_id: 2,
            outcome: ExportOutcome::Failed { message },
            ..
        }) if message.contains("disk full")
    ));
}

#[test]
fn file_export_commits_atomically_and_cleans_part_file() {
    let target = unique_temp_path("ok");
    let part = partial_path(&target);
    let handle = ExportHandle::spawn_file(3, target.clone(), 4, |_| {});

    for idx in 0..3 {
        handle
            .try_submit(ExportFrameSnapshot::from_pixels(idx, 2, 2, &[idx as u32; 4]))
            .unwrap();
    }

    let events = handle.finish();
    assert!(matches!(
        events.last(),
        Some(ExportEvent::Finished {
            job_id: 3,
            outcome: ExportOutcome::Completed {
                frames_written: 3,
                ..
            },
            ..
        })
    ));
    assert!(target.exists(), "target file should exist after completion");
    assert!(!part.exists(), "temp .part file should be cleaned up");

    let _ = fs::remove_file(target);
}

#[test]
fn cancel_and_drop_discard_partial_file() {
    let target = unique_temp_path("cancel");
    let part = partial_path(&target);
    let handle = ExportHandle::spawn_file(4, target.clone(), 4, |_| {});

    handle
        .try_submit(ExportFrameSnapshot::from_pixels(0, 4, 4, &[0x01; 16]))
        .unwrap();
    handle.cancel();
    drop(handle);

    assert!(
        !target.exists(),
        "cancelled export must not publish target file"
    );
    assert!(
        !part.exists(),
        "cancelled export must remove temporary .part file"
    );
}
