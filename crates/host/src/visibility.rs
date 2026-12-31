//! Host window visibility state machine decoupled from the business virtual clock.
//!
//! Separates focus loss, occlusion/minimization, and same-size restoration so
//! decorative animations pause while hidden, device updates remain accepted, and
//! restoring a window validates the surface and presents the latest state without
//! bursting historical animation frames.

/// Current visibility and surface validity flags for a host window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibilityState {
    pub focused: bool,
    pub occluded: bool,
    pub surface_valid: bool,
    /// Set when transitioning back from hidden/occluded or 0x0 size so the next
    /// visible frame rebuilds window pixels even if dimensions are unchanged.
    pub needs_full_restore: bool,
}

impl Default for VisibilityState {
    fn default() -> Self {
        Self {
            focused: true,
            occluded: false,
            surface_valid: true,
            needs_full_restore: false,
        }
    }
}

/// Counters recorded while the window is hidden and across restores.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VisibilityMetrics {
    pub hidden_device_updates: u64,
    pub hidden_redraw_suppressed: u64,
    pub restore_rebuilds: u64,
}

/// Result of preparing a frame for presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentPlan {
    pub should_present: bool,
    pub rebuild_surface: bool,
    /// Clamped/jumped clock timestamp so restore renders the latest state
    /// instead of replaying historical animation steps.
    pub effective_clock_ms: u64,
}

/// Tracks window focus, occlusion, and surface validity independently of UI time.
#[derive(Debug, Default)]
pub struct VisibilityController {
    state: VisibilityState,
    metrics: VisibilityMetrics,
}

impl VisibilityController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> VisibilityState {
        self.state
    }

    pub fn metrics(&self) -> VisibilityMetrics {
        self.metrics
    }

    /// True when the window is not occluded or minimized.
    #[inline]
    pub fn is_visible(&self) -> bool {
        !self.state.occluded
    }

    /// Decorative animations run only when visible and focused.
    #[inline]
    pub fn should_animate_decorative(&self) -> bool {
        !self.state.occluded && self.state.focused
    }

    /// Updates focus state without invalidating surface contents.
    pub fn on_focus_changed(&mut self, focused: bool) {
        self.state.focused = focused;
    }

    /// Updates occlusion/minimization state. Restoring from occluded always
    /// invalidates the surface and requests a full rebuild, even if size matches.
    pub fn on_occluded_changed(&mut self, occluded: bool) {
        if self.state.occluded == occluded {
            return;
        }
        self.state.occluded = occluded;
        if occluded {
            self.state.surface_valid = false;
        } else {
            self.state.surface_valid = false;
            self.state.needs_full_restore = true;
        }
    }

    /// Handles window resize, treating `0x0` (common on minimize) as occluded.
    pub fn on_resized(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            self.on_occluded_changed(true);
        } else if self.state.occluded {
            self.on_occluded_changed(false);
        } else {
            self.state.surface_valid = false;
        }
    }

    /// Records a device update. Updates are never dropped while hidden; returns
    /// whether the host should request an immediate redraw.
    pub fn record_device_update(&mut self) -> bool {
        if self.state.occluded {
            self.metrics.hidden_device_updates += 1;
            self.metrics.hidden_redraw_suppressed += 1;
            false
        } else {
            true
        }
    }

    /// Checks whether a redraw request should be sent to the OS window.
    pub fn should_request_redraw(&mut self) -> bool {
        if self.state.occluded {
            self.metrics.hidden_redraw_suppressed += 1;
            false
        } else {
            true
        }
    }

    /// Computes whether to present and whether to rebuild the surface for `now_ms`.
    pub fn prepare_present(&mut self, now_ms: u64) -> PresentPlan {
        if self.state.occluded {
            return PresentPlan {
                should_present: false,
                rebuild_surface: false,
                effective_clock_ms: now_ms,
            };
        }
        let rebuild = self.state.needs_full_restore || !self.state.surface_valid;
        if self.state.needs_full_restore {
            self.metrics.restore_rebuilds += 1;
        }
        self.state.surface_valid = true;
        self.state.needs_full_restore = false;
        PresentPlan {
            should_present: true,
            rebuild_surface: rebuild,
            effective_clock_ms: now_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_loss_pauses_decorative_but_keeps_window_visible() {
        let mut vc = VisibilityController::new();
        assert!(vc.is_visible());
        assert!(vc.should_animate_decorative());

        vc.on_focus_changed(false);
        assert!(vc.is_visible());
        assert!(!vc.should_animate_decorative());
        assert!(vc.state().surface_valid);
        assert!(vc.should_request_redraw());
    }

    #[test]
    fn occluded_suppresses_redraws_while_accepting_device_updates() {
        let mut vc = VisibilityController::new();
        vc.on_occluded_changed(true);

        assert!(!vc.is_visible());
        assert!(!vc.should_animate_decorative());
        assert!(!vc.record_device_update());
        assert!(!vc.record_device_update());
        assert!(!vc.should_request_redraw());

        let m = vc.metrics();
        assert_eq!(m.hidden_device_updates, 2);
        assert_eq!(m.hidden_redraw_suppressed, 3);
        assert!(!vc.prepare_present(5_000).should_present);
    }

    #[test]
    fn same_size_restore_while_unfocused_rebuilds_once_at_latest_clock() {
        let mut vc = VisibilityController::new();
        // Minimize / occlude and lose focus.
        vc.on_focus_changed(false);
        vc.on_occluded_changed(true);
        vc.record_device_update();

        // Restore with the same dimensions while focus is still elsewhere.
        vc.on_occluded_changed(false);
        assert!(vc.is_visible());
        assert!(!vc.should_animate_decorative());
        assert!(vc.state().needs_full_restore);
        assert!(!vc.state().surface_valid);

        let plan = vc.prepare_present(12_345);
        assert!(plan.should_present);
        assert!(plan.rebuild_surface);
        assert_eq!(plan.effective_clock_ms, 12_345);
        assert_eq!(vc.metrics().restore_rebuilds, 1);

        // Next frame at same size does not trigger another full restore rebuild.
        let next = vc.prepare_present(12_361);
        assert!(next.should_present);
        assert!(!next.rebuild_surface);
        assert_eq!(vc.metrics().restore_rebuilds, 1);
    }
}
