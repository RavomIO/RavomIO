//! Headless-injectable host IME session for the desktop simulator.
//!
//! Keeps host input-method composition state (preedit draft and cursor range)
//! separate from committed application text, and uses a monotonic session
//! generation so late commits after focus loss are rejected.

/// Input-method event injected into [`ImeSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImeEvent {
    /// Updates the composition preedit string and optional byte cursor range.
    Preedit {
        text: String,
        cursor: Option<(usize, usize)>,
    },
    /// Commits finalized text into the model and clears any active preedit.
    Commit(String),
    /// Cancels the active composition without changing committed text.
    Cancel,
}

/// Outcome of applying an [`ImeEvent`] to [`ImeSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImeTransition {
    /// Event was ignored (unfocused, stale session, or no-op).
    Ignored,
    /// Preedit draft or cursor changed while committed text remained unchanged.
    PreeditChanged,
    /// Finalized text was committed once and preedit was cleared.
    Committed { text: String },
    /// Active non-empty preedit was cleared without committing.
    Cancelled,
}

/// Host-side IME composition state separated from committed model text.
#[derive(Debug, Clone, Default)]
pub struct ImeSession {
    generation: u64,
    focused: bool,
    preedit: String,
    cursor: Option<(usize, usize)>,
    committed: String,
    commit_count: u64,
}

impl ImeSession {
    /// Creates an unfocused, empty IME session.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a new focused IME session and returns its generation ID.
    pub fn focus(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.focused = true;
        self.preedit.clear();
        self.cursor = None;
        self.generation
    }

    /// Ends the current session, clearing preedit and invalidating its generation ID.
    pub fn blur(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.focused = false;
        self.preedit.clear();
        self.cursor = None;
    }

    /// Keeps composition and committed text intact across window/panel resizes
    /// while ensuring the preedit cursor remains on valid UTF-8 char boundaries.
    pub fn on_resize(&mut self) {
        if let Some((start, end)) = self.cursor {
            self.cursor = Some(clamp_cursor(&self.preedit, start, end));
        }
    }

    /// Current session generation ID.
    #[inline]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether a widget currently holds IME focus.
    #[inline]
    pub const fn is_focused(&self) -> bool {
        self.focused
    }

    /// Current host preedit draft (never merged into [`committed`](Self::committed)).
    #[inline]
    pub fn preedit(&self) -> &str {
        &self.preedit
    }

    /// Clamped UTF-8 byte cursor range `(start, end)` inside [`preedit`](Self::preedit).
    #[inline]
    pub const fn cursor(&self) -> Option<(usize, usize)> {
        self.cursor
    }

    /// Committed business model text.
    #[inline]
    pub fn committed(&self) -> &str {
        &self.committed
    }

    /// Number of committed text changes produced so far.
    #[inline]
    pub const fn commit_count(&self) -> u64 {
        self.commit_count
    }

    /// Applies an [`ImeEvent`] tagged with `session_id`.
    ///
    /// Events for unfocused state or a stale `session_id` are ignored.
    pub fn apply(&mut self, session_id: u64, event: ImeEvent) -> ImeTransition {
        if !self.focused || session_id != self.generation {
            return ImeTransition::Ignored;
        }
        match event {
            ImeEvent::Preedit { text, cursor } => {
                if text.is_empty() {
                    let had_preedit = !self.preedit.is_empty() || self.cursor.is_some();
                    self.preedit.clear();
                    self.cursor = None;
                    if had_preedit {
                        ImeTransition::PreeditChanged
                    } else {
                        ImeTransition::Ignored
                    }
                } else {
                    self.cursor = cursor.map(|(s, e)| clamp_cursor(&text, s, e));
                    self.preedit = text;
                    ImeTransition::PreeditChanged
                }
            }
            ImeEvent::Commit(text) => {
                self.preedit.clear();
                self.cursor = None;
                if text.is_empty() {
                    return ImeTransition::Ignored;
                }
                self.committed.push_str(&text);
                self.commit_count += 1;
                ImeTransition::Committed { text }
            }
            ImeEvent::Cancel => {
                if self.preedit.is_empty() {
                    self.cursor = None;
                    return ImeTransition::Ignored;
                }
                self.preedit.clear();
                self.cursor = None;
                ImeTransition::Cancelled
            }
        }
    }
}

fn clamp_cursor(s: &str, start: usize, end: usize) -> (usize, usize) {
    let a = clamp_char_boundary(s, start);
    let b = clamp_char_boundary(s, end);
    (a.min(b), a.max(b))
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preedit_then_commit_updates_model_once() {
        let mut ime = ImeSession::new();
        let sid = ime.focus();

        let t1 = ime.apply(
            sid,
            ImeEvent::Preedit {
                text: String::from("nihao"),
                cursor: Some((5, 5)),
            },
        );
        assert_eq!(t1, ImeTransition::PreeditChanged);
        assert_eq!(ime.preedit(), "nihao");
        assert_eq!(ime.cursor(), Some((5, 5)));
        assert_eq!(ime.committed(), "");
        assert_eq!(ime.commit_count(), 0);

        let t2 = ime.apply(sid, ImeEvent::Commit(String::from("你好")));
        assert_eq!(
            t2,
            ImeTransition::Committed {
                text: String::from("你好")
            }
        );
        assert_eq!(ime.preedit(), "");
        assert_eq!(ime.cursor(), None);
        assert_eq!(ime.committed(), "你好");
        assert_eq!(ime.commit_count(), 1);
    }

    #[test]
    fn late_commit_after_blur_is_rejected() {
        let mut ime = ImeSession::new();
        let old_sid = ime.focus();
        ime.apply(
            old_sid,
            ImeEvent::Preedit {
                text: String::from("nihao"),
                cursor: Some((5, 5)),
            },
        );

        ime.blur();
        assert!(!ime.is_focused());
        assert_eq!(ime.preedit(), "");
        assert_eq!(ime.committed(), "");

        // Clicking another widget starts a new session; old late commit is ignored.
        let new_sid = ime.focus();
        assert_ne!(old_sid, new_sid);
        assert_eq!(
            ime.apply(old_sid, ImeEvent::Commit(String::from("你好"))),
            ImeTransition::Ignored
        );
        assert_eq!(ime.committed(), "");
        assert_eq!(ime.commit_count(), 0);
    }

    #[test]
    fn empty_cancel_and_resize_do_not_duplicate_or_misalign_cursor() {
        let mut ime = ImeSession::new();
        let sid = ime.focus();

        // Empty preedit cancel is a safe no-op.
        assert_eq!(ime.apply(sid, ImeEvent::Cancel), ImeTransition::Ignored);
        assert_eq!(ime.committed(), "");
        assert_eq!(ime.commit_count(), 0);

        // Multi-byte preedit with mid-character/out-of-bounds cursor is clamped safely.
        ime.apply(
            sid,
            ImeEvent::Preedit {
                text: String::from("你好"),
                cursor: Some((1, 99)),
            },
        );
        assert_eq!(ime.cursor(), Some((0, 6)));

        ime.on_resize();
        assert_eq!(ime.preedit(), "你好");
        assert_eq!(ime.cursor(), Some((0, 6)));
        assert_eq!(ime.committed(), "");

        assert_eq!(ime.apply(sid, ImeEvent::Cancel), ImeTransition::Cancelled);
        assert_eq!(ime.preedit(), "");
        assert_eq!(ime.cursor(), None);
        assert_eq!(ime.committed(), "");
        assert_eq!(ime.commit_count(), 0);
    }
}
