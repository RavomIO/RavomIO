//! Deterministic pseudo-localization helpers and headless UI text checks.
//!
//! When enabled, [`PseudoL10n`] expands copy, swaps ASCII letters for accented
//! equivalents, and wraps strings in bracket markers while preserving format
//! placeholders (`{...}` and printf-style `%...` tokens). Disabling the switch
//! returns original strings verbatim.

use std::collections::BTreeSet;

/// Configuration for [`PseudoL10n`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PseudoL10nConfig {
    /// Whether pseudo-localization transformations are active.
    pub enabled: bool,
    /// Percentage by which non-placeholder text length is expanded.
    pub expansion_percent: u32,
    /// Replace ASCII letters with deterministic accented equivalents.
    pub accent_chars: bool,
    /// Wrap transformed strings with [`wrap_prefix`](Self::wrap_prefix) and [`wrap_suffix`](Self::wrap_suffix).
    pub brackets: bool,
    /// Leading marker when [`brackets`](Self::brackets) is `true`.
    pub wrap_prefix: &'static str,
    /// Trailing marker when [`brackets`](Self::brackets) is `true`.
    pub wrap_suffix: &'static str,
}

impl Default for PseudoL10nConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            expansion_percent: 35,
            accent_chars: true,
            brackets: true,
            wrap_prefix: "[",
            wrap_suffix: "]",
        }
    }
}

/// Pseudo-localization transformer for preview windows and headless checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PseudoL10n {
    config: PseudoL10nConfig,
}

impl PseudoL10n {
    /// Creates a new transformer with the given configuration.
    #[inline]
    pub const fn new(config: PseudoL10nConfig) -> Self {
        Self { config }
    }

    /// Creates a disabled transformer that leaves all text unchanged.
    #[inline]
    pub const fn disabled() -> Self {
        Self {
            config: PseudoL10nConfig {
                enabled: false,
                expansion_percent: 0,
                accent_chars: false,
                brackets: false,
                wrap_prefix: "",
                wrap_suffix: "",
            },
        }
    }

    /// Returns whether pseudo-localization is currently enabled.
    #[inline]
    pub const fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Toggles pseudo-localization on or off.
    #[inline]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.config.enabled = enabled;
    }

    /// Returns the active configuration.
    #[inline]
    pub const fn config(&self) -> &PseudoL10nConfig {
        &self.config
    }

    /// Transforms `input` deterministically when enabled, or returns it unchanged.
    pub fn transform(&self, input: &str) -> String {
        if !self.config.enabled || input.is_empty() {
            return input.to_string();
        }

        let mut body = String::with_capacity(input.len() + 8);
        let mut visible_len: usize = 0;
        let bytes = input.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            let b = bytes[i];
            // Preserve `{...}` placeholders (e.g. `{name}`, `{0}`, `{:.2}`).
            if b == b'{'
                && let Some(rel_end) = input[i..].find('}')
            {
                let end = i + rel_end + 1;
                body.push_str(&input[i..end]);
                i = end;
                continue;
            }
            // Preserve printf-style placeholders (e.g. `%s`, `%d`, `%02d`, `%.1f`, `%%`).
            if b == b'%'
                && let Some(end) = parse_printf_placeholder(bytes, i)
            {
                body.push_str(&input[i..end]);
                i = end;
                continue;
            }

            let ch = input[i..].chars().next().expect("valid utf-8 boundary");
            i += ch.len_utf8();

            if ch == '\n' || ch == '\r' {
                body.push(ch);
                continue;
            }

            visible_len += 1;
            if self.config.accent_chars {
                body.push(accent_char(ch));
            } else {
                body.push(ch);
            }
        }

        let extra = (visible_len * self.config.expansion_percent as usize) / 100;
        if extra > 0 {
            body.push(' ');
            for idx in 0..extra {
                const FILLER: &[char] = &['~', '·'];
                body.push(FILLER[idx % FILLER.len()]);
            }
        }

        if self.config.brackets {
            let mut out =
                String::with_capacity(self.config.wrap_prefix.len() + body.len() + self.config.wrap_suffix.len());
            out.push_str(self.config.wrap_prefix);
            out.push_str(&body);
            out.push_str(self.config.wrap_suffix);
            out
        } else {
            body
        }
    }

    /// Runs headless pseudo-localization checks across `entries`.
    pub fn inspect_texts(
        &self,
        entries: &[TextEntry<'_>],
        has_glyph: impl Fn(char) -> bool,
    ) -> Vec<PseudoIssue> {
        let mut issues = Vec::new();

        for entry in entries {
            let rendered = self.transform(entry.text);

            if !entry.from_catalog && is_likely_hardcoded(entry.text) {
                issues.push(PseudoIssue {
                    id: entry.id.to_string(),
                    kind: PseudoIssueKind::SuspectedHardcoded,
                    rendered: rendered.clone(),
                });
            }

            let mut missing_seen = BTreeSet::new();
            for ch in rendered.chars() {
                if ch == '\n' || ch == '\r' {
                    continue;
                }
                if !has_glyph(ch) && missing_seen.insert(ch) {
                    issues.push(PseudoIssue {
                        id: entry.id.to_string(),
                        kind: PseudoIssueKind::MissingGlyph { ch },
                        rendered: rendered.clone(),
                    });
                }
            }

            let max_width = entry.max_width_chars.max(1);
            let max_lines = entry.max_lines.max(1);
            let mut total_lines = 0usize;
            let mut max_line_len = 0usize;

            for raw_line in rendered.split('\n') {
                let len = raw_line.chars().count();
                if len > max_line_len {
                    max_line_len = len;
                }
                total_lines += len.max(1).div_ceil(max_width);
            }

            if total_lines > max_lines || max_line_len > max_width {
                issues.push(PseudoIssue {
                    id: entry.id.to_string(),
                    kind: PseudoIssueKind::LayoutOverflow {
                        lines: total_lines,
                        max_lines,
                        max_line_len,
                        max_width_chars: max_width,
                    },
                    rendered,
                });
            }
        }

        issues
    }
}

/// A UI text sample submitted to [`PseudoL10n::inspect_texts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextEntry<'a> {
    /// Stable identifier of the widget or text slot.
    pub id: &'a str,
    /// Original (untransformed) text content.
    pub text: &'a str,
    /// Whether this string was resolved from a translation catalog key.
    pub from_catalog: bool,
    /// Maximum characters per line allowed by the layout box.
    pub max_width_chars: usize,
    /// Maximum number of lines allowed by the layout box.
    pub max_lines: usize,
}

/// Category of issue reported by [`PseudoL10n::inspect_texts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PseudoIssueKind {
    /// Rendered text exceeds its configured line count or single-line width.
    LayoutOverflow {
        lines: usize,
        max_lines: usize,
        max_line_len: usize,
        max_width_chars: usize,
    },
    /// Rendered text contains a character not covered by the target font.
    MissingGlyph { ch: char },
    /// Text was not marked as coming from a translation catalog.
    SuspectedHardcoded,
}

/// A single diagnostic finding produced by [`PseudoL10n::inspect_texts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PseudoIssue {
    /// Identifier of the offending [`TextEntry`].
    pub id: String,
    /// Issue details.
    pub kind: PseudoIssueKind,
    /// Rendered string after pseudo-localization.
    pub rendered: String,
}

fn parse_printf_placeholder(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'%' {
        return Some(i + 1);
    }
    while i < bytes.len() && matches!(bytes[i], b'-' | b'+' | b' ' | b'#' | b'0') {
        i += 1;
    }
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < bytes.len() && matches!(bytes[i], b'd' | b'i' | b'u' | b'f' | b's' | b'x' | b'X' | b'c') {
        Some(i + 1)
    } else {
        None
    }
}

fn is_likely_hardcoded(text: &str) -> bool {
    text.chars().any(|c| c.is_alphabetic())
}

fn accent_char(ch: char) -> char {
    match ch {
        'a' => 'à',
        'b' => 'ƀ',
        'c' => 'ç',
        'd' => 'đ',
        'e' => 'é',
        'f' => 'ƒ',
        'g' => 'ĝ',
        'h' => 'ĥ',
        'i' => 'î',
        'j' => 'ĵ',
        'k' => 'ķ',
        'l' => 'ļ',
        'm' => 'ɱ',
        'n' => 'ñ',
        'o' => 'ö',
        'p' => 'þ',
        'q' => 'ǫ',
        'r' => 'ř',
        's' => 'š',
        't' => 'ţ',
        'u' => 'û',
        'v' => 'ṽ',
        'w' => 'ŵ',
        'x' => 'ẋ',
        'y' => 'ý',
        'z' => 'ž',
        'A' => 'À',
        'B' => 'Ɓ',
        'C' => 'Ç',
        'D' => 'Đ',
        'E' => 'É',
        'F' => 'Ƒ',
        'G' => 'Ĝ',
        'H' => 'Ĥ',
        'I' => 'Î',
        'J' => 'Ĵ',
        'K' => 'Ķ',
        'L' => 'Ļ',
        'M' => 'Ṁ',
        'N' => 'Ñ',
        'O' => 'Ö',
        'P' => 'Þ',
        'Q' => 'Ǫ',
        'R' => 'Ř',
        'S' => 'Š',
        'T' => 'Ţ',
        'U' => 'Û',
        'V' => 'Ṽ',
        'W' => 'Ŵ',
        'X' => 'Ẋ',
        'Y' => 'Ý',
        'Z' => 'Ž',
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_repeated_generation_and_placeholder_preservation() {
        let l10n = PseudoL10n::new(PseudoL10nConfig::default());
        let src = "Hello {name}, score %02d ({:.1})";
        let first = l10n.transform(src);
        let second = l10n.transform(src);
        assert_eq!(first, second);
        assert!(first.starts_with('['));
        assert!(first.ends_with(']'));
        assert!(first.contains("{name}"));
        assert!(first.contains("%02d"));
        assert!(first.contains("{:.1}"));
    }

    #[test]
    fn disabled_leaves_original_text_unchanged() {
        let mut l10n = PseudoL10n::new(PseudoL10nConfig::default());
        let src = "Confirm {count}";
        assert_ne!(l10n.transform(src), src);

        l10n.set_enabled(false);
        assert_eq!(l10n.transform(src), src);
        assert_eq!(PseudoL10n::disabled().transform(src), src);
    }

    #[test]
    fn inspect_reports_overflow_missing_glyph_and_hardcoded_text() {
        let l10n = PseudoL10n::new(PseudoL10nConfig {
            expansion_percent: 50,
            ..PseudoL10nConfig::default()
        });

        let entries = [
            TextEntry {
                id: "btn.ok",
                text: "Save",
                from_catalog: true,
                max_width_chars: 6,
                max_lines: 1,
            },
            TextEntry {
                id: "lbl.cjk",
                text: "第一行\n第二行",
                from_catalog: true,
                max_width_chars: 20,
                max_lines: 2,
            },
            TextEntry {
                id: "lbl.raw",
                text: "Hardcoded {id}",
                from_catalog: false,
                max_width_chars: 40,
                max_lines: 2,
            },
        ];

        // Simulate a font that only supports ASCII characters.
        let issues = l10n.inspect_texts(&entries, |ch| ch.is_ascii());

        assert!(issues.iter().any(|i| {
            i.id == "btn.ok" && matches!(i.kind, PseudoIssueKind::LayoutOverflow { .. })
        }));
        assert!(issues.iter().any(|i| {
            i.id == "lbl.cjk" && matches!(i.kind, PseudoIssueKind::MissingGlyph { ch: '第' })
        }));
        assert!(issues.iter().any(|i| {
            i.id == "lbl.raw" && matches!(i.kind, PseudoIssueKind::SuspectedHardcoded)
        }));
    }
}
