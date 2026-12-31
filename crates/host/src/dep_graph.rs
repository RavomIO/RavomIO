//! Read-only declarative property dependency graph for the host designer.
//!
//! Models nodes (unique [`DepNodeId`] paired with widget, field name, and source location),
//! directed dependency edges (`from` -> `to`, meaning `from` is a direct input to `to`),
//! downstream impact analysis, and cycle detection.

use std::collections::{BTreeSet, VecDeque};

/// Unique identifier for a node in a [`DepGraph`].
///
/// Using an opaque ID ensures two fields with the same name on different widgets
/// remain distinct for edge direction, highlighting, and jump-to-declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DepNodeId(pub usize);

/// Source declaration location for click-to-jump in the host designer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLocation {
    pub file: String,
    pub line: usize,
    pub column: usize,
}

impl SourceLocation {
    pub fn new(file: impl Into<String>, line: usize, column: usize) -> Self {
        Self {
            file: file.into(),
            line,
            column,
        }
    }
}

/// A declarative property node in the dependency graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepNode {
    pub id: DepNodeId,
    pub widget: String,
    pub field: String,
    pub location: SourceLocation,
}

/// A directed edge `from -> to` indicating that `from` is a direct input to `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DepEdge {
    pub from: DepNodeId,
    pub to: DepNodeId,
}

/// Highlight state for a node when inspecting a change source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeHighlight {
    Normal,
    Source,
    Affected,
}

/// Read-only dependency graph view data built from declarative property dependencies.
#[derive(Debug, Default, Clone)]
pub struct DepGraph {
    nodes: Vec<DepNode>,
    edges: Vec<DepEdge>,
}

impl DepGraph {
    /// Creates an empty dependency graph.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts a property node and returns its unique [`DepNodeId`].
    pub fn add_node(
        &mut self,
        widget: impl Into<String>,
        field: impl Into<String>,
        location: SourceLocation,
    ) -> DepNodeId {
        let id = DepNodeId(self.nodes.len());
        self.nodes.push(DepNode {
            id,
            widget: widget.into(),
            field: field.into(),
            location,
        });
        id
    }

    /// Adds a directed edge `from -> to` (`from` is a direct input to `to`).
    ///
    /// Duplicate edges are ignored.
    pub fn add_edge(&mut self, from: DepNodeId, to: DepNodeId) {
        let edge = DepEdge { from, to };
        if !self.edges.contains(&edge) {
            self.edges.push(edge);
        }
    }

    /// Returns all nodes in insertion order.
    pub fn nodes(&self) -> &[DepNode] {
        &self.nodes
    }

    /// Returns all directed edges in insertion order.
    pub fn edges(&self) -> &[DepEdge] {
        &self.edges
    }

    /// Looks up a node by its unique ID.
    pub fn node(&self, id: DepNodeId) -> Option<&DepNode> {
        self.nodes.get(id.0)
    }

    /// Returns the declaration location to jump to when a node is selected in the designer.
    pub fn jump_location(&self, id: DepNodeId) -> Option<&SourceLocation> {
        self.node(id).map(|n| &n.location)
    }

    /// Returns direct input nodes `from` where `from -> id`.
    pub fn direct_inputs(&self, id: DepNodeId) -> Vec<DepNodeId> {
        self.edges
            .iter()
            .filter(|e| e.to == id)
            .map(|e| e.from)
            .collect()
    }

    /// Returns direct dependent nodes `to` where `id -> to`.
    pub fn direct_dependents(&self, id: DepNodeId) -> Vec<DepNodeId> {
        self.edges
            .iter()
            .filter(|e| e.from == id)
            .map(|e| e.to)
            .collect()
    }

    /// Computes all downstream nodes affected when `source` changes.
    ///
    /// Terminates cleanly on cyclic graphs and does not include `source` itself
    /// unless it is reachable through a cycle.
    pub fn impact_scope(&self, source: DepNodeId) -> BTreeSet<DepNodeId> {
        let mut affected = BTreeSet::new();
        let mut queue = VecDeque::new();
        for next in self.direct_dependents(source) {
            if affected.insert(next) {
                queue.push_back(next);
            }
        }
        while let Some(curr) = queue.pop_front() {
            for next in self.direct_dependents(curr) {
                if affected.insert(next) {
                    queue.push_back(next);
                }
            }
        }
        affected
    }

    /// Computes the highlight state of `node` when `source` is selected as the change source.
    pub fn highlight_for(&self, source: DepNodeId, node: DepNodeId) -> NodeHighlight {
        if node == source {
            NodeHighlight::Source
        } else if self.impact_scope(source).contains(&node) {
            NodeHighlight::Affected
        } else {
            NodeHighlight::Normal
        }
    }

    /// Finds all simple directed cycles in the graph, canonicalized by smallest node ID.
    pub fn find_cycles(&self) -> Vec<Vec<DepNodeId>> {
        let mut cycles = BTreeSet::new();
        for start in 0..self.nodes.len() {
            let start_id = DepNodeId(start);
            let mut path = vec![start_id];
            self.dfs_cycles(start_id, start_id, &mut path, &mut cycles);
        }
        cycles.into_iter().collect()
    }

    fn dfs_cycles(
        &self,
        start: DepNodeId,
        curr: DepNodeId,
        path: &mut Vec<DepNodeId>,
        cycles: &mut BTreeSet<Vec<DepNodeId>>,
    ) {
        for next in self.direct_dependents(curr) {
            if next == start && !path.is_empty() {
                cycles.insert(canonical_cycle(path));
            } else if next > start && !path.contains(&next) {
                path.push(next);
                self.dfs_cycles(start, next, path, cycles);
                path.pop();
            }
        }
    }
}

fn canonical_cycle(path: &[DepNodeId]) -> Vec<DepNodeId> {
    let min_pos = path
        .iter()
        .enumerate()
        .min_by_key(|(_, id)| **id)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let mut rotated = Vec::with_capacity(path.len());
    rotated.extend_from_slice(&path[min_pos..]);
    rotated.extend_from_slice(&path[..min_pos]);
    rotated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diamond_dependency_direction_and_impact_scope() {
        let mut g = DepGraph::new();
        let a = g.add_node("root", "state", SourceLocation::new("app.mio", 1, 1));
        let b = g.add_node("left", "text", SourceLocation::new("app.mio", 5, 3));
        let c = g.add_node("right", "text", SourceLocation::new("app.mio", 9, 3));
        let d = g.add_node("summary", "label", SourceLocation::new("app.mio", 13, 3));
        let unrelated = g.add_node("footer", "opacity", SourceLocation::new("app.mio", 20, 3));

        g.add_edge(a, b);
        g.add_edge(a, c);
        g.add_edge(b, d);
        g.add_edge(c, d);

        assert_eq!(g.direct_inputs(d), vec![b, c]);
        assert_eq!(g.direct_dependents(a), vec![b, c]);
        assert_eq!(
            g.impact_scope(a),
            [b, c, d].into_iter().collect::<BTreeSet<_>>()
        );
        assert_eq!(
            g.impact_scope(b),
            [d].into_iter().collect::<BTreeSet<_>>()
        );
        assert_eq!(g.highlight_for(b, b), NodeHighlight::Source);
        assert_eq!(g.highlight_for(b, d), NodeHighlight::Affected);
        assert_eq!(g.highlight_for(b, a), NodeHighlight::Normal);
        assert_eq!(g.highlight_for(b, c), NodeHighlight::Normal);
        assert_eq!(g.highlight_for(b, unrelated), NodeHighlight::Normal);
        assert!(g.find_cycles().is_empty());
    }

    #[test]
    fn same_field_name_on_two_widgets_stays_distinct() {
        let mut g = DepGraph::new();
        let slider_val = g.add_node("slider", "value", SourceLocation::new("panel.mio", 4, 5));
        let gauge_val = g.add_node("gauge", "value", SourceLocation::new("panel.mio", 12, 5));
        let label_text = g.add_node("label", "text", SourceLocation::new("panel.mio", 18, 5));

        g.add_edge(slider_val, gauge_val);
        g.add_edge(gauge_val, label_text);

        assert_ne!(slider_val, gauge_val);
        assert_eq!(
            g.jump_location(slider_val),
            Some(&SourceLocation::new("panel.mio", 4, 5))
        );
        assert_eq!(
            g.jump_location(gauge_val),
            Some(&SourceLocation::new("panel.mio", 12, 5))
        );
        assert_eq!(g.direct_inputs(gauge_val), vec![slider_val]);
        assert_eq!(g.direct_inputs(label_text), vec![gauge_val]);
    }

    #[test]
    fn detects_dependency_cycle_and_terminates_impact_scope() {
        let mut g = DepGraph::new();
        let x = g.add_node("a", "v", SourceLocation::new("cycle.mio", 1, 1));
        let y = g.add_node("b", "v", SourceLocation::new("cycle.mio", 2, 1));
        let z = g.add_node("c", "v", SourceLocation::new("cycle.mio", 3, 1));

        g.add_edge(x, y);
        g.add_edge(y, z);
        g.add_edge(z, x);

        let cycles = g.find_cycles();
        assert_eq!(cycles, vec![vec![x, y, z]]);
        assert_eq!(
            g.impact_scope(x),
            [x, y, z].into_iter().collect::<BTreeSet<_>>()
        );
    }
}
