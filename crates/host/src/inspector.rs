//! Host-only widget tree picking and layout constraint inspector for `designer`.
//!
//! All inspection state and debug overlays live strictly in `ravomio-host` and never
//! alter `ravomio-ui` rendering, `OsFramebuffer::pixels`, or PNG screenshots.

use std::collections::HashSet;

use ravomio_ui::IRect;

/// A single declarative UI node captured for host-side layout inspection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectNode {
    /// Stable node identifier (used to detect stale selections across hot reloads).
    pub id: u64,
    /// Optional parent node identifier.
    pub parent_id: Option<u64>,
    /// Widget kind name (e.g. `"Container"`, `"Button"`, `"Label"`).
    pub kind: String,
    /// Optional display label or source tag.
    pub label: Option<String>,
    /// Measured `(width, height)` before final parent allocation/clipping.
    pub measured_size: (i32, i32),
    /// Allocated rectangle in panel coordinates.
    pub allocated_rect: IRect,
    /// Effective clip rectangle inherited from ancestors (including panel bounds).
    pub clip_rect: IRect,
    /// Whether the node is visible for rendering and hit testing.
    pub visible: bool,
    /// Explicit stacking order (higher wins when overlapping; ties break by later order).
    pub z_order: i32,
}

impl InspectNode {
    /// Returns the clipped visible rectangle, or an empty rect if hidden.
    #[inline]
    pub fn visible_rect(&self) -> IRect {
        if !self.visible {
            return IRect::new(0, 0, 0, 0);
        }
        self.allocated_rect.intersect(self.clip_rect)
    }

    /// Returns `true` if `(x, y)` hits this node's visible clipped region.
    #[inline]
    pub fn is_hit_at(&self, x: i32, y: i32) -> bool {
        if !self.visible {
            return false;
        }
        let vr = self.visible_rect();
        !vr.is_empty() && x >= vr.x0 && x < vr.x1 && y >= vr.y0 && y < vr.y1
    }
}

/// Result of picking a point in panel coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectHit {
    /// Selected node identifier.
    pub node_id: u64,
    /// Ancestor chain from immediate parent up to root.
    pub parent_chain: Vec<u64>,
    /// Measured `(width, height)`.
    pub measured_size: (i32, i32),
    /// Allocated rectangle in panel coordinates.
    pub allocated_rect: IRect,
    /// Clipped visible rectangle in panel coordinates.
    pub visible_rect: IRect,
}

/// Tracks the currently selected node across hot reloads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SelectionState {
    #[default]
    None,
    Selected(u64),
    Invalidated {
        previous_id: u64,
        reason: String,
    },
}

/// Host-only layout inspector state and debug overlay renderer.
#[derive(Clone, Debug, Default)]
pub struct LayoutInspector {
    nodes: Vec<InspectNode>,
    selection: SelectionState,
    overlay_enabled: bool,
    generation: u64,
}

impl LayoutInspector {
    /// Creates an empty inspector with debug overlay enabled.
    pub fn new() -> Self {
        Self {
            nodes: Vec::new(),
            selection: SelectionState::None,
            overlay_enabled: true,
            generation: 0,
        }
    }

    /// Returns the current tree generation (incremented on every [`replace_tree`](Self::replace_tree)).
    #[inline]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the current selection state.
    #[inline]
    pub fn selection(&self) -> &SelectionState {
        &self.selection
    }

    /// Enables or disables the host debug overlay.
    #[inline]
    pub fn set_overlay_enabled(&mut self, enabled: bool) {
        self.overlay_enabled = enabled;
    }

    /// Returns whether the host debug overlay is enabled.
    #[inline]
    pub const fn overlay_enabled(&self) -> bool {
        self.overlay_enabled
    }

    /// Replaces the inspected node tree (e.g. after a hot reload).
    ///
    /// If a previously selected node is no longer present in the new tree, the
    /// selection transitions to [`SelectionState::Invalidated`].
    pub fn replace_tree(&mut self, nodes: Vec<InspectNode>) {
        self.generation = self.generation.wrapping_add(1);
        self.nodes = nodes;
        if let SelectionState::Selected(id) = self.selection
            && !self.nodes.iter().any(|n| n.id == id)
        {
            self.selection = SelectionState::Invalidated {
                previous_id: id,
                reason: format!(
                    "node {id} no longer exists after reload (generation {})",
                    self.generation
                ),
            };
        }
    }

    /// Looks up a node by ID.
    pub fn node(&self, id: u64) -> Option<&InspectNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Returns the ancestor chain from immediate parent up to root, with cycle protection.
    pub fn parent_chain(&self, node_id: u64) -> Vec<u64> {
        let mut chain = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(node_id);
        let mut current = self.node(node_id).and_then(|n| n.parent_id);
        while let Some(pid) = current {
            if !visited.insert(pid) {
                break;
            }
            chain.push(pid);
            current = self.node(pid).and_then(|n| n.parent_id);
        }
        chain
    }

    /// Picks the topmost visible, unclipped node at panel coordinates `(x, y)`.
    pub fn hit_test(&self, x: i32, y: i32) -> Option<InspectHit> {
        let mut best: Option<(usize, &InspectNode)> = None;
        for (idx, node) in self.nodes.iter().enumerate() {
            if !node.is_hit_at(x, y) {
                continue;
            }
            let replace = match best {
                None => true,
                Some((best_idx, best_node)) => {
                    node.z_order > best_node.z_order
                        || (node.z_order == best_node.z_order && idx > best_idx)
                }
            };
            if replace {
                best = Some((idx, node));
            }
        }
        let (_, node) = best?;
        Some(InspectHit {
            node_id: node.id,
            parent_chain: self.parent_chain(node.id),
            measured_size: node.measured_size,
            allocated_rect: node.allocated_rect,
            visible_rect: node.visible_rect(),
        })
    }

    /// Picks at `(x, y)` and updates the current selection.
    pub fn select_at(&mut self, x: i32, y: i32) -> Option<InspectHit> {
        let hit = self.hit_test(x, y);
        self.selection = match &hit {
            Some(h) => SelectionState::Selected(h.node_id),
            None => SelectionState::None,
        };
        hit
    }

    /// Formats a concise diagnostic summary of the current selection for host HUD/logs.
    pub fn format_report(&self) -> String {
        match &self.selection {
            SelectionState::None => "inspector: no selection".to_string(),
            SelectionState::Invalidated {
                previous_id,
                reason,
            } => format!("inspector: selection invalidated ({previous_id}): {reason}"),
            SelectionState::Selected(id) => match self.node(*id) {
                None => format!("inspector: node {id} missing"),
                Some(n) => {
                    let vr = n.visible_rect();
                    let chain = self.parent_chain(*id);
                    format!(
                        "inspector: #{} {} measured={}x{} alloc=({},{},{},{}) visible=({},{},{},{}) parents={:?}",
                        n.id,
                        n.kind,
                        n.measured_size.0,
                        n.measured_size.1,
                        n.allocated_rect.x0,
                        n.allocated_rect.y0,
                        n.allocated_rect.width(),
                        n.allocated_rect.height(),
                        vr.x0,
                        vr.y0,
                        vr.width(),
                        vr.height(),
                        chain
                    )
                }
            },
        }
    }

    /// Draws the selection overlay onto a window presentation buffer ONLY.
    ///
    /// Never writes to [`crate::OsFramebuffer`], so screenshots via `save_png` remain clean.
    pub fn draw_overlay(
        &self,
        dst: &mut [u32],
        win_w: u32,
        win_h: u32,
        viewport: (i32, i32, u32),
    ) {
        if !self.overlay_enabled {
            return;
        }
        let SelectionState::Selected(id) = self.selection else {
            return;
        };
        let Some(node) = self.node(id) else {
            return;
        };
        let (off_x, off_y, scale) = viewport;
        let s = scale.max(1) as i32;
        let bounds = IRect::new(0, 0, win_w as i32, win_h as i32);
        let ww = win_w as usize;

        let alloc = IRect::new(
            off_x + node.allocated_rect.x0 * s,
            off_y + node.allocated_rect.y0 * s,
            node.allocated_rect.width() * s,
            node.allocated_rect.height() * s,
        )
        .intersect(bounds);
        crate::stroke_u32_rect(dst, ww, alloc, 0x0038_BDF8);

        let vr = node.visible_rect();
        if !vr.is_empty() {
            let vis = IRect::new(
                off_x + vr.x0 * s,
                off_y + vr.y0 * s,
                vr.width() * s,
                vr.height() * s,
            )
            .intersect(bounds);
            crate::stroke_u32_rect(dst, ww, vis, 0x0022_C55E);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OsFramebuffer;

    fn node(
        id: u64,
        parent_id: Option<u64>,
        kind: &str,
        alloc: IRect,
        clip: IRect,
        visible: bool,
        z_order: i32,
    ) -> InspectNode {
        InspectNode {
            id,
            parent_id,
            kind: kind.to_string(),
            label: None,
            measured_size: (alloc.width(), alloc.height()),
            allocated_rect: alloc,
            clip_rect: clip,
            visible,
            z_order,
        }
    }

    #[test]
    fn picks_topmost_overlapping_node_and_reports_parent_chain() {
        let mut inspector = LayoutInspector::new();
        let panel = IRect::new(0, 0, 128, 64);
        inspector.replace_tree(vec![
            node(1, None, "Root", panel, panel, true, 0),
            node(2, Some(1), "Panel", IRect::new(10, 10, 80, 40), panel, true, 1),
            node(3, Some(2), "Button", IRect::new(20, 15, 40, 20), panel, true, 1),
            node(4, Some(2), "Badge", IRect::new(25, 18, 20, 12), panel, true, 5),
        ]);

        let hit = inspector.select_at(30, 22).expect("should hit Badge");
        assert_eq!(hit.node_id, 4);
        assert_eq!(hit.parent_chain, vec![2, 1]);
        assert_eq!(hit.measured_size, (20, 12));
        assert_eq!(hit.allocated_rect, IRect::new(25, 18, 20, 12));
        assert_eq!(hit.visible_rect, IRect::new(25, 18, 20, 12));
    }

    #[test]
    fn skips_hidden_nodes_and_respects_parent_clipping() {
        let mut inspector = LayoutInspector::new();
        let panel = IRect::new(0, 0, 100, 100);
        let clip = IRect::new(10, 10, 30, 30);
        inspector.replace_tree(vec![
            node(1, None, "Root", panel, panel, true, 0),
            node(2, Some(1), "ClippedChild", IRect::new(20, 20, 50, 50), clip, true, 1),
            node(3, Some(1), "HiddenOverlay", IRect::new(0, 0, 100, 100), panel, false, 10),
        ]);

        // Inside parent clip -> hits ClippedChild, ignores HiddenOverlay
        let hit = inspector.hit_test(25, 25).expect("should hit ClippedChild");
        assert_eq!(hit.node_id, 2);
        assert_eq!(hit.visible_rect, IRect::new(20, 20, 20, 20));

        // Outside parent clip (x=50, y=50) -> falls through to Root
        let hit_outside = inspector.hit_test(50, 50).expect("should hit Root");
        assert_eq!(hit_outside.node_id, 1);
    }

    #[test]
    fn hot_reload_invalidates_stale_selection_and_formats_warning() {
        let mut inspector = LayoutInspector::new();
        let panel = IRect::new(0, 0, 64, 64);
        inspector.replace_tree(vec![
            node(1, None, "Root", panel, panel, true, 0),
            node(99, Some(1), "Temp", IRect::new(4, 4, 20, 20), panel, true, 1),
        ]);
        assert_eq!(inspector.select_at(10, 10).map(|h| h.node_id), Some(99));

        // Reload removes node 99
        inspector.replace_tree(vec![node(1, None, "Root", panel, panel, true, 0)]);
        assert!(matches!(
            inspector.selection(),
            SelectionState::Invalidated {
                previous_id: 99,
                ..
            }
        ));
        assert!(inspector.format_report().contains("invalidated (99)"));
    }

    #[test]
    fn debug_overlay_never_mutates_framebuffer_pixels() {
        let fb = OsFramebuffer::new(32, 32);
        let before = fb.pixels().to_vec();

        let mut inspector = LayoutInspector::new();
        let panel = fb.bounds();
        inspector.replace_tree(vec![node(1, None, "Root", panel, panel, true, 0)]);
        inspector.select_at(16, 16);

        let mut win_buf = vec![0u32; 64 * 64];
        let viewport = fb.viewport_in_window(64, 64);
        fb.blit_to_window(&mut win_buf, 64, 64, false);
        let clean_win = win_buf.clone();
        inspector.draw_overlay(&mut win_buf, 64, 64, viewport);

        // Window buffer gets the overlay stroke
        assert_ne!(win_buf, clean_win);
        // OsFramebuffer (and thus save_png) is untouched
        assert_eq!(fb.pixels(), before.as_slice());
    }
}
