//! Cross-frame semantic (accessibility) tree diffing.
//!
//! Snapshots are treated as immutable frame copies and matched strictly by
//! stable node ID so node reordering, duplicate display names, and modal
//! hiding never cross-match.

use std::collections::{BTreeMap, BTreeSet};

/// A single node in a frame's semantic/accessibility tree snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticNode {
    /// Stable identifier used to match this node across frames.
    pub id: String,
    /// Optional stable ID of the parent node.
    pub parent_id: Option<String>,
    /// Semantic role (for example, `"button"`, `"toggle"`, `"dialog"`).
    pub role: String,
    /// Display or accessible name (may duplicate across distinct nodes).
    pub name: String,
    /// Current semantic value (for example, `"on"` / `"off"`, slider text).
    pub value: Option<String>,
    /// Whether this node holds input focus in this frame.
    pub focused: bool,
    /// Whether this node is disabled.
    pub disabled: bool,
    /// Whether this node is hidden (for example, behind a modal overlay).
    pub hidden: bool,
    /// Executable action names supported by this node in this frame.
    pub actions: BTreeSet<String>,
    /// Optional dynamic or test-declared metadata fields.
    pub meta: BTreeMap<String, String>,
}

impl SemanticNode {
    /// Creates a minimal semantic node with the given stable ID, role, and name.
    pub fn new(id: impl Into<String>, role: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            parent_id: None,
            role: role.into(),
            name: name.into(),
            value: None,
            focused: false,
            disabled: false,
            hidden: false,
            actions: BTreeSet::new(),
            meta: BTreeMap::new(),
        }
    }
}

/// Immutable snapshot of a single frame's semantic tree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SemanticTree {
    nodes: Vec<SemanticNode>,
}

impl SemanticTree {
    /// Builds a snapshot from a list of semantic nodes.
    pub fn from_nodes(nodes: Vec<SemanticNode>) -> Self {
        Self { nodes }
    }

    /// Returns the nodes in snapshot order.
    pub fn nodes(&self) -> &[SemanticNode] {
        &self.nodes
    }

    /// Looks up a node by its stable ID without mutating the snapshot.
    pub fn get(&self, id: &str) -> Option<&SemanticNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Returns the stable ID of the first focused node, if any.
    pub fn focused_id(&self) -> Option<&str> {
        self.nodes
            .iter()
            .find(|n| n.focused)
            .map(|n| n.id.as_str())
    }

    /// Compares `self` (before) against `after` and returns a structured diff report.
    ///
    /// Neither snapshot is modified.
    pub fn diff(&self, after: &SemanticTree, options: &DiffOptions) -> SemanticDiffReport {
        diff_trees(self, after, options)
    }
}

/// Options controlling which dynamic fields are ignored during comparison.
#[derive(Debug, Clone, Default)]
pub struct DiffOptions {
    ignored_fields: BTreeSet<String>,
}

impl DiffOptions {
    /// Creates default options that compare all semantic fields.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ignores a named field (`"name"`, `"value"`, `"focused"`, `"disabled"`,
    /// `"hidden"`, `"actions"`, `"role"`, `"parent_id"`, or `"meta.<key>"` / `<key>`).
    pub fn with_ignored_field(mut self, field: impl Into<String>) -> Self {
        self.ignored_fields.insert(field.into());
        self
    }

    fn is_ignored(&self, field: &str) -> bool {
        self.ignored_fields.contains(field)
    }

    fn is_meta_ignored(&self, key: &str) -> bool {
        self.ignored_fields.contains(key)
            || self
                .ignored_fields
                .iter()
                .any(|f| f.strip_prefix("meta.") == Some(key))
    }
}

/// A single semantic difference between two frame snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticChange {
    /// A node with a new stable ID appeared in `after`.
    Added { id: String, node: SemanticNode },
    /// A node present in `before` is no longer present in `after`.
    Removed { id: String, node: SemanticNode },
    /// Focus moved from one stable ID (or none) to another (or none).
    FocusMoved {
        from: Option<String>,
        to: Option<String>,
    },
    /// A node's semantic value changed.
    ValueChanged {
        id: String,
        before: Option<String>,
        after: Option<String>,
    },
    /// A node's disabled state changed.
    DisabledChanged {
        id: String,
        before: bool,
        after: bool,
    },
    /// A node's hidden state changed (for example, occluded by a modal).
    HiddenChanged {
        id: String,
        before: bool,
        after: bool,
    },
    /// A node's executable actions changed.
    ActionsChanged {
        id: String,
        added: BTreeSet<String>,
        removed: BTreeSet<String>,
    },
    /// A node's semantic role changed.
    RoleChanged {
        id: String,
        before: String,
        after: String,
    },
    /// A node's display/accessible name changed.
    NameChanged {
        id: String,
        before: String,
        after: String,
    },
    /// A node's parent stable ID changed.
    ParentChanged {
        id: String,
        before: Option<String>,
        after: Option<String>,
    },
    /// A non-ignored metadata entry changed.
    MetaChanged {
        id: String,
        key: String,
        before: Option<String>,
        after: Option<String>,
    },
}

/// Structured report produced by [`diff_trees`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SemanticDiffReport {
    /// Ordered list of semantic changes between frames.
    pub changes: Vec<SemanticChange>,
}

impl SemanticDiffReport {
    /// Returns `true` if no semantic differences were detected.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Returns the set of stable IDs referenced by non-focus changes.
    pub fn changed_ids(&self) -> BTreeSet<&str> {
        let mut ids = BTreeSet::new();
        for change in &self.changes {
            match change {
                SemanticChange::Added { id, .. }
                | SemanticChange::Removed { id, .. }
                | SemanticChange::ValueChanged { id, .. }
                | SemanticChange::DisabledChanged { id, .. }
                | SemanticChange::HiddenChanged { id, .. }
                | SemanticChange::ActionsChanged { id, .. }
                | SemanticChange::RoleChanged { id, .. }
                | SemanticChange::NameChanged { id, .. }
                | SemanticChange::ParentChanged { id, .. }
                | SemanticChange::MetaChanged { id, .. } => {
                    ids.insert(id.as_str());
                }
                SemanticChange::FocusMoved { from, to } => {
                    if let Some(id) = from {
                        ids.insert(id.as_str());
                    }
                    if let Some(id) = to {
                        ids.insert(id.as_str());
                    }
                }
            }
        }
        ids
    }
}

/// Compares two immutable semantic tree snapshots strictly by stable node ID.
pub fn diff_trees(
    before: &SemanticTree,
    after: &SemanticTree,
    options: &DiffOptions,
) -> SemanticDiffReport {
    let before_map: BTreeMap<&str, &SemanticNode> =
        before.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let after_map: BTreeMap<&str, &SemanticNode> =
        after.nodes.iter().map(|n| (n.id.as_str(), n)).collect();

    let mut changes = Vec::new();

    if !options.is_ignored("focused") {
        let from = before.focused_id().map(str::to_owned);
        let to = after.focused_id().map(str::to_owned);
        if from != to {
            changes.push(SemanticChange::FocusMoved { from, to });
        }
    }

    for (id, node) in &before_map {
        if !after_map.contains_key(id) {
            changes.push(SemanticChange::Removed {
                id: (*id).to_owned(),
                node: (*node).clone(),
            });
        }
    }

    for (id, node) in &after_map {
        if !before_map.contains_key(id) {
            changes.push(SemanticChange::Added {
                id: (*id).to_owned(),
                node: (*node).clone(),
            });
        }
    }

    for (id, b) in &before_map {
        let Some(a) = after_map.get(id) else {
            continue;
        };

        if !options.is_ignored("parent_id") && b.parent_id != a.parent_id {
            changes.push(SemanticChange::ParentChanged {
                id: (*id).to_owned(),
                before: b.parent_id.clone(),
                after: a.parent_id.clone(),
            });
        }
        if !options.is_ignored("role") && b.role != a.role {
            changes.push(SemanticChange::RoleChanged {
                id: (*id).to_owned(),
                before: b.role.clone(),
                after: a.role.clone(),
            });
        }
        if !options.is_ignored("name") && b.name != a.name {
            changes.push(SemanticChange::NameChanged {
                id: (*id).to_owned(),
                before: b.name.clone(),
                after: a.name.clone(),
            });
        }
        if !options.is_ignored("value") && b.value != a.value {
            changes.push(SemanticChange::ValueChanged {
                id: (*id).to_owned(),
                before: b.value.clone(),
                after: a.value.clone(),
            });
        }
        if !options.is_ignored("disabled") && b.disabled != a.disabled {
            changes.push(SemanticChange::DisabledChanged {
                id: (*id).to_owned(),
                before: b.disabled,
                after: a.disabled,
            });
        }
        if !options.is_ignored("hidden") && b.hidden != a.hidden {
            changes.push(SemanticChange::HiddenChanged {
                id: (*id).to_owned(),
                before: b.hidden,
                after: a.hidden,
            });
        }
        if !options.is_ignored("actions") && b.actions != a.actions {
            let added: BTreeSet<String> = a.actions.difference(&b.actions).cloned().collect();
            let removed: BTreeSet<String> = b.actions.difference(&a.actions).cloned().collect();
            changes.push(SemanticChange::ActionsChanged {
                id: (*id).to_owned(),
                added,
                removed,
            });
        }

        let all_keys: BTreeSet<&str> = b
            .meta
            .keys()
            .chain(a.meta.keys())
            .map(String::as_str)
            .collect();
        for key in all_keys {
            if options.is_meta_ignored(key) {
                continue;
            }
            let bv = b.meta.get(key);
            let av = a.meta.get(key);
            if bv != av {
                changes.push(SemanticChange::MetaChanged {
                    id: (*id).to_owned(),
                    key: key.to_owned(),
                    before: bv.cloned(),
                    after: av.cloned(),
                });
            }
        }
    }

    SemanticDiffReport { changes }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toggle(id: &str, name: &str, value: &str) -> SemanticNode {
        let mut node = SemanticNode::new(id, "toggle", name);
        node.value = Some(value.to_owned());
        node.actions.insert("toggle".to_owned());
        node
    }

    #[test]
    fn detects_inverted_toggle_semantics_on_identical_pixels() {
        let identical_pixels = vec![0x0010_131Au32; 16 * 16];
        let after_pixels = identical_pixels.clone();
        assert_eq!(identical_pixels, after_pixels);

        let before = SemanticTree::from_nodes(vec![toggle("settings.wifi", "Wi-Fi", "off")]);
        let after = SemanticTree::from_nodes(vec![toggle("settings.wifi", "Wi-Fi", "on")]);

        let report = before.diff(&after, &DiffOptions::new());
        assert_eq!(
            report.changes,
            vec![SemanticChange::ValueChanged {
                id: "settings.wifi".to_owned(),
                before: Some("off".to_owned()),
                after: Some("on".to_owned()),
            }]
        );
        assert!(report.changed_ids().contains("settings.wifi"));
    }

    #[test]
    fn reorder_duplicate_names_and_modal_hiding_do_not_cross_match() {
        let mut btn_a = SemanticNode::new("btn.save.primary", "button", "Save");
        btn_a.focused = true;
        let mut btn_b = SemanticNode::new("btn.save.secondary", "button", "Save");
        btn_b.disabled = false;

        let before = SemanticTree::from_nodes(vec![btn_a.clone(), btn_b.clone()]);
        let before_clone = before.clone();

        let mut btn_a_after = btn_a;
        btn_a_after.hidden = true;
        let btn_b_after = btn_b;
        let after = SemanticTree::from_nodes(vec![btn_b_after, btn_a_after]);

        let report = before.diff(&after, &DiffOptions::new());
        assert_eq!(before, before_clone);
        assert_eq!(
            report.changes,
            vec![SemanticChange::HiddenChanged {
                id: "btn.save.primary".to_owned(),
                before: false,
                after: true,
            }]
        );
    }

    #[test]
    fn reports_add_remove_focus_disabled_actions_and_ignores_dynamic_fields() {
        let mut existing = SemanticNode::new("input.search", "textbox", "Search");
        existing.focused = true;
        existing.actions.insert("focus".to_owned());
        existing
            .meta
            .insert("timestamp".to_owned(), "100".to_owned());

        let removed = SemanticNode::new("toast.old", "status", "Saved");
        let before = SemanticTree::from_nodes(vec![existing.clone(), removed]);

        let mut existing_after = existing;
        existing_after.focused = false;
        existing_after.disabled = true;
        existing_after.actions.remove("focus");
        existing_after.actions.insert("readonly".to_owned());
        existing_after
            .meta
            .insert("timestamp".to_owned(), "200".to_owned());

        let mut added = SemanticNode::new("dialog.confirm", "dialog", "Confirm");
        added.focused = true;
        let after = SemanticTree::from_nodes(vec![existing_after, added]);

        let options = DiffOptions::new().with_ignored_field("meta.timestamp");
        let report = before.diff(&after, &options);

        assert!(report.changes.contains(&SemanticChange::FocusMoved {
            from: Some("input.search".to_owned()),
            to: Some("dialog.confirm".to_owned()),
        }));
        assert!(report.changes.iter().any(|c| matches!(
            c,
            SemanticChange::Removed { id, .. } if id == "toast.old"
        )));
        assert!(report.changes.iter().any(|c| matches!(
            c,
            SemanticChange::Added { id, .. } if id == "dialog.confirm"
        )));
        assert!(report.changes.contains(&SemanticChange::DisabledChanged {
            id: "input.search".to_owned(),
            before: false,
            after: true,
        }));
        assert!(report.changes.contains(&SemanticChange::ActionsChanged {
            id: "input.search".to_owned(),
            added: BTreeSet::from(["readonly".to_owned()]),
            removed: BTreeSet::from(["focus".to_owned()]),
        }));
        assert!(!report
            .changes
            .iter()
            .any(|c| matches!(c, SemanticChange::MetaChanged { key, .. } if key == "timestamp")));
    }
}
