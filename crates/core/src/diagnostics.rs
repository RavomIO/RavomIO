use std::ops::Range;

const TOP_LEVEL_KEYS: &[&str] = &["board", "monitor_baud", "render"];
const RENDER_KEYS: &[&str] = &[
    "tier",
    "sram_budget_bytes",
    "psram_bytes",
    "hw_2d",
    "async_dma",
    "strip_buffer_bytes",
];

/// Deprecated/legacy key mappings for migration guidance.
const LEGACY_TOP_LEVEL_KEYS: &[(&str, &str)] = &[
    ("baud", "monitor_baud"),
    ("baud_rate", "monitor_baud"),
    ("target_board", "board"),
];

const LEGACY_RENDER_KEYS: &[(&str, &str)] = &[
    ("sram_bytes", "sram_budget_bytes"),
    ("strip_bytes", "strip_buffer_bytes"),
    ("dma", "async_dma"),
    ("hw2d", "hw_2d"),
];

/// Formats a byte offset in `text` as 1-based `(line, col)`.
pub(crate) fn byte_offset_to_line_col(text: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(text.len());
    let mut line = 1;
    let mut col = 1;
    for (idx, ch) in text.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Finds the 1-based `(line, col)` of a key assignment inside the given TOML section.
/// Pass `section = None` for top-level keys, or `Some("render")` for `[render]`.
pub(crate) fn find_key_line_col(text: &str, section: Option<&str>, key: &str) -> Option<(usize, usize)> {
    let mut current_section: Option<&str> = None;
    for (idx, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('[')
            && let Some(end) = rest.find(']')
        {
            current_section = Some(rest[..end].trim());
            continue;
        }
        if current_section == section
            && let Some(lhs) = trimmed.split('=').next()
            && lhs.trim() == key
        {
            let col = raw_line.find(key).map(|c| c + 1).unwrap_or(1);
            return Some((idx + 1, col));
        }
    }
    None
}

fn format_loc(source: &str, line: usize, col: usize) -> String {
    format!("{source}:{line}:{col}")
}

fn line_text(text: &str, line: usize) -> Option<&str> {
    line.checked_sub(1).and_then(|i| text.lines().nth(i))
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0; b_chars.len() + 1];

    for (i, ca) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

fn suggest_key<'a>(unknown: &str, known: &'a [&'a str]) -> Option<&'a str> {
    let max_dist = if unknown.len() <= 5 { 2 } else { 3 };
    known
        .iter()
        .copied()
        .map(|cand| (levenshtein(unknown, cand), cand))
        .filter(|(dist, _)| *dist > 0 && *dist <= max_dist)
        .min_by_key(|(dist, _)| *dist)
        .map(|(_, cand)| cand)
}

fn extract_unknown_field(msg: &str) -> Option<&str> {
    let rest = msg.strip_prefix("unknown field `")?;
    let end = rest.find('`')?;
    Some(&rest[..end])
}

/// Formats a TOML parse/deserialize error with source location and actionable hints.
pub(crate) fn format_parse_error(text: &str, source: &str, err: &toml::de::Error) -> String {
    let msg = err.message();
    let span: Option<Range<usize>> = err.span();

    let (loc, snippet) = if let Some(range) = span {
        let (line, col) = byte_offset_to_line_col(text, range.start);
        let code = line_text(text, line)
            .map(|l| format!("\n  {line} | {l}"))
            .unwrap_or_default();
        (format_loc(source, line, col), code)
    } else {
        (source.to_string(), String::new())
    };

    if let Some(unknown) = extract_unknown_field(msg) {
        let in_render = msg.contains("sram_budget_bytes")
            || msg.contains("strip_buffer_bytes")
            || msg.contains("hw_2d")
            || msg.contains("async_dma");
        let (known, legacy) = if in_render {
            (RENDER_KEYS, LEGACY_RENDER_KEYS)
        } else {
            (TOP_LEVEL_KEYS, LEGACY_TOP_LEVEL_KEYS)
        };

        if let Some((_, replacement)) = legacy.iter().find(|(old, _)| *old == unknown) {
            return format!(
                "{loc}: 检测到可迁移旧字段 `{unknown}`{snippet}\n  提示: 请将 `{unknown}` 迁移为 `{replacement}`"
            );
        }

        if let Some(suggestion) = suggest_key(unknown, known) {
            return format!(
                "{loc}: 未知字段 `{unknown}`{snippet}\n  提示: 你是否想写 `{suggestion}`？"
            );
        }

        return format!(
            "{loc}: 未知字段 `{unknown}`{snippet}\n  提示: 支持的字段为 {}",
            known.join(", ")
        );
    }

    if msg.contains("duplicate key") {
        return format!("{loc}: 重复键 ({msg}){snippet}\n  提示: 请删除重复的字段定义");
    }

    if msg.contains("invalid type") {
        return format!("{loc}: 字段类型错误 ({msg}){snippet}\n  提示: 请检查字段值类型是否符合 mio.toml 规范");
    }

    format!("{loc}: 配置解析失败 ({msg}){snippet}")
}

/// Formats a validation error with the source location of the primary field and any conflicting field.
pub(crate) fn format_validation_error(
    text: &str,
    source: &str,
    section: Option<&str>,
    field: &str,
    conflict: Option<(&str, &str)>,
    message: String,
    hint: &str,
) -> String {
    let loc = find_key_line_col(text, section, field)
        .map(|(l, c)| format_loc(source, l, c))
        .unwrap_or_else(|| source.to_string());

    let conflict_line = conflict
        .and_then(|(c_sec, c_key)| {
            let sec = if c_sec.is_empty() { None } else { Some(c_sec) };
            find_key_line_col(text, sec, c_key).map(|(l, c)| {
                format!(
                    "\n  冲突来源: {} (`{c_key}`)",
                    format_loc(source, l, c)
                )
            })
        })
        .unwrap_or_default();

    format!("{loc}: {message}{conflict_line}\n  提示: {hint}")
}
