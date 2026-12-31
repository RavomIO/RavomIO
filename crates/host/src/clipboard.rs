//! Replaceable clipboard interface with host-acknowledged copy/cut semantics.
//!
//! Copy and cut actions wait for a host write acknowledgement keyed by
//! [`ClipboardRequestId`] and the source text version before emitting a
//! success notice or deleting a cut selection. When the host does not support
//! clipboard writes, actions are disabled.

use std::ops::Range;

/// Monotonic identifier correlating a clipboard write request with its host ack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClipboardRequestId(pub u64);

/// Kind of clipboard operation initiated by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardAction {
    Copy,
    Cut,
}

/// Result returned by a clipboard backend for a write request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardWriteResult {
    /// Host confirmed the text was written to the system clipboard.
    Written,
    /// Host rejected the write request (permission denied, empty buffer, etc.).
    Rejected,
    /// Host did not respond before the deadline.
    TimedOut,
    /// Host does not support clipboard writes.
    Unsupported,
}

/// Errors returned synchronously when attempting to initiate a clipboard action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardError {
    Unsupported,
    EmptySelection,
    InvalidSelection,
}

/// User-facing status notices emitted once per completed or failed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardNotice {
    Copied(ClipboardRequestId),
    Cut(ClipboardRequestId),
    CopyFailed(ClipboardRequestId, ClipboardWriteResult),
    CutFailed(ClipboardRequestId, ClipboardWriteResult),
    /// Cut write succeeded, but the text version or selection changed before ack.
    CutSkippedSelectionChanged(ClipboardRequestId),
}

/// Replaceable clipboard backend for simulator logs and editable previews.
pub trait ClipboardBackend {
    /// Returns `true` if the host supports clipboard writes.
    fn is_supported(&self) -> bool;

    /// Submits an asynchronous write request for `text`.
    fn write_text(
        &mut self,
        request_id: ClipboardRequestId,
        text: &str,
    ) -> Result<(), ClipboardError>;

    /// Polls for a completed host acknowledgement, if any.
    ///
    /// Backends may deliver acknowledgements out of order.
    fn poll_result(&mut self) -> Option<(ClipboardRequestId, ClipboardWriteResult)>;
}

/// In-flight clipboard request awaiting host acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingRequest {
    id: ClipboardRequestId,
    action: ClipboardAction,
    doc_version: u64,
    selection: Range<usize>,
    started_at_ms: u64,
}

/// Coordinates copy/cut requests, version matching, timeouts, and one-shot notices.
#[derive(Debug)]
pub struct ClipboardCoordinator {
    next_id: u64,
    timeout_ms: u64,
    pending: Option<PendingRequest>,
}

impl ClipboardCoordinator {
    /// Creates a new coordinator with the given write-acknowledgement timeout in milliseconds.
    pub fn new(timeout_ms: u64) -> Self {
        Self {
            next_id: 1,
            timeout_ms,
            pending: None,
        }
    }

    /// Returns whether copy/cut actions should be enabled for `backend`.
    #[inline]
    pub fn actions_enabled(&self, backend: &impl ClipboardBackend) -> bool {
        backend.is_supported()
    }

    /// Returns the currently active pending request ID, if any.
    #[inline]
    pub fn pending_request_id(&self) -> Option<ClipboardRequestId> {
        self.pending.as_ref().map(|p| p.id)
    }

    /// Starts a copy action for `text[selection]`.
    pub fn begin_copy(
        &mut self,
        backend: &mut impl ClipboardBackend,
        text: &str,
        doc_version: u64,
        selection: Range<usize>,
        now_ms: u64,
    ) -> Result<ClipboardRequestId, ClipboardError> {
        self.begin(backend, ClipboardAction::Copy, text, doc_version, selection, now_ms)
    }

    /// Starts a cut action for `text[selection]`.
    ///
    /// The selection is only removed after the host confirms the write while
    /// both `doc_version` and `selection` remain unchanged.
    pub fn begin_cut(
        &mut self,
        backend: &mut impl ClipboardBackend,
        text: &str,
        doc_version: u64,
        selection: Range<usize>,
        now_ms: u64,
    ) -> Result<ClipboardRequestId, ClipboardError> {
        self.begin(backend, ClipboardAction::Cut, text, doc_version, selection, now_ms)
    }

    fn begin(
        &mut self,
        backend: &mut impl ClipboardBackend,
        action: ClipboardAction,
        text: &str,
        doc_version: u64,
        selection: Range<usize>,
        now_ms: u64,
    ) -> Result<ClipboardRequestId, ClipboardError> {
        if !backend.is_supported() {
            return Err(ClipboardError::Unsupported);
        }
        if selection.start > selection.end
            || selection.end > text.len()
            || !text.is_char_boundary(selection.start)
            || !text.is_char_boundary(selection.end)
        {
            return Err(ClipboardError::InvalidSelection);
        }
        if selection.is_empty() {
            return Err(ClipboardError::EmptySelection);
        }

        let id = ClipboardRequestId(self.next_id);
        self.next_id += 1;

        backend.write_text(id, &text[selection.clone()])?;
        self.pending = Some(PendingRequest {
            id,
            action,
            doc_version,
            selection,
            started_at_ms: now_ms,
        });
        Ok(id)
    }

    /// Polls `backend` for acknowledgements and checks timeouts.
    ///
    /// Stale or out-of-order acknowledgements are discarded without mutating
    /// state. Each request emits at most one notice.
    pub fn poll(
        &mut self,
        backend: &mut impl ClipboardBackend,
        now_ms: u64,
        current_doc_version: u64,
        current_selection: Range<usize>,
        text: &mut String,
    ) -> Vec<ClipboardNotice> {
        let mut notices = Vec::new();

        while let Some((ack_id, result)) = backend.poll_result() {
            let Some(ref pending) = self.pending else {
                continue;
            };
            if ack_id != pending.id {
                // Ignore stale or out-of-order ack.
                continue;
            }
            let pending = self.pending.take().expect("checked above");
            match (pending.action, result) {
                (ClipboardAction::Copy, ClipboardWriteResult::Written) => {
                    notices.push(ClipboardNotice::Copied(pending.id));
                }
                (ClipboardAction::Copy, err) => {
                    notices.push(ClipboardNotice::CopyFailed(pending.id, err));
                }
                (ClipboardAction::Cut, ClipboardWriteResult::Written) => {
                    if current_doc_version == pending.doc_version
                        && current_selection == pending.selection
                        && pending.selection.end <= text.len()
                        && text.is_char_boundary(pending.selection.start)
                        && text.is_char_boundary(pending.selection.end)
                    {
                        text.drain(pending.selection);
                        notices.push(ClipboardNotice::Cut(pending.id));
                    } else {
                        notices.push(ClipboardNotice::CutSkippedSelectionChanged(pending.id));
                    }
                }
                (ClipboardAction::Cut, err) => {
                    notices.push(ClipboardNotice::CutFailed(pending.id, err));
                }
            }
        }

        if let Some(ref pending) = self.pending
            && now_ms.saturating_sub(pending.started_at_ms) >= self.timeout_ms
        {
            let pending = self.pending.take().expect("checked above");
            let notice = match pending.action {
                ClipboardAction::Copy => {
                    ClipboardNotice::CopyFailed(pending.id, ClipboardWriteResult::TimedOut)
                }
                ClipboardAction::Cut => {
                    ClipboardNotice::CutFailed(pending.id, ClipboardWriteResult::TimedOut)
                }
            };
            notices.push(notice);
        }

        notices
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeClipboardBackend {
        supported: bool,
        submitted: Vec<(ClipboardRequestId, String)>,
        acks: VecDeque<(ClipboardRequestId, ClipboardWriteResult)>,
    }

    impl FakeClipboardBackend {
        fn new(supported: bool) -> Self {
            Self {
                supported,
                submitted: Vec::new(),
                acks: VecDeque::new(),
            }
        }

        fn push_ack(&mut self, id: ClipboardRequestId, result: ClipboardWriteResult) {
            self.acks.push_back((id, result));
        }
    }

    impl ClipboardBackend for FakeClipboardBackend {
        fn is_supported(&self) -> bool {
            self.supported
        }

        fn write_text(
            &mut self,
            request_id: ClipboardRequestId,
            text: &str,
        ) -> Result<(), ClipboardError> {
            if !self.supported {
                return Err(ClipboardError::Unsupported);
            }
            self.submitted.push((request_id, text.to_owned()));
            Ok(())
        }

        fn poll_result(&mut self) -> Option<(ClipboardRequestId, ClipboardWriteResult)> {
            self.acks.pop_front()
        }
    }

    #[test]
    fn unsupported_backend_disables_actions() {
        let mut backend = FakeClipboardBackend::new(false);
        let mut coord = ClipboardCoordinator::new(500);
        assert!(!coord.actions_enabled(&backend));
        assert_eq!(
            coord.begin_copy(&mut backend, "hello", 1, 0..5, 0),
            Err(ClipboardError::Unsupported)
        );
        assert_eq!(
            coord.begin_cut(&mut backend, "hello", 1, 0..5, 0),
            Err(ClipboardError::Unsupported)
        );
    }

    #[test]
    fn rejected_cut_preserves_original_text() {
        let mut backend = FakeClipboardBackend::new(true);
        let mut coord = ClipboardCoordinator::new(500);
        let mut text = String::from("hello world");

        let id = coord.begin_cut(&mut backend, &text, 1, 0..5, 100).unwrap();
        backend.push_ack(id, ClipboardWriteResult::Rejected);

        let notices = coord.poll(&mut backend, 150, 1, 0..5, &mut text);
        assert_eq!(
            notices,
            vec![ClipboardNotice::CutFailed(id, ClipboardWriteResult::Rejected)]
        );
        assert_eq!(text, "hello world");
    }

    #[test]
    fn timeout_preserves_text_and_ignores_late_ack() {
        let mut backend = FakeClipboardBackend::new(true);
        let mut coord = ClipboardCoordinator::new(500);
        let mut text = String::from("hello world");

        let id = coord.begin_cut(&mut backend, &text, 1, 0..5, 100).unwrap();
        let notices = coord.poll(&mut backend, 600, 1, 0..5, &mut text);
        assert_eq!(
            notices,
            vec![ClipboardNotice::CutFailed(id, ClipboardWriteResult::TimedOut)]
        );
        assert_eq!(text, "hello world");

        // Late ack must not delete text or emit another notice.
        backend.push_ack(id, ClipboardWriteResult::Written);
        let notices = coord.poll(&mut backend, 700, 1, 0..5, &mut text);
        assert!(notices.is_empty());
        assert_eq!(text, "hello world");
    }

    #[test]
    fn out_of_order_ack_does_not_overwrite_newer_request() {
        let mut backend = FakeClipboardBackend::new(true);
        let mut coord = ClipboardCoordinator::new(500);
        let mut text = String::from("abcdef");

        let id1 = coord.begin_copy(&mut backend, &text, 1, 0..3, 0).unwrap();
        let id2 = coord.begin_copy(&mut backend, &text, 2, 3..6, 10).unwrap();

        // Stale ack for id1 arrives before id2.
        backend.push_ack(id1, ClipboardWriteResult::Rejected);
        let notices = coord.poll(&mut backend, 20, 2, 3..6, &mut text);
        assert!(notices.is_empty());
        assert_eq!(coord.pending_request_id(), Some(id2));

        // Ack for id2 arrives twice; success notice must only appear once.
        backend.push_ack(id2, ClipboardWriteResult::Written);
        backend.push_ack(id2, ClipboardWriteResult::Written);
        let notices = coord.poll(&mut backend, 30, 2, 3..6, &mut text);
        assert_eq!(notices, vec![ClipboardNotice::Copied(id2)]);
    }

    #[test]
    fn cut_skips_deletion_if_selection_or_version_changed() {
        let mut backend = FakeClipboardBackend::new(true);
        let mut coord = ClipboardCoordinator::new(500);
        let mut text = String::from("hello world");

        let id = coord.begin_cut(&mut backend, &text, 1, 0..5, 0).unwrap();
        backend.push_ack(id, ClipboardWriteResult::Written);

        // Selection changed while waiting for host ack.
        let notices = coord.poll(&mut backend, 50, 1, 6..11, &mut text);
        assert_eq!(notices, vec![ClipboardNotice::CutSkippedSelectionChanged(id)]);
        assert_eq!(text, "hello world");

        // Version changed while selection stayed the same.
        let id2 = coord.begin_cut(&mut backend, &text, 2, 0..5, 100).unwrap();
        backend.push_ack(id2, ClipboardWriteResult::Written);
        let notices = coord.poll(&mut backend, 120, 3, 0..5, &mut text);
        assert_eq!(notices, vec![ClipboardNotice::CutSkippedSelectionChanged(id2)]);
        assert_eq!(text, "hello world");
    }

    #[test]
    fn cut_deletes_selection_when_ack_matches_version_and_selection() {
        let mut backend = FakeClipboardBackend::new(true);
        let mut coord = ClipboardCoordinator::new(500);
        let mut text = String::from("hello world");

        let id = coord.begin_cut(&mut backend, &text, 4, 0..6, 0).unwrap();
        backend.push_ack(id, ClipboardWriteResult::Written);
        let notices = coord.poll(&mut backend, 20, 4, 0..6, &mut text);
        assert_eq!(notices, vec![ClipboardNotice::Cut(id)]);
        assert_eq!(text, "world");
    }
}
