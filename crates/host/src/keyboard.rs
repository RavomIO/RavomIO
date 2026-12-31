//! Keyboard physical-to-logical state tracking and focus-loss reconciliation.
//!
//! Inspired by Flutter's `HardwareKeyboard` reconciliation model:
//! - Tracks the physical key -> logical key mapping captured at key-down time so
//!   IME or modifier changes before key-up still release the original logical key.
//! - Distinguishes genuine presses, legitimate OS auto-repeats, abnormal duplicate
//!   presses, and spurious releases.
//! - Clears stale pressed-key and modifier state on focus loss, focus regain, and
//!   device reconnect without emitting business actions (such as `Confirm`).

use std::collections::HashMap;

use winit::event::ElementState;
use winit::keyboard::{Key, ModifiersState, PhysicalKey};

/// Normalized result of feeding a raw `winit` keyboard event into [`KeyStateTracker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyTransition {
    /// A new key-down transition. Callers may trigger business actions.
    Press { logical_key: Key },
    /// A legitimate OS auto-repeat (`repeat == true`) for an already-pressed key.
    Repeat { logical_key: Key },
    /// An abnormal duplicate press (`repeat == false`) for an already-pressed key.
    /// Must not trigger business actions.
    DuplicatePress,
    /// A key-up transition matching a previously pressed physical key.
    /// Carries the logical key recorded at press time.
    Release { logical_key: Key },
    /// A key-up transition for a key that was not tracked as pressed
    /// (for example, pressed in another window before focus was gained).
    SpuriousRelease,
}

/// Tracks pressed physical keys, their press-time logical keys, and modifier flags.
#[derive(Debug, Default)]
pub struct KeyStateTracker {
    pressed: HashMap<PhysicalKey, Key>,
    modifiers: ModifiersState,
}

impl KeyStateTracker {
    /// Creates an empty tracker with no pressed keys or modifiers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of currently tracked pressed physical keys.
    #[inline]
    pub fn pressed_count(&self) -> usize {
        self.pressed.len()
    }

    /// Returns `true` if `physical_key` is currently tracked as pressed.
    #[inline]
    pub fn is_pressed(&self, physical_key: &PhysicalKey) -> bool {
        self.pressed.contains_key(physical_key)
    }

    /// Returns the currently tracked modifier state.
    #[inline]
    pub fn modifiers(&self) -> ModifiersState {
        self.modifiers
    }

    /// Updates the tracked modifier state from `WindowEvent::ModifiersChanged`.
    pub fn on_modifiers_changed(&mut self, modifiers: ModifiersState) {
        self.modifiers = modifiers;
    }

    /// Normalizes a raw keyboard event and updates internal pressed-key state.
    pub fn on_key_event(
        &mut self,
        physical_key: PhysicalKey,
        logical_key: Key,
        state: ElementState,
        repeat: bool,
    ) -> KeyTransition {
        match state {
            ElementState::Pressed => {
                if let Some(existing) = self.pressed.get(&physical_key) {
                    if repeat {
                        KeyTransition::Repeat {
                            logical_key: existing.clone(),
                        }
                    } else {
                        KeyTransition::DuplicatePress
                    }
                } else {
                    self.pressed.insert(physical_key, logical_key.clone());
                    KeyTransition::Press { logical_key }
                }
            }
            ElementState::Released => match self.pressed.remove(&physical_key) {
                Some(original_logical) => KeyTransition::Release {
                    logical_key: original_logical,
                },
                None => KeyTransition::SpuriousRelease,
            },
        }
    }

    /// Clears all stale pressed keys and modifiers when the window loses focus.
    ///
    /// Returns the synthetic release entries `(physical_key, logical_key)` for
    /// state reconciliation only; callers must not dispatch business actions for them.
    pub fn reconcile_focus_lost(&mut self) -> Vec<(PhysicalKey, Key)> {
        self.clear_stale_state()
    }

    /// Clears any lingering pressed keys when the window regains focus and
    /// synchronizes modifier flags to `current_modifiers`.
    pub fn reconcile_focus_gained(
        &mut self,
        current_modifiers: ModifiersState,
    ) -> Vec<(PhysicalKey, Key)> {
        let cleared = self.pressed.drain().collect();
        self.modifiers = current_modifiers;
        cleared
    }

    /// Clears all stale pressed keys and modifiers when an input device reconnects.
    pub fn reconcile_device_reconnected(&mut self) -> Vec<(PhysicalKey, Key)> {
        self.clear_stale_state()
    }

    fn clear_stale_state(&mut self) -> Vec<(PhysicalKey, Key)> {
        self.modifiers = ModifiersState::empty();
        self.pressed.drain().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::{KeyCode, NamedKey};

    fn phys(code: KeyCode) -> PhysicalKey {
        PhysicalKey::Code(code)
    }

    #[test]
    fn focus_lost_clears_shift_and_enter_without_business_actions() {
        let mut tracker = KeyStateTracker::new();
        tracker.on_modifiers_changed(ModifiersState::SHIFT);

        assert_eq!(
            tracker.on_key_event(
                phys(KeyCode::ShiftLeft),
                Key::Named(NamedKey::Shift),
                ElementState::Pressed,
                false,
            ),
            KeyTransition::Press {
                logical_key: Key::Named(NamedKey::Shift),
            }
        );
        assert_eq!(
            tracker.on_key_event(
                phys(KeyCode::Enter),
                Key::Named(NamedKey::Enter),
                ElementState::Pressed,
                false,
            ),
            KeyTransition::Press {
                logical_key: Key::Named(NamedKey::Enter),
            }
        );
        assert_eq!(tracker.pressed_count(), 2);

        // User switches window while holding Shift + Enter and releases them outside.
        let synthetic = tracker.reconcile_focus_lost();
        assert_eq!(synthetic.len(), 2);
        assert_eq!(tracker.pressed_count(), 0);
        assert!(tracker.modifiers().is_empty());

        // Stray releases or focus regain do not leave stuck keys or trigger Press.
        assert_eq!(
            tracker.on_key_event(
                phys(KeyCode::Enter),
                Key::Named(NamedKey::Enter),
                ElementState::Released,
                false,
            ),
            KeyTransition::SpuriousRelease
        );
        assert!(
            tracker
                .reconcile_focus_gained(ModifiersState::empty())
                .is_empty()
        );
    }

    #[test]
    fn distinguishes_legitimate_repeat_from_duplicate_press() {
        let mut tracker = KeyStateTracker::new();
        let down = phys(KeyCode::ArrowDown);

        assert_eq!(
            tracker.on_key_event(down, Key::Named(NamedKey::ArrowDown), ElementState::Pressed, false),
            KeyTransition::Press {
                logical_key: Key::Named(NamedKey::ArrowDown),
            }
        );
        assert_eq!(
            tracker.on_key_event(down, Key::Named(NamedKey::ArrowDown), ElementState::Pressed, true),
            KeyTransition::Repeat {
                logical_key: Key::Named(NamedKey::ArrowDown),
            }
        );
        assert_eq!(
            tracker.on_key_event(down, Key::Named(NamedKey::ArrowDown), ElementState::Pressed, false),
            KeyTransition::DuplicatePress
        );
        assert_eq!(
            tracker.on_key_event(down, Key::Named(NamedKey::ArrowDown), ElementState::Released, false),
            KeyTransition::Release {
                logical_key: Key::Named(NamedKey::ArrowDown),
            }
        );
    }

    #[test]
    fn interleaved_keys_and_ime_switch_release_original_logical_key() {
        let mut tracker = KeyStateTracker::new();
        let key_a = phys(KeyCode::KeyA);
        let key_b = phys(KeyCode::KeyB);

        // Press 'a' and 'b' interleaved.
        assert_eq!(
            tracker.on_key_event(key_a, Key::Character("a".into()), ElementState::Pressed, false),
            KeyTransition::Press {
                logical_key: Key::Character("a".into()),
            }
        );
        assert_eq!(
            tracker.on_key_event(key_b, Key::Character("b".into()), ElementState::Pressed, false),
            KeyTransition::Press {
                logical_key: Key::Character("b".into()),
            }
        );

        // IME switches before key-up so platform reports a different logical key for KeyA.
        assert_eq!(
            tracker.on_key_event(key_a, Key::Character("あ".into()), ElementState::Released, false),
            KeyTransition::Release {
                logical_key: Key::Character("a".into()),
            }
        );
        assert!(tracker.is_pressed(&key_b));
        assert!(!tracker.is_pressed(&key_a));

        // Device reconnect clears remaining held keys.
        let cleared = tracker.reconcile_device_reconnected();
        assert_eq!(cleared.len(), 1);
        assert_eq!(tracker.pressed_count(), 0);
    }
}
