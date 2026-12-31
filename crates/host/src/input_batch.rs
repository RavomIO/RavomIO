//! Ordered host input batching applied before frame presentation.
//!
//! Ensures viewport transforms (such as wheel zoom or window resize) and pointer
//! hit-testing happen in a deterministic sequence before presenting a frame, while
//! preserving event sequence numbers so clicks arriving before a zoom are mapped
//! under the pre-zoom viewport and clicks arriving after a zoom use the new viewport.

use ravomio_ui::pal::PalEvent;

use crate::OsPal;

/// Host viewport transform state used to map window coordinates to virtual panel pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportState {
    pub panel_width: i32,
    pub panel_height: i32,
    pub win_width: u32,
    pub win_height: u32,
    /// Integer zoom factor (`>= 1`).
    pub zoom: u32,
}

impl ViewportState {
    /// Creates a new viewport state matching a panel and host window size.
    pub fn new(panel_width: i32, panel_height: i32, win_width: u32, win_height: u32) -> Self {
        let pw = panel_width.max(1);
        let ph = panel_height.max(1);
        let ww = win_width.max(1);
        let wh = win_height.max(1);
        let base_scale = (ww / (pw as u32)).min(wh / (ph as u32)).max(1);
        Self {
            panel_width: pw,
            panel_height: ph,
            win_width: ww,
            win_height: wh,
            zoom: base_scale,
        }
    }

    /// Computes centered viewport `(offset_x, offset_y, scale)` inside the host window.
    pub fn viewport(&self) -> (i32, i32, u32) {
        let scale = self.zoom.max(1);
        let scaled_w = (self.panel_width.max(1) as u32).saturating_mul(scale) as i32;
        let scaled_h = (self.panel_height.max(1) as u32).saturating_mul(scale) as i32;
        let off_x = ((self.win_width as i32) - scaled_w) / 2;
        let off_y = ((self.win_height as i32) - scaled_h) / 2;
        (off_x, off_y, scale)
    }

    /// Maps window coordinates `(wx, wy)` to clamped virtual panel coordinates.
    pub fn map_point(&self, wx: f64, wy: f64) -> (i32, i32) {
        let (off_x, off_y, scale) = self.viewport();
        let s = scale.max(1) as i32;
        let px = ((wx as i32) - off_x)
            .div_euclid(s)
            .clamp(0, self.panel_width.max(1) - 1);
        let py = ((wy as i32) - off_y)
            .div_euclid(s)
            .clamp(0, self.panel_height.max(1) - 1);
        (px, py)
    }

    /// Applies an integer zoom delta, clamping to `1..=max_zoom`.
    pub fn apply_zoom_delta(&mut self, steps: i32, max_zoom: u32) {
        let max_z = max_zoom.max(1) as i64;
        let next = (self.zoom as i64 + steps as i64).clamp(1, max_z) as u32;
        self.zoom = next;
    }
}

/// Native host input event captured before frame presentation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HostInputKind {
    ZoomDelta { steps: i32 },
    WindowResize { width: u32, height: u32 },
    PointerMove { wx: f64, wy: f64 },
    PointerDown { wx: f64, wy: f64 },
    PointerUp { wx: f64, wy: f64 },
}

/// Native host input tagged with its arrival sequence number.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SequencedHostInput {
    pub seq: u64,
    pub kind: HostInputKind,
}

/// Mapped pointer event emitted during [`InputBatch::apply_before_present`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedPointerEvent {
    pub seq: u64,
    pub event: PalEvent,
    pub viewport_zoom: u32,
}

/// Summary of applying one input batch before presenting a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputBatchReport {
    pub zoom_before: u32,
    pub zoom_after: u32,
    pub viewport_changed: bool,
    pub events: Vec<AppliedPointerEvent>,
}

/// Accumulates host inputs and applies them in strict sequence order before presenting.
#[derive(Debug, Default)]
pub struct InputBatch {
    next_seq: u64,
    pending: Vec<SequencedHostInput>,
    max_zoom: u32,
}

impl InputBatch {
    /// Creates an empty batch with default maximum zoom (`16`).
    pub fn new() -> Self {
        Self {
            next_seq: 0,
            pending: Vec::new(),
            max_zoom: 16,
        }
    }

    /// Creates an empty batch with an explicit maximum zoom factor.
    pub fn with_max_zoom(max_zoom: u32) -> Self {
        Self {
            next_seq: 0,
            pending: Vec::new(),
            max_zoom: max_zoom.max(1),
        }
    }

    /// Enqueues a native host input and returns its assigned sequence number.
    pub fn push(&mut self, kind: HostInputKind) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.pending.push(SequencedHostInput { seq, kind });
        seq
    }

    /// Number of pending events in the batch.
    #[inline]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Returns `true` when no events are queued.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Applies all queued inputs in sequence order:
    /// viewport updates take effect immediately for subsequent events in the same batch,
    /// while earlier pointer events retain the viewport state active at their sequence number.
    pub fn apply_before_present(
        &mut self,
        viewport: &mut ViewportState,
        pal: &mut OsPal,
    ) -> InputBatchReport {
        let zoom_before = viewport.zoom;
        let win_before = (viewport.win_width, viewport.win_height);
        let mut events = Vec::new();

        for input in self.pending.drain(..) {
            match input.kind {
                HostInputKind::ZoomDelta { steps } => {
                    viewport.apply_zoom_delta(steps, self.max_zoom);
                }
                HostInputKind::WindowResize { width, height } => {
                    viewport.win_width = width.max(1);
                    viewport.win_height = height.max(1);
                }
                HostInputKind::PointerMove { wx, wy } => {
                    let (x, y) = viewport.map_point(wx, wy);
                    let ev = PalEvent::PointerMove { x, y };
                    pal.push_event(ev);
                    events.push(AppliedPointerEvent {
                        seq: input.seq,
                        event: ev,
                        viewport_zoom: viewport.zoom,
                    });
                }
                HostInputKind::PointerDown { wx, wy } => {
                    let (x, y) = viewport.map_point(wx, wy);
                    let ev = PalEvent::PointerDown { x, y };
                    pal.push_event(ev);
                    events.push(AppliedPointerEvent {
                        seq: input.seq,
                        event: ev,
                        viewport_zoom: viewport.zoom,
                    });
                }
                HostInputKind::PointerUp { wx, wy } => {
                    let (x, y) = viewport.map_point(wx, wy);
                    let ev = PalEvent::PointerUp { x, y };
                    pal.push_event(ev);
                    events.push(AppliedPointerEvent {
                        seq: input.seq,
                        event: ev,
                        viewport_zoom: viewport.zoom,
                    });
                }
            }
        }

        let viewport_changed =
            viewport.zoom != zoom_before || (viewport.win_width, viewport.win_height) != win_before;
        if viewport_changed {
            pal.push_event(PalEvent::RedrawRequested);
        }

        InputBatchReport {
            zoom_before,
            zoom_after: viewport.zoom,
            viewport_changed,
            events,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravomio_ui::pal::Pal;

    #[test]
    fn zoom_then_click_in_same_batch_uses_new_scale_for_first_output() {
        let mut pal = OsPal::new_virtual(100, 100, 0);
        let mut vp = ViewportState::new(100, 100, 400, 400);
        assert_eq!(vp.zoom, 4);

        let mut batch = InputBatch::new();
        let zoom_seq = batch.push(HostInputKind::ZoomDelta { steps: 1 });
        let click_seq = batch.push(HostInputKind::PointerDown {
            wx: 100.0,
            wy: 100.0,
        });
        assert!(zoom_seq < click_seq);

        let report = batch.apply_before_present(&mut vp, &mut pal);
        assert_eq!(report.zoom_before, 4);
        assert_eq!(report.zoom_after, 5);
        assert!(report.viewport_changed);
        assert_eq!(report.events.len(), 1);
        assert_eq!(report.events[0].seq, click_seq);
        assert_eq!(report.events[0].viewport_zoom, 5);

        // At zoom=5 inside a 400x400 window, off_x = (400 - 500) / 2 = -50.
        // So wx=100 maps to (100 - (-50)) / 5 = 30.
        assert_eq!(
            report.events[0].event,
            PalEvent::PointerDown { x: 30, y: 30 }
        );
        assert_eq!(
            pal.poll_event().unwrap(),
            Some(PalEvent::PointerDown { x: 30, y: 30 })
        );
        assert_eq!(pal.poll_event().unwrap(), Some(PalEvent::RedrawRequested));
        assert_eq!(pal.poll_event().unwrap(), None);
    }

    #[test]
    fn click_then_zoom_preserves_pre_zoom_hit_and_fires_once() {
        let mut pal = OsPal::new_virtual(100, 100, 0);
        let mut vp = ViewportState::new(100, 100, 400, 400);
        assert_eq!(vp.zoom, 4);

        let mut batch = InputBatch::new();
        let click_seq = batch.push(HostInputKind::PointerDown {
            wx: 100.0,
            wy: 100.0,
        });
        let zoom_seq = batch.push(HostInputKind::ZoomDelta { steps: 1 });
        assert!(click_seq < zoom_seq);

        let report = batch.apply_before_present(&mut vp, &mut pal);
        assert_eq!(report.zoom_before, 4);
        assert_eq!(report.zoom_after, 5);
        assert!(report.viewport_changed);
        assert_eq!(report.events.len(), 1);
        assert_eq!(report.events[0].seq, click_seq);
        assert_eq!(report.events[0].viewport_zoom, 4);

        // At zoom=4 inside a 400x400 window, off_x = 0, so wx=100 maps to 25.
        assert_eq!(
            report.events[0].event,
            PalEvent::PointerDown { x: 25, y: 25 }
        );
        let mut clicks = 0;
        while let Some(ev) = pal.poll_event().unwrap() {
            if matches!(ev, PalEvent::PointerDown { .. }) {
                clicks += 1;
            }
        }
        assert_eq!(clicks, 1);
    }
}
