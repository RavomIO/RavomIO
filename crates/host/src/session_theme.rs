//! Preview session appearance sync with per-window interaction isolation.
//!
//! Multiple preview windows belonging to the same explicit sync group (for example,
//! different board dimensions of the same project) can share selected appearance
//! preferences (`theme`, `locale`, `font_scale`, `zoom`) while keeping local overrides
//! and completely isolated interaction state (cursor, scroll offset, focus, pending text).

use std::collections::HashMap;

/// Identifier of an individual preview window session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

/// Shared appearance preferences for a preview sync group.
#[derive(Debug, Clone, PartialEq)]
pub struct AppearancePrefs {
    pub theme: String,
    pub locale: String,
    pub font_scale: f32,
    pub zoom: u32,
}

impl Default for AppearancePrefs {
    fn default() -> Self {
        Self {
            theme: "dark".to_string(),
            locale: "en-US".to_string(),
            font_scale: 1.0,
            zoom: 1,
        }
    }
}

/// Partial appearance update or per-session override.
///
/// Only `Some(...)` fields are broadcast or applied, leaving unspecified fields untouched.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppearanceOverride {
    pub theme: Option<String>,
    pub locale: Option<String>,
    pub font_scale: Option<f32>,
    pub zoom: Option<u32>,
}

impl AppearanceOverride {
    /// Applies every `Some(...)` field in `self` onto `target`.
    pub fn apply_to(&self, target: &mut AppearancePrefs) {
        if let Some(ref theme) = self.theme {
            target.theme = theme.clone();
        }
        if let Some(ref locale) = self.locale {
            target.locale = locale.clone();
        }
        if let Some(font_scale) = self.font_scale {
            target.font_scale = font_scale;
        }
        if let Some(zoom) = self.zoom {
            target.zoom = zoom;
        }
    }

    /// Merges every `Some(...)` field in `other` into `self`.
    pub fn merge(&mut self, other: &AppearanceOverride) {
        if other.theme.is_some() {
            self.theme = other.theme.clone();
        }
        if other.locale.is_some() {
            self.locale = other.locale.clone();
        }
        if other.font_scale.is_some() {
            self.font_scale = other.font_scale;
        }
        if other.zoom.is_some() {
            self.zoom = other.zoom;
        }
    }
}

/// Field selection mask for clearing per-session overrides back to group defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AppearanceFieldMask {
    pub theme: bool,
    pub locale: bool,
    pub font_scale: bool,
    pub zoom: bool,
}

impl AppearanceFieldMask {
    pub const ALL: Self = Self {
        theme: true,
        locale: true,
        font_scale: true,
        zoom: true,
    };

    pub const THEME: Self = Self {
        theme: true,
        locale: false,
        font_scale: false,
        zoom: false,
    };
}

/// Per-window interaction state that is strictly isolated and never broadcast.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InteractionState {
    pub cursor: Option<(i32, i32)>,
    pub scroll_offset: (i32, i32),
    pub focused: bool,
    pub pending_text: String,
}

/// A single preview window session.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewSession {
    pub id: SessionId,
    pub group_id: String,
    pub board: String,
    pub overrides: AppearanceOverride,
    pub interaction: InteractionState,
}

/// Registry coordinating explicit preview sync groups and isolated window sessions.
#[derive(Debug, Default)]
pub struct PreviewSessionRegistry {
    next_id: u64,
    groups: HashMap<String, AppearancePrefs>,
    sessions: HashMap<SessionId, PreviewSession>,
}

impl PreviewSessionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces the base appearance preferences for an explicit sync group.
    pub fn create_group(&mut self, group_id: impl Into<String>, defaults: AppearancePrefs) {
        self.groups.insert(group_id.into(), defaults);
    }

    /// Opens a new preview window session attached to `group_id` for `board`.
    pub fn open_session(
        &mut self,
        group_id: impl Into<String>,
        board: impl Into<String>,
    ) -> SessionId {
        let group_id = group_id.into();
        self.groups.entry(group_id.clone()).or_default();
        self.next_id += 1;
        let id = SessionId(self.next_id);
        self.sessions.insert(
            id,
            PreviewSession {
                id,
                group_id,
                board: board.into(),
                overrides: AppearanceOverride::default(),
                interaction: InteractionState::default(),
            },
        );
        id
    }

    /// Closes a session window without affecting remaining sessions in the same or other groups.
    pub fn close_session(&mut self, id: SessionId) -> bool {
        self.sessions.remove(&id).is_some()
    }

    /// Broadcasts only the selected (`Some(...)`) appearance fields to a single sync group.
    ///
    /// Returns the IDs of sessions in `group_id` whose effective appearance changed.
    pub fn update_group_appearance(
        &mut self,
        group_id: &str,
        update: &AppearanceOverride,
    ) -> Vec<SessionId> {
        let Some(group_prefs) = self.groups.get_mut(group_id) else {
            return Vec::new();
        };

        let mut before = HashMap::new();
        for (id, session) in &self.sessions {
            if session.group_id == group_id {
                let mut eff = group_prefs.clone();
                session.overrides.apply_to(&mut eff);
                before.insert(*id, eff);
            }
        }

        update.apply_to(group_prefs);

        let mut changed = Vec::new();
        for (id, prev) in before {
            if let Some(session) = self.sessions.get(&id) {
                let mut after = group_prefs.clone();
                session.overrides.apply_to(&mut after);
                if after != prev {
                    changed.push(id);
                }
            }
        }
        changed.sort_by_key(|id| id.0);
        changed
    }

    /// Merges local appearance overrides onto a single session.
    pub fn set_session_override(&mut self, id: SessionId, local_override: &AppearanceOverride) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.overrides.merge(local_override);
        }
    }

    /// Clears selected local overrides on a session so those fields fall back to the group default.
    pub fn clear_session_override(&mut self, id: SessionId, mask: AppearanceFieldMask) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        if mask.theme {
            session.overrides.theme = None;
        }
        if mask.locale {
            session.overrides.locale = None;
        }
        if mask.font_scale {
            session.overrides.font_scale = None;
        }
        if mask.zoom {
            session.overrides.zoom = None;
        }
    }

    /// Computes the effective appearance for `id` (group base + local overrides).
    pub fn effective_appearance(&self, id: SessionId) -> Option<AppearancePrefs> {
        let session = self.sessions.get(&id)?;
        let mut eff = self.groups.get(&session.group_id)?.clone();
        session.overrides.apply_to(&mut eff);
        Some(eff)
    }

    pub fn session(&self, id: SessionId) -> Option<&PreviewSession> {
        self.sessions.get(&id)
    }

    pub fn session_mut(&mut self, id: SessionId) -> Option<&mut PreviewSession> {
        self.sessions.get_mut(&id)
    }

    pub fn group_sessions(&self, group_id: &str) -> Vec<SessionId> {
        let mut ids: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|s| s.group_id == group_id)
            .map(|s| s.id)
            .collect();
        ids.sort_by_key(|id| id.0);
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_theme_broadcast_only_affects_same_group() {
        let mut reg = PreviewSessionRegistry::new();
        reg.create_group("project-a", AppearancePrefs::default());
        reg.create_group(
            "project-b",
            AppearancePrefs {
                theme: "high-contrast".to_string(),
                locale: "zh-CN".to_string(),
                font_scale: 1.25,
                zoom: 2,
            },
        );

        let a_oled = reg.open_session("project-a", "stm32c532-oled");
        let a_tft = reg.open_session("project-a", "st7789-tft");
        let b_other = reg.open_session("project-b", "qemu-rv32");

        let changed = reg.update_group_appearance(
            "project-a",
            &AppearanceOverride {
                theme: Some("light".to_string()),
                ..Default::default()
            },
        );

        assert_eq!(changed, vec![a_oled, a_tft]);
        assert_eq!(reg.effective_appearance(a_oled).unwrap().theme, "light");
        assert_eq!(reg.effective_appearance(a_tft).unwrap().theme, "light");
        // Other fields remain unchanged
        assert_eq!(reg.effective_appearance(a_oled).unwrap().locale, "en-US");
        // Different project group is completely unaffected
        let b_eff = reg.effective_appearance(b_other).unwrap();
        assert_eq!(b_eff.theme, "high-contrast");
        assert_eq!(b_eff.locale, "zh-CN");
        assert_eq!(b_eff.zoom, 2);
    }

    #[test]
    fn local_override_blocks_broadcast_and_can_be_restored() {
        let mut reg = PreviewSessionRegistry::new();
        let a_oled = reg.open_session("project-a", "stm32c532-oled");
        let a_tft = reg.open_session("project-a", "st7789-tft");

        reg.set_session_override(
            a_tft,
            &AppearanceOverride {
                theme: Some("solarized".to_string()),
                ..Default::default()
            },
        );

        let changed = reg.update_group_appearance(
            "project-a",
            &AppearanceOverride {
                theme: Some("light".to_string()),
                ..Default::default()
            },
        );

        assert_eq!(changed, vec![a_oled]);
        assert_eq!(reg.effective_appearance(a_oled).unwrap().theme, "light");
        assert_eq!(reg.effective_appearance(a_tft).unwrap().theme, "solarized");

        // Restore local override back to current group theme
        reg.clear_session_override(a_tft, AppearanceFieldMask::THEME);
        assert_eq!(reg.effective_appearance(a_tft).unwrap().theme, "light");
    }

    #[test]
    fn interaction_state_is_isolated_and_closing_window_keeps_others_operable() {
        let mut reg = PreviewSessionRegistry::new();
        let a_oled = reg.open_session("project-a", "stm32c532-oled");
        let a_tft = reg.open_session("project-a", "st7789-tft");

        {
            let s = reg.session_mut(a_oled).unwrap();
            s.interaction.cursor = Some((12, 34));
            s.interaction.scroll_offset = (0, 120);
            s.interaction.focused = true;
            s.interaction.pending_text = "draft".to_string();
        }

        // Theme broadcast must not touch interaction state
        reg.update_group_appearance(
            "project-a",
            &AppearanceOverride {
                theme: Some("light".to_string()),
                zoom: Some(3),
                ..Default::default()
            },
        );

        assert_eq!(
            reg.session(a_oled).unwrap().interaction.pending_text,
            "draft"
        );
        assert_eq!(
            reg.session(a_tft).unwrap().interaction,
            InteractionState::default()
        );

        // Closing one window leaves the sibling session operable
        assert!(reg.close_session(a_oled));
        assert!(reg.session(a_oled).is_none());
        assert_eq!(reg.group_sessions("project-a"), vec![a_tft]);

        let s_tft = reg.session_mut(a_tft).unwrap();
        s_tft.interaction.pending_text = "still working".to_string();
        assert_eq!(reg.effective_appearance(a_tft).unwrap().zoom, 3);
        assert_eq!(
            reg.session(a_tft).unwrap().interaction.pending_text,
            "still working"
        );
    }
}
