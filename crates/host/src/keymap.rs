//! Layout-independent, scoped action mapping for `ravomio-host` preview and simulator windows.
//!
//! Separates physical shortcut dispatch from committed text input so that:
//! - Non-Latin keyboard layouts still trigger letter shortcuts via physical [`KeyCode`].
//! - Dead-key combinations and IME preedit take priority over window shortcuts.
//! - A single keyboard event resolves to **either** a window action **or** text input, never both.

use std::collections::HashMap;

use winit::event::KeyEvent;
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};

/// Active input scope for shortcut resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShortcutScope {
    /// Applies as a fallback when no narrower scope matches.
    Global,
    /// Interactive simulator window (`mio sim`).
    Sim,
    /// Live preview window (`mio preview`).
    Preview,
    /// Focused text input field: committed characters win over bare shortcuts.
    TextInput,
}

/// Window or simulator action produced by a shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostAction {
    Quit,
    FocusNext,
    FocusPrev,
    Adjust(i32),
    Confirm,
    ToggleDirtyOverlay,
    Custom(char),
}

/// Modifier key state associated with a keyboard event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

impl Modifiers {
    pub const fn none() -> Self {
        Self {
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
        }
    }

    pub const fn has_command(&self) -> bool {
        self.ctrl || self.alt || self.meta
    }
}

/// Layout-independent physical key binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PhysicalShortcut {
    pub code: KeyCode,
    pub modifiers: Modifiers,
}

impl PhysicalShortcut {
    pub const fn key(code: KeyCode) -> Self {
        Self {
            code,
            modifiers: Modifiers::none(),
        }
    }

    pub const fn with_modifiers(code: KeyCode, modifiers: Modifiers) -> Self {
        Self { code, modifiers }
    }
}

/// Simplified logical key classification for event dispatch and unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogicalKeyKind {
    Named(NamedKey),
    Character(String),
    Dead(Option<char>),
    Unidentified,
}

/// Single normalized keyboard event fed into [`ActionMap::dispatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardInputSample {
    pub physical_code: Option<KeyCode>,
    pub logical_key: LogicalKeyKind,
    pub committed_text: Option<String>,
    pub modifiers: Modifiers,
    pub is_preedit: bool,
    pub scope: ShortcutScope,
}

impl KeyboardInputSample {
    /// Builds a sample from a `winit` [`KeyEvent`].
    pub fn from_winit(
        event: &KeyEvent,
        modifiers: Modifiers,
        is_preedit: bool,
        scope: ShortcutScope,
    ) -> Self {
        let physical_code = match event.physical_key {
            PhysicalKey::Code(code) => Some(code),
            PhysicalKey::Unidentified(_) => None,
        };
        let logical_key = match &event.logical_key {
            Key::Named(n) => LogicalKeyKind::Named(*n),
            Key::Character(s) => LogicalKeyKind::Character(s.to_string()),
            Key::Dead(ch) => LogicalKeyKind::Dead(*ch),
            Key::Unidentified(_) => LogicalKeyKind::Unidentified,
        };
        let committed_text = event.text.as_ref().map(|s| s.to_string());
        Self {
            physical_code,
            logical_key,
            committed_text,
            modifiers,
            is_preedit,
            scope,
        }
    }
}

/// Mutually exclusive result of dispatching a single keyboard event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyDispatchOutcome {
    /// Trigger a host/window action (no text emitted).
    Action(HostAction),
    /// Deliver committed text to the active text target (no action triggered).
    Text(String),
    /// Consumed by IME preedit or dead-key composition.
    ConsumedByIme,
    /// Neither a shortcut nor committed text matched.
    Unmapped,
}

/// Error returned when a remapping collides with an existing binding in the same scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingConflict {
    pub scope: ShortcutScope,
    pub shortcut: PhysicalShortcut,
    pub existing: HostAction,
    pub requested: HostAction,
}

/// Scoped physical-shortcut table for preview and simulator windows.
#[derive(Debug, Clone, Default)]
pub struct ActionMap {
    bindings: HashMap<(ShortcutScope, PhysicalShortcut), HostAction>,
}

impl ActionMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates the default bindings shared by `preview` and `sim`.
    pub fn default_host() -> Self {
        let mut map = Self::new();
        let _ = map.bind(
            ShortcutScope::Global,
            PhysicalShortcut::key(KeyCode::Escape),
            HostAction::Quit,
        );
        for scope in [ShortcutScope::Sim, ShortcutScope::Preview] {
            let _ = map.bind(scope, PhysicalShortcut::key(KeyCode::Tab), HostAction::FocusNext);
            let _ = map.bind(
                scope,
                PhysicalShortcut::key(KeyCode::ArrowDown),
                HostAction::FocusNext,
            );
            let _ = map.bind(
                scope,
                PhysicalShortcut::key(KeyCode::ArrowUp),
                HostAction::FocusPrev,
            );
            let _ = map.bind(
                scope,
                PhysicalShortcut::key(KeyCode::ArrowLeft),
                HostAction::Adjust(-4),
            );
            let _ = map.bind(
                scope,
                PhysicalShortcut::key(KeyCode::ArrowRight),
                HostAction::Adjust(4),
            );
            let _ = map.bind(
                scope,
                PhysicalShortcut::key(KeyCode::Enter),
                HostAction::Confirm,
            );
            let _ = map.bind(
                scope,
                PhysicalShortcut::key(KeyCode::Space),
                HostAction::Confirm,
            );
            let _ = map.bind(
                scope,
                PhysicalShortcut::key(KeyCode::KeyD),
                HostAction::ToggleDirtyOverlay,
            );
        }
        map
    }

    /// Binds a physical shortcut within `scope`, returning an error on conflict.
    pub fn bind(
        &mut self,
        scope: ShortcutScope,
        shortcut: PhysicalShortcut,
        action: HostAction,
    ) -> Result<(), BindingConflict> {
        let key = (scope, shortcut);
        if let Some(&existing) = self.bindings.get(&key)
            && existing != action
        {
            return Err(BindingConflict {
                scope,
                shortcut,
                existing,
                requested: action,
            });
        }
        self.bindings.insert(key, action);
        Ok(())
    }

    /// Replaces an existing binding in `scope`, returning the previous action if any.
    pub fn rebind(
        &mut self,
        scope: ShortcutScope,
        shortcut: PhysicalShortcut,
        action: HostAction,
    ) -> Option<HostAction> {
        self.bindings.insert((scope, shortcut), action)
    }

    fn lookup(&self, scope: ShortcutScope, shortcut: &PhysicalShortcut) -> Option<HostAction> {
        self.bindings
            .get(&(scope, *shortcut))
            .copied()
            .or_else(|| self.bindings.get(&(ShortcutScope::Global, *shortcut)).copied())
    }

    /// Dispatches a single keyboard event into either an action, committed text, or IME consumption.
    pub fn dispatch(&self, input: &KeyboardInputSample) -> KeyDispatchOutcome {
        // 1. IME preedit and dead-key composition always win over shortcuts and text emission.
        if input.is_preedit || matches!(input.logical_key, LogicalKeyKind::Dead(_)) {
            return KeyDispatchOutcome::ConsumedByIme;
        }

        // 2. Inside a text input field, bare/unmodified keys belong to text editing.
        // Only Escape or modified command shortcuts may trigger window actions.
        if input.scope == ShortcutScope::TextInput {
            if let Some(code) = input.physical_code {
                let shortcut = PhysicalShortcut::with_modifiers(code, input.modifiers);
                if (code == KeyCode::Escape || input.modifiers.has_command())
                    && let Some(action) = self.lookup(input.scope, &shortcut)
                {
                    return KeyDispatchOutcome::Action(action);
                }
            }
            if let Some(text) = input.committed_text.as_ref().filter(|t| !t.is_empty()) {
                return KeyDispatchOutcome::Text(text.clone());
            }
            return KeyDispatchOutcome::Unmapped;
        }

        // 3. In preview / sim / global scopes, match physical shortcuts first so non-Latin
        // layouts trigger the exact same action as QWERTY.
        if let Some(code) = input.physical_code {
            let shortcut = PhysicalShortcut::with_modifiers(code, input.modifiers);
            if let Some(action) = self.lookup(input.scope, &shortcut) {
                return KeyDispatchOutcome::Action(action);
            }
        }

        // 4. Fallback to committed text when no physical shortcut matched.
        if let Some(text) = input.committed_text.as_ref().filter(|t| !t.is_empty()) {
            return KeyDispatchOutcome::Text(text.clone());
        }

        KeyDispatchOutcome::Unmapped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_latin_and_latin_layouts_trigger_same_physical_shortcut() {
        let map = ActionMap::default_host();

        // US QWERTY: physical KeyD produces "d"
        let qwerty = KeyboardInputSample {
            physical_code: Some(KeyCode::KeyD),
            logical_key: LogicalKeyKind::Character("d".into()),
            committed_text: Some("d".into()),
            modifiers: Modifiers::none(),
            is_preedit: false,
            scope: ShortcutScope::Preview,
        };
        // Russian layout: same physical KeyD produces "в"
        let cyrillic = KeyboardInputSample {
            physical_code: Some(KeyCode::KeyD),
            logical_key: LogicalKeyKind::Character("в".into()),
            committed_text: Some("в".into()),
            modifiers: Modifiers::none(),
            is_preedit: false,
            scope: ShortcutScope::Preview,
        };

        assert_eq!(
            map.dispatch(&qwerty),
            KeyDispatchOutcome::Action(HostAction::ToggleDirtyOverlay)
        );
        assert_eq!(
            map.dispatch(&cyrillic),
            KeyDispatchOutcome::Action(HostAction::ToggleDirtyOverlay)
        );
    }

    #[test]
    fn dead_key_then_space_in_text_input_preserves_text_semantics() {
        let map = ActionMap::default_host();

        let dead_key = KeyboardInputSample {
            physical_code: Some(KeyCode::BracketLeft),
            logical_key: LogicalKeyKind::Dead(Some('^')),
            committed_text: None,
            modifiers: Modifiers::none(),
            is_preedit: false,
            scope: ShortcutScope::TextInput,
        };
        assert_eq!(map.dispatch(&dead_key), KeyDispatchOutcome::ConsumedByIme);

        // Dead key followed by Space commits "^" (or " ") and must NOT trigger Confirm.
        let space_commit = KeyboardInputSample {
            physical_code: Some(KeyCode::Space),
            logical_key: LogicalKeyKind::Named(NamedKey::Space),
            committed_text: Some("^".into()),
            modifiers: Modifiers::none(),
            is_preedit: false,
            scope: ShortcutScope::TextInput,
        };
        assert_eq!(
            map.dispatch(&space_commit),
            KeyDispatchOutcome::Text("^".into())
        );
    }

    #[test]
    fn preedit_blocks_shortcuts_even_in_sim_scope() {
        let map = ActionMap::default_host();
        let preedit_event = KeyboardInputSample {
            physical_code: Some(KeyCode::KeyD),
            logical_key: LogicalKeyKind::Character("d".into()),
            committed_text: Some("d".into()),
            modifiers: Modifiers::none(),
            is_preedit: true,
            scope: ShortcutScope::Sim,
        };
        assert_eq!(
            map.dispatch(&preedit_event),
            KeyDispatchOutcome::ConsumedByIme
        );
    }

    #[test]
    fn text_input_does_not_trigger_bare_letter_shortcut() {
        let map = ActionMap::default_host();
        let typing_d = KeyboardInputSample {
            physical_code: Some(KeyCode::KeyD),
            logical_key: LogicalKeyKind::Character("d".into()),
            committed_text: Some("d".into()),
            modifiers: Modifiers::none(),
            is_preedit: false,
            scope: ShortcutScope::TextInput,
        };
        assert_eq!(map.dispatch(&typing_d), KeyDispatchOutcome::Text("d".into()));

        // Escape still exits even inside TextInput.
        let esc = KeyboardInputSample {
            physical_code: Some(KeyCode::Escape),
            logical_key: LogicalKeyKind::Named(NamedKey::Escape),
            committed_text: None,
            modifiers: Modifiers::none(),
            is_preedit: false,
            scope: ShortcutScope::TextInput,
        };
        assert_eq!(map.dispatch(&esc), KeyDispatchOutcome::Action(HostAction::Quit));
    }

    #[test]
    fn bind_detects_remapping_conflict() {
        let mut map = ActionMap::default_host();
        let conflict = map.bind(
            ShortcutScope::Sim,
            PhysicalShortcut::key(KeyCode::KeyD),
            HostAction::Confirm,
        );
        assert_eq!(
            conflict,
            Err(BindingConflict {
                scope: ShortcutScope::Sim,
                shortcut: PhysicalShortcut::key(KeyCode::KeyD),
                existing: HostAction::ToggleDirtyOverlay,
                requested: HostAction::Confirm,
            })
        );
    }

    #[test]
    fn single_event_never_triggers_both_text_and_action() {
        let map = ActionMap::default_host();
        let sample = KeyboardInputSample {
            physical_code: Some(KeyCode::KeyD),
            logical_key: LogicalKeyKind::Character("d".into()),
            committed_text: Some("d".into()),
            modifiers: Modifiers::none(),
            is_preedit: false,
            scope: ShortcutScope::Sim,
        };
        match map.dispatch(&sample) {
            KeyDispatchOutcome::Action(action) => {
                assert_eq!(action, HostAction::ToggleDirtyOverlay);
            }
            other => panic!("expected exclusive Action outcome, got {other:?}"),
        }
    }
}
