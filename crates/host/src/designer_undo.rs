//! Per-document undo/redo history with continuous drag coalescing for the designer.
//!
//! Separated from any device-side draft undo: each document (keyed by resource ID)
//! owns its own undo/redo stacks, dirty state relative to the last save point, and
//! a generation counter incremented on external file replacement so stale operations
//! are never replayed onto replaced node trees.

use std::collections::BTreeMap;

/// Resource identifier for a designer document.
pub type DocId = String;

/// Identifier of a widget node within a designer document.
pub type NodeId = u64;

/// Monotonic generation incremented when a document is replaced externally.
pub type DocGeneration = u64;

/// A single node move within a multi-selection alignment batch: `(node_id, from, to)`.
pub type AlignMove = (NodeId, (i32, i32), (i32, i32));

/// A single atomic designer transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditKind {
    /// A single drag gesture coalesced from start to final position.
    Move {
        node_id: NodeId,
        from: (i32, i32),
        to: (i32, i32),
    },
    /// A single property inspector edit.
    Property {
        node_id: NodeId,
        field: String,
        from: String,
        to: String,
    },
    /// A multi-selection alignment batch committed as one transaction.
    Align { moves: Vec<AlignMove> },
}

/// A versioned edit operation bound to a document generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditOp {
    pub generation: DocGeneration,
    pub kind: EditKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveDrag {
    node_id: NodeId,
    origin: (i32, i32),
    current: (i32, i32),
}

/// Undo/redo state for a single designer document.
#[derive(Debug, Clone)]
struct DocumentHistory {
    generation: DocGeneration,
    undo_stack: Vec<EditOp>,
    redo_stack: Vec<EditOp>,
    saved_depth: Option<usize>,
    active_drag: Option<ActiveDrag>,
}

impl Default for DocumentHistory {
    fn default() -> Self {
        Self {
            generation: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            saved_depth: Some(0),
            active_drag: None,
        }
    }
}

impl DocumentHistory {
    fn push(&mut self, kind: EditKind) {
        if let Some(saved) = self.saved_depth
            && self.undo_stack.len() < saved
        {
            // Diverged from the previously saved branch; save point is unreachable.
            self.saved_depth = None;
        }
        self.undo_stack.push(EditOp {
            generation: self.generation,
            kind,
        });
        self.redo_stack.clear();
    }

    fn is_dirty(&self) -> bool {
        let drag_dirty = self
            .active_drag
            .is_some_and(|drag| drag.origin != drag.current);
        drag_dirty || self.saved_depth != Some(self.undo_stack.len())
    }
}

/// Manages per-document undo/redo stacks keyed by resource ID.
#[derive(Debug, Default)]
pub struct DesignerUndoManager {
    histories: BTreeMap<DocId, DocumentHistory>,
    active_doc: Option<DocId>,
}

impl DesignerUndoManager {
    /// Creates an empty undo manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Switches the active document context, creating its history on first access.
    pub fn set_active_doc(&mut self, doc_id: impl Into<DocId>) {
        let id = doc_id.into();
        self.histories.entry(id.clone()).or_default();
        self.active_doc = Some(id);
    }

    /// Returns the currently active document resource ID, if any.
    pub fn active_doc(&self) -> Option<&str> {
        self.active_doc.as_deref()
    }

    /// Starts tracking a continuous drag gesture for `node_id` in `doc_id`.
    pub fn begin_drag(&mut self, doc_id: &str, node_id: NodeId, origin: (i32, i32)) {
        let history = self.history_mut(doc_id);
        history.active_drag = Some(ActiveDrag {
            node_id,
            origin,
            current: origin,
        });
    }

    /// Updates the in-flight drag position without pushing an intermediate undo entry.
    pub fn update_drag(&mut self, doc_id: &str, current: (i32, i32)) {
        if let Some(drag) = self
            .histories
            .get_mut(doc_id)
            .and_then(|h| h.active_drag.as_mut())
        {
            drag.current = current;
        }
    }

    /// Commits the in-flight drag as a single coalesced `Move` transaction.
    ///
    /// Returns `true` if a non-zero move was recorded.
    pub fn commit_drag(&mut self, doc_id: &str) -> bool {
        let history = self.history_mut(doc_id);
        let Some(drag) = history.active_drag.take() else {
            return false;
        };
        if drag.origin == drag.current {
            return false;
        }
        history.push(EditKind::Move {
            node_id: drag.node_id,
            from: drag.origin,
            to: drag.current,
        });
        true
    }

    /// Cancels the in-flight drag without leaving any undo record.
    ///
    /// Returns `Some((node_id, origin))` so the caller can restore the node's position.
    pub fn cancel_drag(&mut self, doc_id: &str) -> Option<(NodeId, (i32, i32))> {
        let drag = self.histories.get_mut(doc_id)?.active_drag.take()?;
        Some((drag.node_id, drag.origin))
    }

    /// Records a single property edit transaction. No-op when `from == to`.
    pub fn record_property(
        &mut self,
        doc_id: &str,
        node_id: NodeId,
        field: impl Into<String>,
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> bool {
        let from = from.into();
        let to = to.into();
        if from == to {
            return false;
        }
        self.history_mut(doc_id).push(EditKind::Property {
            node_id,
            field: field.into(),
            from,
            to,
        });
        true
    }

    /// Records a multi-selection alignment as a single transaction.
    ///
    /// Zero-delta entries are dropped; if none remain, no transaction is recorded.
    pub fn record_align(&mut self, doc_id: &str, moves: Vec<AlignMove>) -> bool {
        let moves: Vec<_> = moves
            .into_iter()
            .filter(|(_, from, to)| from != to)
            .collect();
        if moves.is_empty() {
            return false;
        }
        self.history_mut(doc_id).push(EditKind::Align { moves });
        true
    }

    /// Pops and returns the latest undo operation for `doc_id` if it belongs to the
    /// document's current generation.
    pub fn undo(&mut self, doc_id: &str) -> Option<EditOp> {
        let history = self.histories.get_mut(doc_id)?;
        let op = history.undo_stack.pop()?;
        if op.generation != history.generation {
            history.undo_stack.clear();
            history.redo_stack.clear();
            history.saved_depth = Some(0);
            return None;
        }
        history.redo_stack.push(op.clone());
        Some(op)
    }

    /// Re-applies and returns the latest undone operation for `doc_id` if it belongs
    /// to the document's current generation.
    pub fn redo(&mut self, doc_id: &str) -> Option<EditOp> {
        let history = self.histories.get_mut(doc_id)?;
        let op = history.redo_stack.pop()?;
        if op.generation != history.generation {
            history.undo_stack.clear();
            history.redo_stack.clear();
            history.saved_depth = Some(0);
            return None;
        }
        history.undo_stack.push(op.clone());
        Some(op)
    }

    /// Marks the current state of `doc_id` as saved.
    pub fn mark_saved(&mut self, doc_id: &str) {
        let history = self.history_mut(doc_id);
        history.saved_depth = Some(history.undo_stack.len());
    }

    /// Returns `true` if `doc_id` has unsaved changes.
    pub fn is_dirty(&self, doc_id: &str) -> bool {
        self.histories.get(doc_id).is_some_and(DocumentHistory::is_dirty)
    }

    /// Handles external file replacement: advances the document generation, clears
    /// stale undo/redo/drag state, and resets the save point so old operations cannot
    /// be applied to new nodes.
    pub fn replace_document(&mut self, doc_id: &str) -> DocGeneration {
        let history = self.history_mut(doc_id);
        history.generation = history.generation.saturating_add(1);
        history.undo_stack.clear();
        history.redo_stack.clear();
        history.active_drag = None;
        history.saved_depth = Some(0);
        history.generation
    }

    /// Current generation counter for `doc_id`.
    pub fn generation(&self, doc_id: &str) -> DocGeneration {
        self.histories.get(doc_id).map_or(0, |h| h.generation)
    }

    /// Number of undo entries currently recorded for `doc_id`.
    pub fn undo_len(&self, doc_id: &str) -> usize {
        self.histories.get(doc_id).map_or(0, |h| h.undo_stack.len())
    }

    /// Number of redo entries currently available for `doc_id`.
    pub fn redo_len(&self, doc_id: &str) -> usize {
        self.histories.get(doc_id).map_or(0, |h| h.redo_stack.len())
    }

    fn history_mut(&mut self, doc_id: &str) -> &mut DocumentHistory {
        self.histories.entry(doc_id.to_owned()).or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interleaved_edits_undo_per_document() {
        let mut mgr = DesignerUndoManager::new();
        mgr.set_active_doc("home.ui");
        mgr.record_property("home.ui", 1, "text", "Old", "Home");

        mgr.set_active_doc("settings.ui");
        mgr.begin_drag("settings.ui", 2, (10, 20));
        mgr.update_drag("settings.ui", (15, 25));
        mgr.update_drag("settings.ui", (30, 40));
        assert!(mgr.commit_drag("settings.ui"));

        mgr.set_active_doc("home.ui");
        assert!(mgr.record_align(
            "home.ui",
            vec![(1, (0, 0), (10, 0)), (3, (5, 0), (10, 0)), (4, (10, 0), (10, 0))]
        ));

        assert_eq!(mgr.undo_len("home.ui"), 2);
        assert_eq!(mgr.undo_len("settings.ui"), 1);

        // Undo only affects the specified document.
        let op = mgr.undo("home.ui").unwrap();
        assert_eq!(
            op.kind,
            EditKind::Align {
                moves: vec![(1, (0, 0), (10, 0)), (3, (5, 0), (10, 0))]
            }
        );
        assert_eq!(mgr.undo_len("home.ui"), 1);
        assert_eq!(mgr.undo_len("settings.ui"), 1);

        let settings_op = mgr.undo("settings.ui").unwrap();
        assert_eq!(
            settings_op.kind,
            EditKind::Move {
                node_id: 2,
                from: (10, 20),
                to: (30, 40),
            }
        );
        assert_eq!(mgr.undo_len("settings.ui"), 0);
        assert_eq!(mgr.undo_len("home.ui"), 1);
    }

    #[test]
    fn cancel_drag_leaves_no_record_and_restores_origin() {
        let mut mgr = DesignerUndoManager::new();
        mgr.set_active_doc("panel.ui");
        assert!(!mgr.is_dirty("panel.ui"));

        mgr.begin_drag("panel.ui", 7, (12, 24));
        mgr.update_drag("panel.ui", (80, 90));
        assert!(mgr.is_dirty("panel.ui"));

        assert_eq!(mgr.cancel_drag("panel.ui"), Some((7, (12, 24))));
        assert_eq!(mgr.undo_len("panel.ui"), 0);
        assert!(!mgr.is_dirty("panel.ui"));
        assert!(!mgr.commit_drag("panel.ui"));
    }

    #[test]
    fn dirty_state_tracks_save_point_across_undo_redo_and_branching() {
        let mut mgr = DesignerUndoManager::new();
        mgr.set_active_doc("doc.ui");
        assert!(!mgr.is_dirty("doc.ui"));

        mgr.record_property("doc.ui", 1, "x", "0", "10");
        assert!(mgr.is_dirty("doc.ui"));

        mgr.mark_saved("doc.ui");
        assert!(!mgr.is_dirty("doc.ui"));

        // Undo past save point makes document dirty again.
        assert!(mgr.undo("doc.ui").is_some());
        assert!(mgr.is_dirty("doc.ui"));

        // Redo back to save point clears dirty flag.
        assert!(mgr.redo("doc.ui").is_some());
        assert!(!mgr.is_dirty("doc.ui"));

        // Diverging after undo invalidates old save point.
        assert!(mgr.undo("doc.ui").is_some());
        mgr.record_property("doc.ui", 1, "x", "0", "20");
        assert!(mgr.is_dirty("doc.ui"));
        assert_eq!(mgr.redo_len("doc.ui"), 0);
    }

    #[test]
    fn external_replace_invalidates_old_history() {
        let mut mgr = DesignerUndoManager::new();
        mgr.set_active_doc("screen.ui");
        mgr.record_property("screen.ui", 1, "label", "A", "B");
        mgr.begin_drag("screen.ui", 1, (0, 0));
        mgr.update_drag("screen.ui", (5, 5));

        let new_gen = mgr.replace_document("screen.ui");
        assert_eq!(new_gen, 1);
        assert_eq!(mgr.generation("screen.ui"), 1);
        assert_eq!(mgr.undo_len("screen.ui"), 0);
        assert_eq!(mgr.redo_len("screen.ui"), 0);
        assert!(!mgr.is_dirty("screen.ui"));
        assert!(mgr.undo("screen.ui").is_none());
        assert!(mgr.redo("screen.ui").is_none());
        assert!(!mgr.commit_drag("screen.ui"));
    }
}
