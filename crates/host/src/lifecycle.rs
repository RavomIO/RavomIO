//! Observable window/surface/listener lifecycle tracking for `preview` and `designer` hosts.
//!
//! Tracks session generations so late callbacks from a closed or replaced window are dropped
//! rather than delivered to a newly opened window.

/// Host window role tracked by [`WindowLifecycle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    /// `mio preview` host window.
    Preview,
    /// `designer` host window.
    Designer,
}

/// How a window session was terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOrigin {
    /// User/window-manager close request (`CloseRequested`, `Escape`, etc.).
    Normal,
    /// Host proactively tore down the window/surface.
    HostDestroy,
}

/// Token identifying a specific window session instance and generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionHandle {
    pub kind: WindowKind,
    pub generation: u64,
}

/// Snapshot of observable lifecycle counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LifecycleCounters {
    pub live_windows: usize,
    pub live_surfaces: usize,
    pub live_listeners: usize,
    pub created_total: u64,
    pub closed_total: u64,
    pub host_destroyed_total: u64,
    pub double_close_ignored: u64,
    pub stale_callbacks_dropped: u64,
    pub redraws_requested: u64,
    pub redraws_suppressed_after_close: u64,
}

/// Tracks active `preview` / `designer` window sessions and enforces generation checks.
#[derive(Debug, Default)]
pub struct WindowLifecycle {
    next_generation: u64,
    preview_active: Option<u64>,
    designer_active: Option<u64>,
    counters: LifecycleCounters,
}

impl WindowLifecycle {
    /// Creates an empty lifecycle tracker with all live counters at zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a snapshot of the current observable counters.
    #[inline]
    pub fn counters(&self) -> LifecycleCounters {
        self.counters
    }

    /// Opens a new window session for `kind`, returning its [`SessionHandle`].
    ///
    /// If a previous session of the same `kind` is still open, it is closed first as
    /// [`CloseOrigin::HostDestroy`] so live counts never leak.
    pub fn open(&mut self, kind: WindowKind) -> SessionHandle {
        if let Some(prev_gen) = *self.slot(kind) {
            self.close(
                SessionHandle {
                    kind,
                    generation: prev_gen,
                },
                CloseOrigin::HostDestroy,
            );
        }

        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        *self.slot(kind) = Some(generation);

        self.counters.live_windows += 1;
        self.counters.live_surfaces += 1;
        self.counters.live_listeners += 1;
        self.counters.created_total += 1;

        SessionHandle { kind, generation }
    }

    /// Closes a window session idempotently.
    ///
    /// Returns `true` if this call closed the live session, or `false` if the session was
    /// already closed or superseded by a newer generation.
    pub fn close(&mut self, handle: SessionHandle, origin: CloseOrigin) -> bool {
        let slot = self.slot(handle.kind);
        if *slot != Some(handle.generation) {
            self.counters.double_close_ignored += 1;
            return false;
        }
        *slot = None;

        self.counters.live_windows = self.counters.live_windows.saturating_sub(1);
        self.counters.live_surfaces = self.counters.live_surfaces.saturating_sub(1);
        self.counters.live_listeners = self.counters.live_listeners.saturating_sub(1);
        self.counters.closed_total += 1;
        if origin == CloseOrigin::HostDestroy {
            self.counters.host_destroyed_total += 1;
        }
        true
    }

    /// Reopens `kind`, closing any existing session via [`CloseOrigin::HostDestroy`].
    pub fn reopen(&mut self, kind: WindowKind) -> SessionHandle {
        self.open(kind)
    }

    /// Validates whether a callback carrying `handle` may be delivered to the live window.
    ///
    /// Stale or post-close callbacks are rejected and counted in `stale_callbacks_dropped`.
    pub fn accept_callback(&mut self, handle: SessionHandle) -> bool {
        if *self.slot(handle.kind) == Some(handle.generation) {
            true
        } else {
            self.counters.stale_callbacks_dropped += 1;
            false
        }
    }

    /// Records a redraw request for `handle`.
    ///
    /// Returns `false` and increments `redraws_suppressed_after_close` if the window is
    /// no longer open with that generation.
    pub fn request_redraw(&mut self, handle: SessionHandle) -> bool {
        if *self.slot(handle.kind) == Some(handle.generation) {
            self.counters.redraws_requested += 1;
            true
        } else {
            self.counters.redraws_suppressed_after_close += 1;
            false
        }
    }

    fn slot(&mut self, kind: WindowKind) -> &mut Option<u64> {
        match kind {
            WindowKind::Preview => &mut self.preview_active,
            WindowKind::Designer => &mut self.designer_active,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_create_and_destroy_100_times_returns_to_baseline() {
        let mut lc = WindowLifecycle::new();

        for i in 0..100 {
            let kind = if i % 2 == 0 {
                WindowKind::Preview
            } else {
                WindowKind::Designer
            };
            let origin = if i % 3 == 0 {
                CloseOrigin::HostDestroy
            } else {
                CloseOrigin::Normal
            };

            let handle = lc.open(kind);
            assert!(lc.request_redraw(handle));
            assert!(lc.accept_callback(handle));
            assert!(lc.close(handle, origin));

            let c = lc.counters();
            assert_eq!(c.live_windows, 0);
            assert_eq!(c.live_surfaces, 0);
            assert_eq!(c.live_listeners, 0);
        }

        let c = lc.counters();
        assert_eq!(c.created_total, 100);
        assert_eq!(c.closed_total, 100);
        assert_eq!(c.host_destroyed_total, 34);
        assert_eq!(c.double_close_ignored, 0);
        assert_eq!(c.stale_callbacks_dropped, 0);
        assert_eq!(c.redraws_requested, 100);
        assert_eq!(c.redraws_suppressed_after_close, 0);
    }

    #[test]
    fn double_close_and_post_close_redraw_are_safe() {
        let mut lc = WindowLifecycle::new();
        let h = lc.open(WindowKind::Preview);

        assert!(lc.close(h, CloseOrigin::Normal));
        assert!(!lc.close(h, CloseOrigin::Normal));
        assert!(!lc.close(h, CloseOrigin::HostDestroy));
        assert!(!lc.request_redraw(h));
        assert!(!lc.accept_callback(h));

        let c = lc.counters();
        assert_eq!(c.live_windows, 0);
        assert_eq!(c.live_surfaces, 0);
        assert_eq!(c.live_listeners, 0);
        assert_eq!(c.closed_total, 1);
        assert_eq!(c.double_close_ignored, 2);
        assert_eq!(c.redraws_suppressed_after_close, 1);
        assert_eq!(c.stale_callbacks_dropped, 1);
    }

    #[test]
    fn late_callback_from_previous_generation_is_dropped_after_reopen() {
        let mut lc = WindowLifecycle::new();
        let old_h = lc.open(WindowKind::Designer);
        let new_h = lc.reopen(WindowKind::Designer);

        assert_ne!(old_h.generation, new_h.generation);
        assert!(!lc.accept_callback(old_h));
        assert!(!lc.request_redraw(old_h));
        assert!(lc.accept_callback(new_h));
        assert!(lc.request_redraw(new_h));

        let c = lc.counters();
        assert_eq!(c.live_windows, 1);
        assert_eq!(c.live_surfaces, 1);
        assert_eq!(c.live_listeners, 1);
        assert_eq!(c.host_destroyed_total, 1);
        assert_eq!(c.stale_callbacks_dropped, 1);
        assert_eq!(c.redraws_suppressed_after_close, 1);
        assert_eq!(c.redraws_requested, 1);
    }
}
