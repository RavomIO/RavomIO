//! Constrained three-pane splitter layout for desktop developer tools (`designer`).
//!
//! Stores only the left and right pane preferred widths; the center pane width is
//! derived from the remaining container space. Visually thin divider lines expose
//! a wider pointer grab zone for comfortable dragging. When the container is
//! narrower than the sum of minimum pane widths, the layout enters an explicit
//! collapsed mode without mutating the preferred widths so panes recover when
//! the window grows back.

use ravomio_ui::IRect;

/// Visual thickness of a divider hairline in pixels.
pub const DIVIDER_VISUAL_WIDTH: i32 = 1;

/// Half-width of the pointer grab zone centered on each divider line.
pub const DIVIDER_GRAB_HALF: i32 = 4;

/// Default keyboard nudge step in pixels when adjusting a focused divider.
pub const KEYBOARD_STEP: i32 = 8;

/// Which divider handle is being dragged or focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitHandle {
    Left,
    Right,
}

/// Computed rectangles for the three panes and optional divider handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreePaneLayout {
    /// `true` when the container width is smaller than the sum of minimum pane widths.
    pub collapsed: bool,
    pub left: IRect,
    pub center: IRect,
    pub right: IRect,
    /// Thin visual hairline for the left divider (`None` when collapsed).
    pub left_divider: Option<IRect>,
    /// Thin visual hairline for the right divider (`None` when collapsed).
    pub right_divider: Option<IRect>,
    /// Wider pointer hit-test zone for the left divider (`None` when collapsed).
    pub left_grab: Option<IRect>,
    /// Wider pointer hit-test zone for the right divider (`None` when collapsed).
    pub right_grab: Option<IRect>,
}

/// Stateful, constrained three-pane splitter (tool-only state, never part of device UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreePaneState {
    preferred_left: i32,
    preferred_right: i32,
    min_left: i32,
    min_center: i32,
    min_right: i32,
    divider_gap: i32,
    dragging: Option<SplitHandle>,
    focused: Option<SplitHandle>,
}

impl ThreePaneState {
    /// Creates a new three-pane splitter with preferred and minimum widths.
    pub const fn new(
        preferred_left: i32,
        preferred_right: i32,
        min_left: i32,
        min_center: i32,
        min_right: i32,
        divider_gap: i32,
    ) -> Self {
        Self {
            preferred_left,
            preferred_right,
            min_left,
            min_center,
            min_right,
            divider_gap,
            dragging: None,
            focused: None,
        }
    }

    /// Minimum container width required to display all three panes side by side.
    #[inline]
    pub const fn min_total_width(&self) -> i32 {
        self.min_left + self.min_center + self.min_right + self.divider_gap * 2
    }

    #[inline]
    pub const fn preferred_left(&self) -> i32 {
        self.preferred_left
    }

    #[inline]
    pub const fn preferred_right(&self) -> i32 {
        self.preferred_right
    }

    #[inline]
    pub const fn dragging(&self) -> Option<SplitHandle> {
        self.dragging
    }

    #[inline]
    pub const fn focused(&self) -> Option<SplitHandle> {
        self.focused
    }

    /// Sets or clears the keyboard-focused divider handle.
    #[inline]
    pub fn focus_handle(&mut self, handle: Option<SplitHandle>) {
        self.focused = handle;
    }

    /// Computes pane rectangles and divider hit zones for `area`.
    ///
    /// When `area.width() < self.min_total_width()`, returns an explicit collapsed
    /// layout where `center` fills `area` and `left`/`right` are empty, while
    /// preserving `preferred_left` and `preferred_right` for later recovery.
    pub fn layout(&self, area: IRect) -> ThreePaneLayout {
        if area.width() < self.min_total_width() {
            return ThreePaneLayout {
                collapsed: true,
                left: IRect::new(area.x0, area.y0, 0, area.height()),
                center: area,
                right: IRect::new(area.x1, area.y0, 0, area.height()),
                left_divider: None,
                right_divider: None,
                left_grab: None,
                right_grab: None,
            };
        }

        let avail = area.width() - self.divider_gap * 2;
        let max_left = (avail - self.min_center - self.min_right).max(self.min_left);
        let left_w = self.preferred_left.clamp(self.min_left, max_left);
        let max_right = (avail - self.min_center - left_w).max(self.min_right);
        let right_w = self.preferred_right.clamp(self.min_right, max_right);
        let center_w = avail - left_w - right_w;

        let left = IRect::new(area.x0, area.y0, left_w, area.height());
        let left_gap_x = left.x1;
        let center = IRect::new(left_gap_x + self.divider_gap, area.y0, center_w, area.height());
        let right_gap_x = center.x1;
        let right = IRect::new(right_gap_x + self.divider_gap, area.y0, right_w, area.height());

        let left_line_x = left_gap_x + (self.divider_gap - DIVIDER_VISUAL_WIDTH) / 2;
        let right_line_x = right_gap_x + (self.divider_gap - DIVIDER_VISUAL_WIDTH) / 2;
        let grab_w = DIVIDER_GRAB_HALF * 2 + DIVIDER_VISUAL_WIDTH;

        ThreePaneLayout {
            collapsed: false,
            left,
            center,
            right,
            left_divider: Some(IRect::new(
                left_line_x,
                area.y0,
                DIVIDER_VISUAL_WIDTH,
                area.height(),
            )),
            right_divider: Some(IRect::new(
                right_line_x,
                area.y0,
                DIVIDER_VISUAL_WIDTH,
                area.height(),
            )),
            left_grab: Some(IRect::new(
                left_line_x - DIVIDER_GRAB_HALF,
                area.y0,
                grab_w,
                area.height(),
            )),
            right_grab: Some(IRect::new(
                right_line_x - DIVIDER_GRAB_HALF,
                area.y0,
                grab_w,
                area.height(),
            )),
        }
    }

    /// Starts dragging a divider if `(x, y)` falls inside its grab zone.
    pub fn pointer_down(&mut self, area: IRect, x: i32, y: i32) -> bool {
        let layout = self.layout(area);
        if layout.collapsed {
            self.dragging = None;
            return false;
        }
        if layout.left_grab.is_some_and(|r| r.contains(x, y)) {
            self.dragging = Some(SplitHandle::Left);
            self.focused = Some(SplitHandle::Left);
            return true;
        }
        if layout.right_grab.is_some_and(|r| r.contains(x, y)) {
            self.dragging = Some(SplitHandle::Right);
            self.focused = Some(SplitHandle::Right);
            return true;
        }
        false
    }

    /// Updates the preferred width of the currently dragged divider.
    pub fn pointer_move(&mut self, area: IRect, x: i32) -> bool {
        let Some(handle) = self.dragging else {
            return false;
        };
        if area.width() < self.min_total_width() {
            return false;
        }
        let avail = area.width() - self.divider_gap * 2;
        match handle {
            SplitHandle::Left => {
                let max_left = (avail - self.min_center - self.min_right).max(self.min_left);
                let next = (x - area.x0 - self.divider_gap / 2).clamp(self.min_left, max_left);
                self.preferred_left = next;
            }
            SplitHandle::Right => {
                let max_right = (avail - self.min_center - self.min_left).max(self.min_right);
                let next = (area.x1 - x - self.divider_gap / 2).clamp(self.min_right, max_right);
                self.preferred_right = next;
            }
        }
        true
    }

    /// Ends an active drag operation. Returns `true` if a drag was active.
    pub fn pointer_up(&mut self) -> bool {
        self.dragging.take().is_some()
    }

    /// Nudges the focused divider by `delta` pixels (positive moves divider right).
    ///
    /// Returns `true` if a handle was focused and the layout was not collapsed.
    pub fn adjust_focused(&mut self, area: IRect, delta: i32) -> bool {
        let Some(handle) = self.focused else {
            return false;
        };
        if area.width() < self.min_total_width() {
            return false;
        }
        let avail = area.width() - self.divider_gap * 2;
        match handle {
            SplitHandle::Left => {
                let max_left = (avail - self.min_center - self.min_right).max(self.min_left);
                self.preferred_left = (self.preferred_left + delta).clamp(self.min_left, max_left);
            }
            SplitHandle::Right => {
                let max_right = (avail - self.min_center - self.min_left).max(self.min_right);
                self.preferred_right =
                    (self.preferred_right - delta).clamp(self.min_right, max_right);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn studio_area(width: i32) -> IRect {
        IRect::new(8, 44, width, 528)
    }

    #[test]
    fn default_layout_matches_studio_geometry() {
        let state = ThreePaneState::new(174, 230, 120, 260, 160, 8);
        let area = studio_area(944);
        let layout = state.layout(area);
        assert!(!layout.collapsed);
        assert_eq!(layout.left, IRect::new(8, 44, 174, 528));
        assert_eq!(layout.center, IRect::new(190, 44, 524, 528));
        assert_eq!(layout.right, IRect::new(722, 44, 230, 528));
        assert!(layout.left_divider.is_some());
        assert!(layout.right_divider.is_some());
        assert!(
            layout.left_grab.unwrap().width() > layout.left_divider.unwrap().width()
        );
    }

    #[test]
    fn mouse_drag_updates_and_clamps_side_widths() {
        let mut state = ThreePaneState::new(174, 230, 120, 260, 160, 8);
        let area = studio_area(944);
        let grab_x = state.layout(area).left_divider.unwrap().x0;
        assert!(state.pointer_down(area, grab_x, 120));
        assert_eq!(state.dragging(), Some(SplitHandle::Left));

        assert!(state.pointer_move(area, 250));
        assert_eq!(state.layout(area).left.width(), 238);

        // Clamp against min_left when dragged too far left.
        assert!(state.pointer_move(area, 0));
        assert_eq!(state.layout(area).left.width(), 120);
        assert!(state.pointer_up());
        assert_eq!(state.dragging(), None);
    }

    #[test]
    fn keyboard_nudge_adjusts_focused_divider() {
        let mut state = ThreePaneState::new(174, 230, 120, 260, 160, 8);
        let area = studio_area(944);
        state.focus_handle(Some(SplitHandle::Right));
        assert!(state.adjust_focused(area, -KEYBOARD_STEP));
        assert_eq!(state.preferred_right(), 238);
        assert!(state.adjust_focused(area, KEYBOARD_STEP * 2));
        assert_eq!(state.preferred_right(), 222);
    }

    #[test]
    fn collapses_below_min_total_and_recovers_preferences() {
        let mut state = ThreePaneState::new(210, 240, 120, 260, 160, 8);
        let small = studio_area(state.min_total_width() - 1);
        let collapsed = state.layout(small);
        assert!(collapsed.collapsed);
        assert!(collapsed.left.is_empty());
        assert!(collapsed.right.is_empty());
        assert_eq!(collapsed.center, small);
        assert!(collapsed.left_divider.is_none());
        assert!(collapsed.right_divider.is_none());
        assert!(!state.pointer_down(small, small.x0 + 10, small.y0 + 10));

        // Expanding back restores the previously preferred widths.
        let restored = state.layout(studio_area(944));
        assert!(!restored.collapsed);
        assert_eq!(restored.left.width(), 210);
        assert_eq!(restored.right.width(), 240);
    }
}
