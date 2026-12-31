//! Bounded background export queue for keeping preview hosts responsive.
//!
//! The UI/event-loop thread submits immutable [`ExportFrameSnapshot`] values into a bounded
//! [`std::sync::mpsc::sync_channel`] without blocking. A dedicated worker thread drains frames
//! into a writer (or temp-file writer) and reports progress/completion via [`ExportEvent`].
//!
//! On cancellation, write failure, or handle drop (e.g. window close), the worker stops promptly,
//! discards any partial temp file, and never reports an incomplete export as [`ExportOutcome::Completed`].

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Immutable frame snapshot handed off from the preview thread to the export worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportFrameSnapshot {
    pub index: usize,
    pub width: i32,
    pub height: i32,
    pub pixels: Arc<[u32]>,
}

impl ExportFrameSnapshot {
    /// Creates an immutable snapshot sharing the provided pixel buffer.
    pub fn new(index: usize, width: i32, height: i32, pixels: impl Into<Arc<[u32]>>) -> Self {
        Self {
            index,
            width,
            height,
            pixels: pixels.into(),
        }
    }

    /// Copies a pixel slice into an immutable `Arc<[u32]>` snapshot.
    pub fn from_pixels(index: usize, width: i32, height: i32, pixels: &[u32]) -> Self {
        Self {
            index,
            width,
            height,
            pixels: Arc::from(pixels),
        }
    }
}

/// Terminal outcome of a background export job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportOutcome {
    /// All queued frames were flushed and finalized cleanly.
    Completed {
        path: Option<PathBuf>,
        frames_written: usize,
        bytes_written: u64,
    },
    /// Export was cancelled before completion; partial output was discarded.
    Cancelled,
    /// Export failed due to an I/O or writer error; partial output was discarded.
    Failed { message: String },
}

/// Notification sent from the background export worker back to the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportEvent {
    Progress {
        job_id: u64,
        frames_written: usize,
        bytes_written: u64,
        queue_depth: usize,
        peak_queue_depth: usize,
    },
    Finished {
        job_id: u64,
        outcome: ExportOutcome,
        peak_queue_depth: usize,
    },
}

/// Error returned when submitting a frame snapshot on the host thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportSubmitError {
    /// Bounded queue is full; host should keep processing input and retry later or throttle.
    QueueFull,
    /// Export has already been cancelled.
    Cancelled,
    /// Worker channel is closed.
    Disconnected,
}

/// Handle owning a single bounded background export job.
///
/// Dropping this handle cancels the job, closes the queue, and joins the worker thread so no
/// residual task survives window close.
pub struct ExportHandle {
    job_id: u64,
    queue_capacity: usize,
    sender: Option<SyncSender<ExportFrameSnapshot>>,
    events_rx: Receiver<ExportEvent>,
    cancel_flag: Arc<AtomicBool>,
    active_queue: Arc<AtomicUsize>,
    peak_queue: Arc<AtomicUsize>,
    worker: Option<JoinHandle<()>>,
}

impl ExportHandle {
    /// Spawns a background export job backed by a custom [`Write`] sink.
    pub fn spawn_writer<W, F>(
        job_id: u64,
        queue_capacity: usize,
        mut writer: W,
        on_event: F,
    ) -> Self
    where
        W: Write + Send + 'static,
        F: Fn(&ExportEvent) + Send + 'static,
    {
        let cap = queue_capacity.max(1);
        let (tx, rx) = mpsc::sync_channel::<ExportFrameSnapshot>(cap);
        let (ev_tx, ev_rx) = mpsc::channel::<ExportEvent>();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let active_queue = Arc::new(AtomicUsize::new(0));
        let peak_queue = Arc::new(AtomicUsize::new(0));

        let cancel_worker = Arc::clone(&cancel_flag);
        let active_worker = Arc::clone(&active_queue);
        let peak_worker = Arc::clone(&peak_queue);

        let worker = thread::spawn(move || {
            let mut frames_written = 0usize;
            let mut bytes_written = 0u64;
            let mut failed: Option<String> = None;

            for snapshot in rx {
                let qd = active_worker
                    .fetch_sub(1, Ordering::AcqRel)
                    .saturating_sub(1);
                if cancel_worker.load(Ordering::Acquire) {
                    break;
                }
                match write_snapshot(&mut writer, &snapshot) {
                    Ok(n) => {
                        frames_written += 1;
                        bytes_written += n;
                        let event = ExportEvent::Progress {
                            job_id,
                            frames_written,
                            bytes_written,
                            queue_depth: qd,
                            peak_queue_depth: peak_worker.load(Ordering::Acquire),
                        };
                        on_event(&event);
                        let _ = ev_tx.send(event);
                    }
                    Err(err) => {
                        failed = Some(err.to_string());
                        break;
                    }
                }
            }

            let outcome = if cancel_worker.load(Ordering::Acquire) {
                ExportOutcome::Cancelled
            } else if let Some(message) = failed {
                ExportOutcome::Failed { message }
            } else if let Err(err) = writer.flush() {
                ExportOutcome::Failed {
                    message: err.to_string(),
                }
            } else {
                ExportOutcome::Completed {
                    path: None,
                    frames_written,
                    bytes_written,
                }
            };

            let finished = ExportEvent::Finished {
                job_id,
                outcome,
                peak_queue_depth: peak_worker.load(Ordering::Acquire),
            };
            on_event(&finished);
            let _ = ev_tx.send(finished);
        });

        Self {
            job_id,
            queue_capacity: cap,
            sender: Some(tx),
            events_rx: ev_rx,
            cancel_flag,
            active_queue,
            peak_queue,
            worker: Some(worker),
        }
    }

    /// Spawns a background export job that writes to a `.part` temp file and atomically renames
    /// it to `target_path` only after all frames and `flush()` succeed.
    pub fn spawn_file<F>(
        job_id: u64,
        target_path: PathBuf,
        queue_capacity: usize,
        on_event: F,
    ) -> Self
    where
        F: Fn(&ExportEvent) + Send + 'static,
    {
        let cap = queue_capacity.max(1);
        let (tx, rx) = mpsc::sync_channel::<ExportFrameSnapshot>(cap);
        let (ev_tx, ev_rx) = mpsc::channel::<ExportEvent>();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let active_queue = Arc::new(AtomicUsize::new(0));
        let peak_queue = Arc::new(AtomicUsize::new(0));

        let cancel_worker = Arc::clone(&cancel_flag);
        let active_worker = Arc::clone(&active_queue);
        let peak_worker = Arc::clone(&peak_queue);

        let worker = thread::spawn(move || {
            let temp_path = partial_path(&target_path);
            let outcome = match File::create(&temp_path) {
                Err(err) => ExportOutcome::Failed {
                    message: err.to_string(),
                },
                Ok(mut file) => {
                    let mut frames_written = 0usize;
                    let mut bytes_written = 0u64;
                    let mut failed: Option<String> = None;

                    for snapshot in rx {
                        let qd = active_worker
                            .fetch_sub(1, Ordering::AcqRel)
                            .saturating_sub(1);
                        if cancel_worker.load(Ordering::Acquire) {
                            break;
                        }
                        match write_snapshot(&mut file, &snapshot) {
                            Ok(n) => {
                                frames_written += 1;
                                bytes_written += n;
                                let event = ExportEvent::Progress {
                                    job_id,
                                    frames_written,
                                    bytes_written,
                                    queue_depth: qd,
                                    peak_queue_depth: peak_worker.load(Ordering::Acquire),
                                };
                                on_event(&event);
                                let _ = ev_tx.send(event);
                            }
                            Err(err) => {
                                failed = Some(err.to_string());
                                break;
                            }
                        }
                    }

                    drop(file);

                    if cancel_worker.load(Ordering::Acquire) {
                        let _ = fs::remove_file(&temp_path);
                        ExportOutcome::Cancelled
                    } else if let Some(message) = failed {
                        let _ = fs::remove_file(&temp_path);
                        ExportOutcome::Failed { message }
                    } else if let Err(err) = fs::rename(&temp_path, &target_path) {
                        let _ = fs::remove_file(&temp_path);
                        ExportOutcome::Failed {
                            message: err.to_string(),
                        }
                    } else {
                        ExportOutcome::Completed {
                            path: Some(target_path),
                            frames_written,
                            bytes_written,
                        }
                    }
                }
            };

            let finished = ExportEvent::Finished {
                job_id,
                outcome,
                peak_queue_depth: peak_worker.load(Ordering::Acquire),
            };
            on_event(&finished);
            let _ = ev_tx.send(finished);
        });

        Self {
            job_id,
            queue_capacity: cap,
            sender: Some(tx),
            events_rx: ev_rx,
            cancel_flag,
            active_queue,
            peak_queue,
            worker: Some(worker),
        }
    }

    /// Job identifier.
    #[inline]
    pub const fn job_id(&self) -> u64 {
        self.job_id
    }

    /// Configured bounded queue capacity.
    #[inline]
    pub const fn queue_capacity(&self) -> usize {
        self.queue_capacity
    }

    /// Current approximate queue depth.
    #[inline]
    pub fn queue_depth(&self) -> usize {
        self.active_queue.load(Ordering::Acquire)
    }

    /// Highest queue depth observed during this job.
    #[inline]
    pub fn peak_queue_depth(&self) -> usize {
        self.peak_queue.load(Ordering::Acquire)
    }

    /// Non-blocking snapshot submission.
    pub fn try_submit(&self, snapshot: ExportFrameSnapshot) -> Result<(), ExportSubmitError> {
        if self.cancel_flag.load(Ordering::Acquire) {
            return Err(ExportSubmitError::Cancelled);
        }
        let Some(sender) = &self.sender else {
            return Err(ExportSubmitError::Disconnected);
        };
        let depth = self.active_queue.fetch_add(1, Ordering::AcqRel) + 1;
        update_peak(&self.peak_queue, depth);
        match sender.try_send(snapshot) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.active_queue.fetch_sub(1, Ordering::AcqRel);
                Err(ExportSubmitError::QueueFull)
            }
            Err(TrySendError::Disconnected(_)) => {
                self.active_queue.fetch_sub(1, Ordering::AcqRel);
                Err(ExportSubmitError::Disconnected)
            }
        }
    }

    /// Closes the submission channel so the worker drains queued frames and finishes.
    pub fn close_input(&mut self) {
        self.sender.take();
    }

    /// Requests cooperative cancellation of the background worker.
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::Release);
    }

    /// Non-blocking poll for the next worker event.
    pub fn try_recv_event(&self) -> Option<ExportEvent> {
        self.events_rx.try_recv().ok()
    }

    /// Drains all currently queued worker events without blocking.
    pub fn drain_events(&self) -> Vec<ExportEvent> {
        let mut out = Vec::new();
        while let Some(ev) = self.try_recv_event() {
            out.push(ev);
        }
        out
    }

    /// Waits for the worker to finish draining queued frames and returns all remaining events.
    pub fn finish(mut self) -> Vec<ExportEvent> {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.drain_events()
    }

    /// Cancels the worker, drops the sender, and joins the thread immediately.
    pub fn shutdown(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for ExportHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Computes the temporary partial file path used before atomic rename.
pub fn partial_path(target: &Path) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn update_peak(peak: &AtomicUsize, value: usize) {
    let mut cur = peak.load(Ordering::Acquire);
    while value > cur {
        match peak.compare_exchange_weak(cur, value, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
}

fn write_snapshot<W: Write>(writer: &mut W, snapshot: &ExportFrameSnapshot) -> io::Result<u64> {
    let header = [
        (snapshot.index as u32).to_le_bytes(),
        snapshot.width.to_le_bytes(),
        snapshot.height.to_le_bytes(),
    ];
    let mut total = 0u64;
    for chunk in &header {
        writer.write_all(chunk)?;
        total += chunk.len() as u64;
    }
    for &px in snapshot.pixels.iter() {
        let bytes = px.to_le_bytes();
        writer.write_all(&bytes)?;
        total += bytes.len() as u64;
    }
    Ok(total)
}
