//! Separated progress and reliable single-terminal protocol for long-running host tasks.
//!
//! Inspired by `iced`'s `Task::sip` (mapping repeated progress updates and a single final output
//! into distinct messages) and `abortable` (cooperative cancellation handles).
//!
//! This protocol is intended for host-side resource generation and preview analysis where
//! high-frequency intermediate progress may be coalesced/compressed, while terminal outcomes must
//! be delivered reliably and at most once per task.
//!
//! **Note:** Already-committed device writes do *not* honor this cancellation semantic.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Monotonically increasing identifier for a long-running task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(pub u64);

/// Intermediate progress payload emitted during a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskProgress {
    /// Monotonic sequence number within the task used to discard out-of-order updates.
    pub seq: u64,
    /// Number of completed work units.
    pub completed: u64,
    /// Total work units, if known. `None` (or `Some(0)`) indicates an indeterminate total.
    pub total: Option<u64>,
    /// Short human-readable stage label (e.g. `"analyzing"`, `"encoding"`).
    pub stage: String,
}

impl TaskProgress {
    /// Creates a new progress update.
    pub fn new(seq: u64, completed: u64, total: Option<u64>, stage: impl Into<String>) -> Self {
        Self {
            seq,
            completed,
            total,
            stage: stage.into(),
        }
    }

    /// Returns completion percentage (`0..=100`) only when `total` is known and non-zero.
    ///
    /// Returns `None` for unknown totals so callers never display a fake percentage.
    pub fn percent(&self) -> Option<u8> {
        let total = self.total?;
        if total == 0 {
            return None;
        }
        let clamped = self.completed.min(total);
        Some(((clamped.saturating_mul(100)) / total) as u8)
    }
}

/// Unique terminal outcome for a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome<T, E> {
    /// Task finished successfully with output `T`.
    Succeeded(T),
    /// Task failed with error `E`.
    Failed(E),
    /// Task was cancelled before finishing (not applicable to committed device writes).
    Cancelled,
}

/// Message stream separating compressible progress from reliable terminal outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskMessage<T, E> {
    /// Compressible intermediate progress for `task_id`.
    Progress {
        /// Task emitting the update.
        task_id: TaskId,
        /// Latest progress snapshot.
        progress: TaskProgress,
    },
    /// Reliable, single terminal outcome for `task_id`.
    Terminal {
        /// Task that terminated.
        task_id: TaskId,
        /// Final outcome (`Succeeded`, `Failed`, or `Cancelled`).
        outcome: TaskOutcome<T, E>,
    },
}

/// Cooperative cancellation handle for a cancellable host task.
///
/// Committed device writes do not honor this cancellation semantic.
#[derive(Debug, Clone)]
pub struct TaskAbortHandle {
    aborted: Arc<AtomicBool>,
}

impl TaskAbortHandle {
    /// Creates a new non-aborted handle.
    pub fn new() -> Self {
        Self {
            aborted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Requests cooperative cancellation of the associated task.
    pub fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
    }

    /// Returns `true` if cancellation has been requested.
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }
}

impl Default for TaskAbortHandle {
    fn default() -> Self {
        Self::new()
    }
}

/// Bounded progress queue paired with a reliable, deduplicated terminal queue.
///
/// - Intermediate progress updates are bounded by `max_progress_queue` and may be compressed
///   when full or replaced when a newer `seq` arrives for the same task.
/// - Out-of-order progress (`seq <= last_seen_seq`) is discarded.
/// - Each [`TaskId`] can emit at most one terminal message (`Succeeded`, `Failed`, or
///   `Cancelled`). Once terminated, any subsequent progress or terminal messages for that task
///   are ignored.
pub struct TaskChannel<T, E> {
    max_progress_queue: usize,
    progress_queue: VecDeque<(TaskId, TaskProgress)>,
    terminal_queue: VecDeque<(TaskId, TaskOutcome<T, E>)>,
    last_seq: HashMap<TaskId, u64>,
    terminated: HashSet<TaskId>,
}

impl<T, E> TaskChannel<T, E> {
    /// Creates a new channel with the given progress queue capacity (minimum 1).
    pub fn new(max_progress_queue: usize) -> Self {
        Self {
            max_progress_queue: max_progress_queue.max(1),
            progress_queue: VecDeque::new(),
            terminal_queue: VecDeque::new(),
            last_seq: HashMap::new(),
            terminated: HashSet::new(),
        }
    }

    /// Submits a compressible progress update.
    ///
    /// Returns `false` if the task already terminated or the update is out of order
    /// (`seq <= last_seen_seq`).
    pub fn push_progress(&mut self, task_id: TaskId, progress: TaskProgress) -> bool {
        if self.terminated.contains(&task_id) {
            return false;
        }
        if let Some(&prev) = self.last_seq.get(&task_id)
            && progress.seq <= prev
        {
            return false;
        }
        self.last_seq.insert(task_id, progress.seq);

        // Coalesce in-place if this task already has a queued progress item.
        if let Some((_, existing)) = self
            .progress_queue
            .iter_mut()
            .find(|(id, _)| *id == task_id)
        {
            *existing = progress;
            return true;
        }

        if self.progress_queue.len() >= self.max_progress_queue {
            self.progress_queue.pop_front();
        }
        self.progress_queue.push_back((task_id, progress));
        true
    }

    /// Reliably enqueues the unique terminal outcome for `task_id`.
    ///
    /// Returns `true` if this outcome was accepted as the task's sole terminal state,
    /// or `false` if the task already had a terminal outcome recorded.
    pub fn finish(&mut self, task_id: TaskId, outcome: TaskOutcome<T, E>) -> bool {
        if !self.terminated.insert(task_id) {
            return false;
        }
        self.progress_queue.retain(|(id, _)| *id != task_id);
        self.terminal_queue.push_back((task_id, outcome));
        true
    }

    /// Returns `true` if `task_id` has already recorded a terminal outcome.
    pub fn is_terminated(&self, task_id: TaskId) -> bool {
        self.terminated.contains(&task_id)
    }

    /// Drains all queued progress messages followed by all reliable terminal messages.
    pub fn drain(&mut self) -> Vec<TaskMessage<T, E>> {
        let mut out = Vec::with_capacity(self.progress_queue.len() + self.terminal_queue.len());
        while let Some((task_id, progress)) = self.progress_queue.pop_front() {
            out.push(TaskMessage::Progress { task_id, progress });
        }
        while let Some((task_id, outcome)) = self.terminal_queue.pop_front() {
            out.push(TaskMessage::Terminal { task_id, outcome });
        }
        out
    }
}

/// UI-side state tracker that isolates the currently active task from stale tasks.
pub struct TaskTracker<T, E> {
    next_id: u64,
    active_id: Option<TaskId>,
    active_abort: Option<TaskAbortHandle>,
    latest_progress: Option<TaskProgress>,
    terminal: Option<TaskOutcome<T, E>>,
}

impl<T, E> TaskTracker<T, E> {
    /// Creates an idle tracker with no active task.
    pub fn new() -> Self {
        Self {
            next_id: 1,
            active_id: None,
            active_abort: None,
            latest_progress: None,
            terminal: None,
        }
    }

    /// Starts a new active task, cooperatively aborting the previous one if present.
    pub fn start_next(&mut self) -> (TaskId, TaskAbortHandle) {
        if let Some(prev_abort) = self.active_abort.take() {
            prev_abort.abort();
        }
        let id = TaskId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let handle = TaskAbortHandle::new();
        self.active_id = Some(id);
        self.active_abort = Some(handle.clone());
        self.latest_progress = None;
        self.terminal = None;
        (id, handle)
    }

    /// Applies a message only if it belongs to the currently active task.
    ///
    /// Returns `true` if state changed, `false` if ignored (stale task, out-of-order progress,
    /// or duplicate terminal).
    pub fn apply(&mut self, msg: TaskMessage<T, E>) -> bool {
        match msg {
            TaskMessage::Progress { task_id, progress } => {
                if self.active_id != Some(task_id) || self.terminal.is_some() {
                    return false;
                }
                if let Some(current) = &self.latest_progress
                    && progress.seq <= current.seq
                {
                    return false;
                }
                self.latest_progress = Some(progress);
                true
            }
            TaskMessage::Terminal { task_id, outcome } => {
                if self.active_id != Some(task_id) || self.terminal.is_some() {
                    return false;
                }
                self.terminal = Some(outcome);
                self.active_abort = None;
                true
            }
        }
    }

    /// Currently active task ID, if any.
    pub fn active_id(&self) -> Option<TaskId> {
        self.active_id
    }

    /// Latest accepted progress for the active task.
    pub fn latest_progress(&self) -> Option<&TaskProgress> {
        self.latest_progress.as_ref()
    }

    /// Terminal outcome for the active task, if it has finished.
    pub fn terminal(&self) -> Option<&TaskOutcome<T, E>> {
        self.terminal.as_ref()
    }
}

impl<T, E> Default for TaskTracker<T, E> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_total_reports_no_percentage() {
        let unknown = TaskProgress::new(1, 42, None, "analyzing");
        assert_eq!(unknown.percent(), None);

        let zero_total = TaskProgress::new(2, 10, Some(0), "analyzing");
        assert_eq!(zero_total.percent(), None);

        let known = TaskProgress::new(3, 25, Some(50), "encoding");
        assert_eq!(known.percent(), Some(50));

        let clamped = TaskProgress::new(4, 120, Some(100), "encoding");
        assert_eq!(clamped.percent(), Some(100));
    }

    #[test]
    fn out_of_order_progress_is_dropped() {
        let mut ch = TaskChannel::<&str, &str>::new(4);
        let id = TaskId(1);

        assert!(ch.push_progress(id, TaskProgress::new(10, 5, Some(10), "scan")));
        assert!(!ch.push_progress(id, TaskProgress::new(9, 4, Some(10), "scan")));
        assert!(!ch.push_progress(id, TaskProgress::new(10, 6, Some(10), "scan")));
        assert!(ch.push_progress(id, TaskProgress::new(11, 7, Some(10), "scan")));

        let msgs = ch.drain();
        assert_eq!(msgs.len(), 1);
        match &msgs[0] {
            TaskMessage::Progress { task_id, progress } => {
                assert_eq!(*task_id, id);
                assert_eq!(progress.seq, 11);
                assert_eq!(progress.completed, 7);
            }
            _ => panic!("expected progress message"),
        }
    }

    #[test]
    fn full_queue_compresses_progress_but_delivers_terminal_reliably() {
        let mut ch = TaskChannel::<&str, &str>::new(2);
        let t1 = TaskId(1);
        let t2 = TaskId(2);
        let t3 = TaskId(3);

        assert!(ch.push_progress(t1, TaskProgress::new(1, 1, Some(10), "t1")));
        assert!(ch.push_progress(t2, TaskProgress::new(1, 1, Some(10), "t2")));
        // Queue is full; pushing t3 evicts oldest progress (t1).
        assert!(ch.push_progress(t3, TaskProgress::new(1, 1, Some(10), "t3")));
        // Terminal for t1 must still be delivered reliably.
        assert!(ch.finish(t1, TaskOutcome::Succeeded("ok")));

        let msgs = ch.drain();
        assert_eq!(msgs.len(), 3);
        assert!(matches!(msgs[0], TaskMessage::Progress { task_id, .. } if task_id == t2));
        assert!(matches!(msgs[1], TaskMessage::Progress { task_id, .. } if task_id == t3));
        assert!(matches!(
            msgs[2],
            TaskMessage::Terminal {
                task_id,
                outcome: TaskOutcome::Succeeded("ok"),
            } if task_id == t1
        ));
    }

    #[test]
    fn cancel_and_complete_race_keeps_single_terminal_outcome() {
        let mut ch = TaskChannel::<&str, &str>::new(4);
        let id = TaskId(1);

        assert!(ch.push_progress(id, TaskProgress::new(1, 5, Some(10), "work")));
        assert!(ch.finish(id, TaskOutcome::Cancelled));
        // Late completion and progress after cancel are rejected.
        assert!(!ch.finish(id, TaskOutcome::Succeeded("late")));
        assert!(!ch.finish(id, TaskOutcome::Failed("late err")));
        assert!(!ch.push_progress(id, TaskProgress::new(2, 10, Some(10), "work")));

        let msgs = ch.drain();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(
            msgs[0],
            TaskMessage::Terminal {
                task_id,
                outcome: TaskOutcome::Cancelled,
            } if task_id == id
        ));
    }

    #[test]
    fn old_task_progress_cannot_overwrite_new_task() {
        let mut tracker = TaskTracker::<&str, &str>::new();
        let (t1, h1) = tracker.start_next();
        assert!(!h1.is_aborted());

        let (t2, h2) = tracker.start_next();
        assert!(h1.is_aborted());
        assert!(!h2.is_aborted());
        assert_eq!(tracker.active_id(), Some(t2));

        // Stale progress and terminal from t1 are ignored.
        assert!(!tracker.apply(TaskMessage::Progress {
            task_id: t1,
            progress: TaskProgress::new(99, 99, Some(100), "old"),
        }));
        assert!(!tracker.apply(TaskMessage::Terminal {
            task_id: t1,
            outcome: TaskOutcome::Succeeded("old"),
        }));
        assert!(tracker.latest_progress().is_none());
        assert!(tracker.terminal().is_none());

        // Active task t2 updates cleanly and terminates once.
        assert!(tracker.apply(TaskMessage::Progress {
            task_id: t2,
            progress: TaskProgress::new(1, 1, None, "new"),
        }));
        assert_eq!(tracker.latest_progress().unwrap().percent(), None);
        assert!(tracker.apply(TaskMessage::Terminal {
            task_id: t2,
            outcome: TaskOutcome::Succeeded("done"),
        }));
        assert!(!tracker.apply(TaskMessage::Terminal {
            task_id: t2,
            outcome: TaskOutcome::Failed("duplicate"),
        }));
        assert_eq!(tracker.terminal(), Some(&TaskOutcome::Succeeded("done")));
    }
}
