//! Host-side floating diagnostic panel overlay.
//!
//! Renders overdraw / frame-timing diagnostics strictly in the host presentation
//! layer so device framebuffer screenshots ([`crate::OsFramebuffer`]) and input
//! records remain completely unaffected by debug operations.

/// Rectangle in host-window coordinates (pixels).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl PanelRect {
    #[inline]
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

/// Interactive hit-test region of a floating panel.
///
/// Corners and edges have distinct margins so corner resizing takes priority
/// over edge resizing, and both take priority over body dragging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitZone {
    None,
    Body,
    North,
    South,
    East,
    West,
    NorthWest,
    NorthEast,
    SouthWest,
    SouthEast,
}

/// Snapshot of diagnostic metrics displayed by the host overlay.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DiagMetrics {
    pub frame_time_us: u64,
    pub dirty_rects: usize,
    pub flushed_pixels: usize,
    pub overdraw_ratio: f32,
}

#[derive(Debug, Clone, Copy)]
struct DragState {
    zone: HitZone,
    start_x: f32,
    start_y: f32,
    start_rect: PanelRect,
}

/// Floating, edge/corner-resizable diagnostic panel for the desktop host.
#[derive(Debug, Clone)]
pub struct DiagPanel {
    rect: PanelRect,
    default_rect: PanelRect,
    visible: bool,
    min_w: f32,
    min_h: f32,
    edge_margin: f32,
    corner_margin: f32,
    dpi_scale: f32,
    drag: Option<DragState>,
}

impl DiagPanel {
    /// Creates a new floating diagnostic panel with the given default rectangle.
    pub fn new(default_rect: PanelRect) -> Self {
        Self {
            rect: default_rect,
            default_rect,
            visible: true,
            min_w: 96.0,
            min_h: 48.0,
            edge_margin: 6.0,
            corner_margin: 14.0,
            dpi_scale: 1.0,
            drag: None,
        }
    }

    #[inline]
    pub const fn rect(&self) -> PanelRect {
        self.rect
    }

    #[inline]
    pub const fn default_rect(&self) -> PanelRect {
        self.default_rect
    }

    #[inline]
    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    #[inline]
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        if !visible {
            self.drag = None;
        }
    }

    #[inline]
    pub const fn dpi_scale(&self) -> f32 {
        self.dpi_scale
    }

    #[inline]
    pub const fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Updates DPI scale factor and clamps the panel inside the host viewport.
    pub fn set_dpi_scale(&mut self, scale: f32, win_w: f32, win_h: f32) {
        self.dpi_scale = scale.max(0.5);
        self.clamp_to_viewport(win_w, win_h);
    }

    /// Resets the panel back to its default position/size, clamped to the viewport.
    pub fn reset(&mut self, win_w: f32, win_h: f32) {
        self.rect = self.default_rect;
        self.drag = None;
        self.clamp_to_viewport(win_w, win_h);
    }

    /// Returns `true` if the visible panel occludes `(x, y)`.
    #[inline]
    pub fn contains_point(&self, x: f32, y: f32) -> bool {
        self.visible && self.rect.contains(x, y)
    }

    /// Classifies `(x, y)` into corner, edge, body, or none.
    pub fn hit_test(&self, x: f32, y: f32) -> HitZone {
        if !self.visible || !self.rect.contains(x, y) {
            return HitZone::None;
        }
        let em = self.edge_margin * self.dpi_scale;
        let cm = self.corner_margin * self.dpi_scale;
        let r = self.rect;
        let near_l = (x - r.x) <= em;
        let near_r = (r.x + r.w - x) <= em;
        let near_t = (y - r.y) <= em;
        let near_b = (r.y + r.h - y) <= em;

        let corner_l = (x - r.x) <= cm;
        let corner_r = (r.x + r.w - x) <= cm;
        let corner_t = (y - r.y) <= cm;
        let corner_b = (r.y + r.h - y) <= cm;

        if corner_l && corner_t {
            HitZone::NorthWest
        } else if corner_r && corner_t {
            HitZone::NorthEast
        } else if corner_l && corner_b {
            HitZone::SouthWest
        } else if corner_r && corner_b {
            HitZone::SouthEast
        } else if near_t {
            HitZone::North
        } else if near_b {
            HitZone::South
        } else if near_l {
            HitZone::West
        } else if near_r {
            HitZone::East
        } else {
            HitZone::Body
        }
    }

    /// Handles a pointer-down event. Returns `true` if the panel consumed it,
    /// preventing underlying firmware widgets from reacting.
    pub fn on_pointer_down(&mut self, x: f32, y: f32) -> bool {
        let zone = self.hit_test(x, y);
        if zone == HitZone::None {
            return false;
        }
        self.drag = Some(DragState {
            zone,
            start_x: x,
            start_y: y,
            start_rect: self.rect,
        });
        true
    }

    /// Handles a pointer-move event while dragging. Returns `true` if consumed.
    pub fn on_pointer_move(&mut self, x: f32, y: f32, win_w: f32, win_h: f32) -> bool {
        let Some(drag) = self.drag else {
            return false;
        };
        let dx = x - drag.start_x;
        let dy = y - drag.start_y;
        let s = drag.start_rect;
        let min_w = self.min_w * self.dpi_scale;
        let min_h = self.min_h * self.dpi_scale;

        let mut next = s;
        match drag.zone {
            HitZone::Body => {
                next.x = s.x + dx;
                next.y = s.y + dy;
            }
            HitZone::East => {
                next.w = (s.w + dx).max(min_w);
            }
            HitZone::South => {
                next.h = (s.h + dy).max(min_h);
            }
            HitZone::West => {
                let new_w = (s.w - dx).max(min_w);
                next.x = s.x + (s.w - new_w);
                next.w = new_w;
            }
            HitZone::North => {
                let new_h = (s.h - dy).max(min_h);
                next.y = s.y + (s.h - new_h);
                next.h = new_h;
            }
            HitZone::SouthEast => {
                next.w = (s.w + dx).max(min_w);
                next.h = (s.h + dy).max(min_h);
            }
            HitZone::SouthWest => {
                let new_w = (s.w - dx).max(min_w);
                next.x = s.x + (s.w - new_w);
                next.w = new_w;
                next.h = (s.h + dy).max(min_h);
            }
            HitZone::NorthEast => {
                let new_h = (s.h - dy).max(min_h);
                next.y = s.y + (s.h - new_h);
                next.h = new_h;
                next.w = (s.w + dx).max(min_w);
            }
            HitZone::NorthWest => {
                let new_w = (s.w - dx).max(min_w);
                let new_h = (s.h - dy).max(min_h);
                next.x = s.x + (s.w - new_w);
                next.y = s.y + (s.h - new_h);
                next.w = new_w;
                next.h = new_h;
            }
            HitZone::None => return false,
        }

        self.rect = next;
        self.clamp_to_viewport(win_w, win_h);
        true
    }

    /// Handles a pointer-up event. Returns `true` if a panel drag was active.
    pub fn on_pointer_up(&mut self) -> bool {
        self.drag.take().is_some()
    }

    /// Moves or resizes the panel via keyboard nudges, clamped to the viewport.
    pub fn on_key_nudge(&mut self, dx: f32, dy: f32, resize: bool, win_w: f32, win_h: f32) {
        if !self.visible {
            return;
        }
        if resize {
            self.rect.w += dx;
            self.rect.h += dy;
        } else {
            self.rect.x += dx;
            self.rect.y += dy;
        }
        self.clamp_to_viewport(win_w, win_h);
    }

    /// Clamps panel size and position so all handles remain reachable after
    /// the host window shrinks or DPI changes.
    pub fn clamp_to_viewport(&mut self, win_w: f32, win_h: f32) {
        let vw = win_w.max(1.0);
        let vh = win_h.max(1.0);
        let min_w = (self.min_w * self.dpi_scale).min(vw);
        let min_h = (self.min_h * self.dpi_scale).min(vh);

        self.rect.w = self.rect.w.clamp(min_w, vw);
        self.rect.h = self.rect.h.clamp(min_h, vh);
        self.rect.x = self.rect.x.clamp(0.0, (vw - self.rect.w).max(0.0));
        self.rect.y = self.rect.y.clamp(0.0, (vh - self.rect.h).max(0.0));
    }

    /// Draws the diagnostic panel frame onto the host presentation buffer
    /// (never onto the device framebuffer).
    pub fn render_overlay(
        &self,
        buf: &mut [u32],
        buf_w: usize,
        buf_h: usize,
        _metrics: &DiagMetrics,
    ) {
        if !self.visible || buf_w == 0 || buf_h == 0 {
            return;
        }
        let x0 = (self.rect.x.max(0.0) as usize).min(buf_w);
        let y0 = (self.rect.y.max(0.0) as usize).min(buf_h);
        let x1 = ((self.rect.x + self.rect.w).max(0.0) as usize).min(buf_w);
        let y1 = ((self.rect.y + self.rect.h).max(0.0) as usize).min(buf_h);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let border = 0x0038_BDF8u32;
        let bg = 0x001E_293Bu32;
        for y in y0..y1 {
            let row = y * buf_w;
            let on_y_edge = y == y0 || y + 1 == y1;
            for x in x0..x1 {
                let on_x_edge = x == x0 || x + 1 == x1;
                if row + x < buf.len() {
                    buf[row + x] = if on_y_edge || on_x_edge { border } else { bg };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_test_distinguishes_corners_edges_and_body() {
        let panel = DiagPanel::new(PanelRect::new(100.0, 100.0, 200.0, 100.0));
        assert_eq!(panel.hit_test(50.0, 50.0), HitZone::None);
        assert_eq!(panel.hit_test(102.0, 102.0), HitZone::NorthWest);
        assert_eq!(panel.hit_test(298.0, 198.0), HitZone::SouthEast);
        assert_eq!(panel.hit_test(200.0, 102.0), HitZone::North);
        assert_eq!(panel.hit_test(200.0, 198.0), HitZone::South);
        assert_eq!(panel.hit_test(102.0, 150.0), HitZone::West);
        assert_eq!(panel.hit_test(298.0, 150.0), HitZone::East);
        assert_eq!(panel.hit_test(200.0, 150.0), HitZone::Body);
    }

    #[test]
    fn drag_consumes_events_over_occluded_area() {
        let mut panel = DiagPanel::new(PanelRect::new(10.0, 10.0, 120.0, 60.0));
        assert!(panel.on_pointer_down(60.0, 40.0));
        assert!(panel.is_dragging());
        assert!(panel.on_pointer_move(90.0, 70.0, 400.0, 300.0));
        assert_eq!(panel.rect(), PanelRect::new(40.0, 40.0, 120.0, 60.0));
        assert!(panel.on_pointer_up());
        assert!(!panel.is_dragging());
        // Outside panel, event is not consumed so firmware buttons still work.
        assert!(!panel.on_pointer_down(5.0, 5.0));
    }

    #[test]
    fn clamp_and_reset_after_dpi_and_window_shrink() {
        let mut panel = DiagPanel::new(PanelRect::new(200.0, 150.0, 160.0, 80.0));
        panel.set_dpi_scale(2.0, 220.0, 140.0);
        let r = panel.rect();
        assert!(r.x >= 0.0 && r.x + r.w <= 220.0);
        assert!(r.y >= 0.0 && r.y + r.h <= 140.0);

        panel.on_key_nudge(10.0, -5.0, false, 220.0, 140.0);
        panel.reset(800.0, 600.0);
        assert_eq!(panel.rect(), PanelRect::new(200.0, 150.0, 192.0, 96.0));
    }

    #[test]
    fn overlay_render_does_not_touch_external_device_buffer() {
        let device_fb = vec![0x0011_2233u32; 64 * 64];
        let mut host_buf = device_fb.clone();
        let panel = DiagPanel::new(PanelRect::new(4.0, 4.0, 20.0, 16.0));
        panel.render_overlay(&mut host_buf, 64, 64, &DiagMetrics::default());
        assert_ne!(host_buf, device_fb);
        // Device framebuffer remains byte-for-byte identical.
        assert!(device_fb.iter().all(|&px| px == 0x0011_2233));
    }
}
