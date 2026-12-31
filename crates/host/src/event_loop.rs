//! Cross-thread message proxy and shutdown contract for the simulator event loop.
//!
//! Inspired by Slint's `EventLoopProxy`: external threads send work through a
//! bounded, cloneable [`EventLoopProxy`] without holding window state.
//! UI execution is restricted to the owner thread that created the
//! [`EventLoopQueue`], and shutdown transitions deterministically reject or
//! drain pending requests so no caller can block forever.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, ThreadId};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// Lifecycle state of a simulator event loop session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventLoopState {
    /// Accepting and executing requests on the owner thread.
    Running,
    /// Shutdown has started; new posts are rejected and pending items are drained.
    Closing,
    /// Fully shut down; all posts fail and no further execution is possible.
    Closed,
}

/// Error returned when a cross-thread dispatch or owner drain is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchError {
    /// The event loop is currently shutting down.
    Closing,
    /// The event loop has already closed.
    Closed,
    /// The bounded queue is at capacity.
    Full,
    /// The queue owner thread is no longer running.
    Disconnected,
    /// Attempted to execute queued UI work from a non-owner thread.
    ThreadMismatch,
}

/// Final outcome delivered exactly once for every accepted request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOutcome {
    /// Executed on the owner thread.
    Executed,
    /// Rejected because the event loop entered `Closing` before execution.
    RejectedClosing,
    /// Rejected because the event loop entered `Closed` before execution.
    RejectedClosed,
}

struct PendingItem<T> {
    message: T,
    outcome_tx: mpsc::SyncSender<RequestOutcome>,
}

struct SharedState<T> {
    session_id: u64,
    capacity: usize,
    owner_thread: ThreadId,
    state: Mutex<Inner<T>>,
}

struct Inner<T> {
    phase: EventLoopState,
    queue: VecDeque<PendingItem<T>>,
}

/// Receipt returned when a request is accepted into the queue.
///
/// Each accepted request receives exactly one [`RequestOutcome`].
pub struct RequestReceipt {
    rx: mpsc::Receiver<RequestOutcome>,
}

impl RequestReceipt {
    /// Blocks until the request is executed or rejected on shutdown.
    pub fn wait(&self) -> RequestOutcome {
        self.rx.recv().unwrap_or(RequestOutcome::RejectedClosed)
    }

    /// Checks whether an outcome is already available without blocking.
    pub fn try_outcome(&self) -> Option<RequestOutcome> {
        match self.rx.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(RequestOutcome::RejectedClosed),
        }
    }
}

/// Cloneable cross-thread handle for submitting work to the simulator event loop.
pub struct EventLoopProxy<T> {
    shared: Arc<SharedState<T>>,
}

impl<T> Clone for EventLoopProxy<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> EventLoopProxy<T> {
    /// Returns the monotonic session identifier of the event loop this proxy targets.
    #[inline]
    pub fn session_id(&self) -> u64 {
        self.shared.session_id
    }

    /// Returns the current lifecycle state of the target event loop.
    pub fn state(&self) -> EventLoopState {
        let inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        inner.phase
    }

    /// Enqueues `message` if the loop is [`EventLoopState::Running`] and has capacity.
    ///
    /// On success, returns a [`RequestReceipt`] that resolves to exactly one
    /// [`RequestOutcome`].
    pub fn post(&self, message: T) -> Result<RequestReceipt, DispatchError> {
        let mut inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());

        match inner.phase {
            EventLoopState::Closing => return Err(DispatchError::Closing),
            EventLoopState::Closed => return Err(DispatchError::Closed),
            EventLoopState::Running => {}
        }

        if inner.queue.len() >= self.shared.capacity {
            return Err(DispatchError::Full);
        }

        let (tx, rx) = mpsc::sync_channel(1);
        inner.queue.push_back(PendingItem {
            message,
            outcome_tx: tx,
        });
        Ok(RequestReceipt { rx })
    }
}

/// Owner-thread queue paired with [`EventLoopProxy`] instances for one window session.
pub struct EventLoopQueue<T> {
    shared: Arc<SharedState<T>>,
}

impl<T> EventLoopQueue<T> {
    /// Creates a new bounded event-loop queue for the current thread.
    ///
    /// Each call allocates a fresh monotonic session ID so reopening a window
    /// never executes leftover requests from a previous session.
    pub fn new(capacity: usize) -> (Self, EventLoopProxy<T>) {
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(SharedState {
            session_id,
            capacity: capacity.max(1),
            owner_thread: thread::current().id(),
            state: Mutex::new(Inner {
                phase: EventLoopState::Running,
                queue: VecDeque::new(),
            }),
        });
        let proxy = EventLoopProxy {
            shared: Arc::clone(&shared),
        };
        (Self { shared }, proxy)
    }

    /// Returns a cloneable cross-thread proxy targeting this session.
    pub fn proxy(&self) -> EventLoopProxy<T> {
        EventLoopProxy {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Returns this queue's monotonic session ID.
    #[inline]
    pub fn session_id(&self) -> u64 {
        self.shared.session_id
    }

    /// Returns the current lifecycle state.
    pub fn state(&self) -> EventLoopState {
        let inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        inner.phase
    }

    /// Returns the number of queued, unexecuted requests.
    pub fn pending_len(&self) -> usize {
        let inner = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        inner.queue.len()
    }

    fn ensure_owner_thread(&self) -> Result<(), DispatchError> {
        if thread::current().id() == self.shared.owner_thread {
            Ok(())
        } else {
            Err(DispatchError::ThreadMismatch)
        }
    }

    /// Executes at most one queued request on the owner thread.
    pub fn drain_one(&self, handler: impl FnOnce(T)) -> Result<bool, DispatchError> {
        self.ensure_owner_thread()?;

        let item = {
            let mut inner = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            match inner.phase {
                EventLoopState::Closing => return Err(DispatchError::Closing),
                EventLoopState::Closed => return Err(DispatchError::Closed),
                EventLoopState::Running => inner.queue.pop_front(),
            }
        };

        let Some(item) = item else {
            return Ok(false);
        };

        handler(item.message);
        let _ = item.outcome_tx.send(RequestOutcome::Executed);
        Ok(true)
    }

    /// Executes all currently queued requests on the owner thread.
    pub fn drain_all(&self, mut handler: impl FnMut(T)) -> Result<usize, DispatchError> {
        self.ensure_owner_thread()?;
        let mut count = 0;
        while self.drain_one(&mut handler)? {
            count += 1;
        }
        Ok(count)
    }

    /// Transitions the session to [`EventLoopState::Closing`] and rejects all
    /// unexecuted pending requests.
    pub fn begin_close(&self) -> usize {
        let rejected = {
            let mut inner = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if inner.phase == EventLoopState::Running {
                inner.phase = EventLoopState::Closing;
            }
            std::mem::take(&mut inner.queue)
        };
        let count = rejected.len();
        for item in rejected {
            let _ = item.outcome_tx.send(RequestOutcome::RejectedClosing);
        }
        count
    }

    /// Transitions the session to [`EventLoopState::Closed`] and rejects any
    /// remaining unexecuted requests.
    pub fn finish_close(&self) -> usize {
        let rejected = {
            let mut inner = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            inner.phase = EventLoopState::Closed;
            std::mem::take(&mut inner.queue)
        };
        let count = rejected.len();
        for item in rejected {
            let _ = item.outcome_tx.send(RequestOutcome::RejectedClosed);
        }
        count
    }
}

impl<T> Drop for EventLoopQueue<T> {
    fn drop(&mut self) {
        let _ = self.finish_close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn concurrent_post_and_close_gives_each_request_one_outcome() {
        let (queue, proxy) = EventLoopQueue::<usize>::new(128);
        let accepted = Arc::new(Mutex::new(Vec::new()));
        let rejected_posts = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for thread_idx in 0..4 {
            let proxy = proxy.clone();
            let accepted = Arc::clone(&accepted);
            let rejected_posts = Arc::clone(&rejected_posts);
            handles.push(thread::spawn(move || {
                for i in 0..20 {
                    match proxy.post(thread_idx * 100 + i) {
                        Ok(receipt) => {
                            let outcome = receipt.wait();
                            accepted.lock().unwrap().push(outcome);
                        }
                        Err(DispatchError::Closing | DispatchError::Closed) => {
                            rejected_posts.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(other) => panic!("unexpected error: {other:?}"),
                    }
                }
            }));
        }

        let mut executed = 0usize;
        for _ in 0..10 {
            executed += queue.drain_all(|_| {}).unwrap();
            thread::yield_now();
        }
        let rejected_on_close = queue.begin_close();
        queue.finish_close();

        for handle in handles {
            handle.join().unwrap();
        }

        let outcomes = accepted.lock().unwrap();
        let outcome_executed = outcomes
            .iter()
            .filter(|o| **o == RequestOutcome::Executed)
            .count();
        let outcome_rejected = outcomes
            .iter()
            .filter(|o| **o != RequestOutcome::Executed)
            .count();

        assert_eq!(outcome_executed, executed);
        assert_eq!(outcome_rejected, rejected_on_close);
        assert_eq!(
            outcomes.len() + rejected_posts.load(Ordering::Relaxed),
            4 * 20
        );
    }

    #[test]
    fn post_after_close_fails_and_reopen_ignores_old_session() {
        let (old_queue, old_proxy) = EventLoopQueue::<&'static str>::new(4);
        let pending = old_proxy.post("stale").unwrap();
        assert_eq!(old_queue.begin_close(), 1);
        assert_eq!(pending.wait(), RequestOutcome::RejectedClosing);
        assert_eq!(old_proxy.post("during-close").err(), Some(DispatchError::Closing));

        old_queue.finish_close();
        assert_eq!(old_proxy.post("after-close").err(), Some(DispatchError::Closed));
        assert_eq!(old_queue.drain_one(|_| {}).err(), Some(DispatchError::Closed));

        let (new_queue, new_proxy) = EventLoopQueue::<&'static str>::new(4);
        assert_ne!(old_queue.session_id(), new_queue.session_id());
        let mut seen = Vec::new();
        assert_eq!(new_queue.drain_all(|msg| seen.push(msg)).unwrap(), 0);
        assert!(seen.is_empty());

        let fresh = new_proxy.post("fresh").unwrap();
        assert_eq!(new_queue.drain_all(|msg| seen.push(msg)).unwrap(), 1);
        assert_eq!(seen, vec!["fresh"]);
        assert_eq!(fresh.wait(), RequestOutcome::Executed);
    }

    #[test]
    fn bounded_capacity_and_owner_thread_guard() {
        let (queue, proxy) = EventLoopQueue::<usize>::new(2);
        let r1 = proxy.post(1).unwrap();
        let r2 = proxy.post(2).unwrap();
        assert_eq!(proxy.post(3).err(), Some(DispatchError::Full));

        let queue_ref = &queue;
        let thread_err = thread::scope(|s| {
            s.spawn(|| queue_ref.drain_one(|_| {}))
                .join()
                .unwrap()
        });
        assert_eq!(thread_err, Err(DispatchError::ThreadMismatch));

        let mut seen = Vec::new();
        assert_eq!(queue.drain_all(|v| seen.push(v)).unwrap(), 2);
        assert_eq!(seen, vec![1, 2]);
        assert_eq!(r1.wait(), RequestOutcome::Executed);
        assert_eq!(r2.wait(), RequestOutcome::Executed);
    }
}
