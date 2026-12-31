//! Idling-resource registry for headless UI tests.
//!
//! Tracks asynchronous work that a frame/animation loop cannot observe directly
//! (e.g. image decoding or background loads), distinguishing one-shot tasks from
//! continuous subscriptions so tests can wait for real completion instead of
//! relying on fixed sleeps.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Classification of a registered asynchronous task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdlingKind {
    /// One-shot work (e.g. async decode, initial fetch) that blocks stability.
    OneShot,
    /// Continuous subscription (e.g. telemetry stream) that never blocks stability.
    Continuous,
}

/// Unique identifier for a registered idling resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IdlingId(pub u64);

/// Snapshot of a still-busy resource reported on timeout or inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusySource {
    pub id: IdlingId,
    pub label: String,
    pub kind: IdlingKind,
    pub registered_at: Instant,
}

/// Returned when [`IdlingRegistry::wait_until_idle`] exceeds its host timeout.
#[derive(Debug, Clone)]
pub struct IdlingTimeoutError {
    pub elapsed: Duration,
    pub busy: Vec<BusySource>,
}

impl fmt::Display for IdlingTimeoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "timed out waiting for idling resources after {:?}; still busy: [",
            self.elapsed
        )?;
        for (i, src) in self.busy.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}(#{})", src.label, src.id.0)?;
        }
        write!(f, "]")
    }
}

impl std::error::Error for IdlingTimeoutError {}

struct Inner {
    entries: Mutex<Vec<BusySource>>,
    cv: Condvar,
    next_id: AtomicU64,
}

/// Thread-safe registry of active asynchronous tasks for headless tests.
#[derive(Clone)]
pub struct IdlingRegistry {
    inner: Arc<Inner>,
}

impl Default for IdlingRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl IdlingRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                entries: Mutex::new(Vec::new()),
                cv: Condvar::new(),
                next_id: AtomicU64::new(1),
            }),
        }
    }

    /// Registers a task with the given `label` and [`IdlingKind`].
    ///
    /// The returned [`IdlingGuard`] releases the entry automatically when
    /// dropped (normal completion, cancellation, error, or page exit).
    pub fn register(&self, label: impl Into<String>, kind: IdlingKind) -> IdlingGuard {
        let id = IdlingId(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let entry = BusySource {
            id,
            label: label.into(),
            kind,
            registered_at: Instant::now(),
        };
        let mut entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.push(entry);
        IdlingGuard {
            inner: Arc::clone(&self.inner),
            id,
            released: AtomicBool::new(false),
        }
    }

    /// Convenience wrapper for [`IdlingKind::OneShot`].
    pub fn register_one_shot(&self, label: impl Into<String>) -> IdlingGuard {
        self.register(label, IdlingKind::OneShot)
    }

    /// Convenience wrapper for [`IdlingKind::Continuous`].
    pub fn register_continuous(&self, label: impl Into<String>) -> IdlingGuard {
        self.register(label, IdlingKind::Continuous)
    }

    /// Returns `true` when no [`IdlingKind::OneShot`] tasks remain active.
    ///
    /// [`IdlingKind::Continuous`] subscriptions do not block idleness.
    pub fn is_idle(&self) -> bool {
        let entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        !entries.iter().any(|e| e.kind == IdlingKind::OneShot)
    }

    /// Returns snapshots of all currently active [`IdlingKind::OneShot`] sources.
    pub fn busy_sources(&self) -> Vec<BusySource> {
        let entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .filter(|e| e.kind == IdlingKind::OneShot)
            .cloned()
            .collect()
    }

    /// Returns total registered entries, including [`IdlingKind::Continuous`].
    pub fn active_count(&self) -> usize {
        self.inner
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Waits until no [`IdlingKind::OneShot`] tasks remain active, bounded by a
    /// host monotonic clock (`Instant::now()`) timeout so a paused virtual clock
    /// can never hang the test forever.
    pub fn wait_until_idle(
        &self,
        timeout: Duration,
        mut on_poll: impl FnMut(),
    ) -> Result<(), IdlingTimeoutError> {
        let start = Instant::now();
        let deadline = start + timeout;
        let poll_slice = Duration::from_millis(2);

        loop {
            let entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            if !entries.iter().any(|e| e.kind == IdlingKind::OneShot) {
                return Ok(());
            }

            let now = Instant::now();
            if now >= deadline {
                let busy = entries
                    .iter()
                    .filter(|e| e.kind == IdlingKind::OneShot)
                    .cloned()
                    .collect();
                return Err(IdlingTimeoutError {
                    elapsed: now.saturating_duration_since(start),
                    busy,
                });
            }

            let wait = (deadline - now).min(poll_slice);
            let _ = self
                .inner
                .cv
                .wait_timeout(entries, wait)
                .unwrap_or_else(|e| e.into_inner());

            on_poll();
        }
    }
}

/// RAII token that keeps an idling resource active until dropped or released.
pub struct IdlingGuard {
    inner: Arc<Inner>,
    id: IdlingId,
    released: AtomicBool,
}

impl IdlingGuard {
    /// Identifier of this registration.
    pub fn id(&self) -> IdlingId {
        self.id
    }

    /// Explicitly releases the registration before drop.
    pub fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = entries.iter().position(|e| e.id == self.id) {
            entries.swap_remove(pos);
        }
        self.inner.cv.notify_all();
    }

    /// Releases the registration on task cancellation.
    pub fn cancel(self) {
        self.release();
    }

    /// Releases the registration on task failure.
    pub fn fail(self) {
        self.release();
    }
}

impl Drop for IdlingGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn waits_for_one_shot_async_work_before_returning_idle() {
        let registry = IdlingRegistry::new();
        let guard = registry.register_one_shot("avatar-decode");
        let completed = Arc::new(AtomicBool::new(false));
        let completed_worker = Arc::clone(&completed);

        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            completed_worker.store(true, Ordering::Release);
            drop(guard);
        });

        let mut polls = 0usize;
        registry
            .wait_until_idle(Duration::from_secs(1), || polls += 1)
            .expect("should become idle after async decode completes");

        assert!(completed.load(Ordering::Acquire));
        assert!(registry.is_idle());
        assert!(polls >= 1);
        handle.join().unwrap();
    }

    #[test]
    fn continuous_subscription_does_not_block_stability() {
        let registry = IdlingRegistry::new();
        let _telemetry = registry.register_continuous("fps-telemetry");

        assert_eq!(registry.active_count(), 1);
        assert!(registry.is_idle());
        assert!(registry.busy_sources().is_empty());
        registry
            .wait_until_idle(Duration::from_millis(20), || {})
            .expect("continuous telemetry must not block stability");
    }

    #[test]
    fn cancel_fail_and_drop_all_release_registration() {
        let registry = IdlingRegistry::new();

        let g_cancel = registry.register_one_shot("cancelled-load");
        assert!(!registry.is_idle());
        g_cancel.cancel();
        assert!(registry.is_idle());

        let g_fail = registry.register_one_shot("failed-decode");
        assert!(!registry.is_idle());
        g_fail.fail();
        assert!(registry.is_idle());

        {
            let _g_page_exit = registry.register_one_shot("page-exit-task");
            assert!(!registry.is_idle());
        }
        assert!(registry.is_idle());
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn host_timeout_lists_busy_sources_even_without_virtual_clock_progress() {
        let registry = IdlingRegistry::new();
        let _a = registry.register_one_shot("hero-image-decode");
        let _b = registry.register_one_shot("font-subset-load");
        let _c = registry.register_continuous("telemetry-stream");

        let err = registry
            .wait_until_idle(Duration::from_millis(15), || {
                // Simulate a paused virtual clock: no progress occurs here.
            })
            .expect_err("must time out on host monotonic clock");

        assert!(err.elapsed >= Duration::from_millis(15));
        assert_eq!(err.busy.len(), 2);
        let msg = err.to_string();
        assert!(msg.contains("hero-image-decode"), "got: {msg}");
        assert!(msg.contains("font-subset-load"), "got: {msg}");
        assert!(!msg.contains("telemetry-stream"), "got: {msg}");
    }
}
