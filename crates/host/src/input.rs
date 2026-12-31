//! Input device tracking and touch-emulation mapping for `ravomio-host`.
//!
//! Prevents touch-simulated pointer events from leaving stale hover highlights
//! or triggering unnecessary layout rebuilds while scrolling. Only a subsequent
//! real mouse move re-enables hover state.

use ravomio_ui::pal::PalEvent;

/// Physical or emulated pointer device origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerDevice {
    /// Physical mouse / trackpad cursor.
    Mouse,
    /// Capacitive touch screen or touch-emulated pointer.
    Touch,
}

/// Phase of a pointer interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerPhase {
    /// Pointer pressed down.
    Down,
    /// Pointer moved.
    Move,
    /// Pointer released normally.
    Up,
    /// Pointer interaction cancelled (distinct from control blur).
    Cancel,
}

/// Outcome of mapping a single pointer event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerOutcome {
    /// Optional translated [`PalEvent`] to enqueue.
    pub event: Option<PalEvent>,
    /// Whether this event requires a UI rebuild (e.g. hover/press state change).
    pub needs_rebuild: bool,
}

/// Tracks pointer device origin, press/hover separation, and touch emulation.
#[derive(Debug, Clone)]
pub struct PointerMapper {
    touch_emulation: bool,
    active_device: Option<PointerDevice>,
    pressed: bool,
    hovered: bool,
    hover_suppressed: bool,
    tooltip_active: bool,
    position: Option<(i32, i32)>,
}

impl Default for PointerMapper {
    fn default() -> Self {
        Self::new(false)
    }
}

impl PointerMapper {
    /// Creates a new [`PointerMapper`], optionally enabling touch emulation mode.
    #[inline]
    pub const fn new(touch_emulation: bool) -> Self {
        Self {
            touch_emulation,
            active_device: None,
            pressed: false,
            hovered: false,
            hover_suppressed: false,
            tooltip_active: false,
            position: None,
        }
    }

    /// Enables or disables touch emulation mode.
    #[inline]
    pub fn set_touch_emulation(&mut self, enabled: bool) {
        self.touch_emulation = enabled;
        if enabled {
            self.hovered = false;
            self.hover_suppressed = true;
            self.tooltip_active = false;
        }
    }

    /// Returns `true` when touch emulation mode is enabled.
    #[inline]
    pub const fn is_touch_emulation(&self) -> bool {
        self.touch_emulation
    }

    /// Returns the most recent effective pointer device.
    #[inline]
    pub const fn active_device(&self) -> Option<PointerDevice> {
        self.active_device
    }

    /// Returns `true` when the target is currently pressed.
    #[inline]
    pub const fn is_pressed(&self) -> bool {
        self.pressed
    }

    /// Returns `true` when the target is currently hovered.
    #[inline]
    pub const fn is_hovered(&self) -> bool {
        self.hovered
    }

    /// Returns `true` when hover is suppressed after a touch interaction.
    #[inline]
    pub const fn is_hover_suppressed(&self) -> bool {
        self.hover_suppressed
    }

    /// Returns `true` when a hover tooltip overlay should remain visible.
    #[inline]
    pub const fn tooltip_active(&self) -> bool {
        self.tooltip_active
    }

    /// Returns the last recorded virtual panel coordinates.
    #[inline]
    pub const fn position(&self) -> Option<(i32, i32)> {
        self.position
    }

    /// Processes a pointer event and returns the translated [`PalEvent`] plus
    /// whether the caller needs to rebuild layout for hover/press feedback.
    pub fn handle_pointer(
        &mut self,
        raw_device: PointerDevice,
        phase: PointerPhase,
        x: i32,
        y: i32,
        in_target: bool,
    ) -> PointerOutcome {
        let device = if self.touch_emulation {
            PointerDevice::Touch
        } else {
            raw_device
        };

        self.active_device = Some(device);
        self.position = Some((x, y));

        let prev_pressed = self.pressed;
        let prev_hovered = self.hovered;
        let prev_tooltip = self.tooltip_active;

        let event = match (device, phase) {
            (PointerDevice::Touch, PointerPhase::Down) => {
                self.hover_suppressed = true;
                self.hovered = false;
                self.tooltip_active = false;
                self.pressed = in_target;
                Some(PalEvent::PointerDown { x, y })
            }
            (PointerDevice::Touch, PointerPhase::Move) => {
                self.hover_suppressed = true;
                self.hovered = false;
                self.tooltip_active = false;
                Some(PalEvent::PointerMove { x, y })
            }
            (PointerDevice::Touch, PointerPhase::Up | PointerPhase::Cancel) => {
                self.pressed = false;
                self.hovered = false;
                self.tooltip_active = false;
                self.hover_suppressed = true;
                Some(PalEvent::PointerUp { x, y })
            }
            (PointerDevice::Mouse, PointerPhase::Move) => {
                self.hover_suppressed = false;
                self.hovered = in_target;
                self.tooltip_active = in_target;
                Some(PalEvent::PointerMove { x, y })
            }
            (PointerDevice::Mouse, PointerPhase::Down) => {
                self.hover_suppressed = false;
                self.pressed = in_target;
                self.hovered = in_target;
                Some(PalEvent::PointerDown { x, y })
            }
            (PointerDevice::Mouse, PointerPhase::Up) => {
                self.pressed = false;
                self.hovered = in_target && !self.hover_suppressed;
                Some(PalEvent::PointerUp { x, y })
            }
            (PointerDevice::Mouse, PointerPhase::Cancel) => {
                self.pressed = false;
                self.hovered = false;
                self.tooltip_active = false;
                Some(PalEvent::PointerUp { x, y })
            }
        };

        let needs_rebuild = self.pressed != prev_pressed
            || self.hovered != prev_hovered
            || self.tooltip_active != prev_tooltip;

        PointerOutcome {
            event,
            needs_rebuild,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_press_hold_slide_and_release_never_hovers() {
        let mut mapper = PointerMapper::new(false);

        let down = mapper.handle_pointer(PointerDevice::Touch, PointerPhase::Down, 40, 20, true);
        assert_eq!(down.event, Some(PalEvent::PointerDown { x: 40, y: 20 }));
        assert!(down.needs_rebuild);
        assert!(mapper.is_pressed());
        assert!(!mapper.is_hovered());
        assert!(mapper.is_hover_suppressed());
        assert!(!mapper.tooltip_active());

        // Sliding while touching must not trigger hover or extra layout rebuilds.
        let mut scroll_rebuilds = 0u32;
        for step in 1..=5 {
            let mv = mapper.handle_pointer(
                PointerDevice::Touch,
                PointerPhase::Move,
                40,
                20 + step * 8,
                step < 3,
            );
            if mv.needs_rebuild {
                scroll_rebuilds += 1;
            }
            assert!(!mapper.is_hovered());
            assert!(mapper.is_hover_suppressed());
            assert!(!mapper.tooltip_active());
        }
        assert_eq!(scroll_rebuilds, 0);

        // Release clears pressed and leaves no tooltip or hover residue.
        let up = mapper.handle_pointer(PointerDevice::Touch, PointerPhase::Up, 40, 60, true);
        assert_eq!(up.event, Some(PalEvent::PointerUp { x: 40, y: 60 }));
        assert!(up.needs_rebuild);
        assert!(!mapper.is_pressed());
        assert!(!mapper.is_hovered());
        assert!(mapper.is_hover_suppressed());
        assert!(!mapper.tooltip_active());
    }

    #[test]
    fn real_mouse_move_restores_hover_after_touch() {
        let mut mapper = PointerMapper::new(false);

        mapper.handle_pointer(PointerDevice::Touch, PointerPhase::Down, 10, 10, true);
        mapper.handle_pointer(PointerDevice::Touch, PointerPhase::Up, 10, 10, true);
        assert!(mapper.is_hover_suppressed());
        assert!(!mapper.is_hovered());

        let mv = mapper.handle_pointer(PointerDevice::Mouse, PointerPhase::Move, 12, 12, true);
        assert!(mv.needs_rebuild);
        assert_eq!(mapper.active_device(), Some(PointerDevice::Mouse));
        assert!(!mapper.is_hover_suppressed());
        assert!(mapper.is_hovered());
        assert!(mapper.tooltip_active());
    }

    #[test]
    fn touch_emulation_suppresses_mouse_hover() {
        let mut mapper = PointerMapper::new(true);

        let mv = mapper.handle_pointer(PointerDevice::Mouse, PointerPhase::Move, 20, 20, true);
        assert!(!mv.needs_rebuild);
        assert_eq!(mapper.active_device(), Some(PointerDevice::Touch));
        assert!(!mapper.is_hovered());
        assert!(mapper.is_hover_suppressed());

        let down = mapper.handle_pointer(PointerDevice::Mouse, PointerPhase::Down, 20, 20, true);
        assert!(down.needs_rebuild);
        assert!(mapper.is_pressed());
        assert!(!mapper.is_hovered());

        let up = mapper.handle_pointer(PointerDevice::Mouse, PointerPhase::Cancel, 20, 20, true);
        assert!(up.needs_rebuild);
        assert!(!mapper.is_pressed());
        assert!(!mapper.is_hovered());
        assert!(!mapper.tooltip_active());
    }
}
