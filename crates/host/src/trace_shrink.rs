//! Automatic input-trace shrinking for reproducible host simulator failures.
//!
//! Groups paired press/release events (keyboard and touch) so deletion never
//! leaves dangling down/up events, preserves original relative timestamps and
//! same-tick ordering, and diagnoses non-deterministic failure predicates.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

/// Input event kind supported by the trace shrinker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceEventKind {
    KeyDown(String),
    KeyUp(String),
    TouchDown { id: u32, x: i32, y: i32 },
    TouchMove { id: u32, x: i32, y: i32 },
    TouchUp { id: u32, x: i32, y: i32 },
    Gesture(String),
    VoiceIntent(String),
    Custom(String),
}

/// A single timestamped input event in a replay trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEvent {
    /// Relative time in milliseconds from trace start.
    pub time_ms: u64,
    /// Same-tick ordering sequence number.
    pub seq: u32,
    /// Logical source identifier (e.g. `"keyboard"`, `"touch"`, `"voice"`).
    pub source: String,
    /// Event payload.
    pub kind: TraceEventKind,
}

/// Error returned when a trace cannot be deterministically shrunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShrinkError {
    /// The predicate did not fail on the original trace.
    DoesNotFail,
    /// Repeated executions on the original trace produced different outcomes.
    NonDeterministic {
        first: Option<String>,
        second: Option<String>,
    },
    /// I/O error while reading or writing trace files.
    Io(String),
}

impl fmt::Display for ShrinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DoesNotFail => write!(f, "original trace does not reproduce any failure"),
            Self::NonDeterministic { first, second } => write!(
                f,
                "non-deterministic failure predicate: first={first:?}, second={second:?}"
            ),
            Self::Io(msg) => write!(f, "trace I/O error: {msg}"),
        }
    }
}

impl std::error::Error for ShrinkError {}

impl From<io::Error> for ShrinkError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Summary of a completed trace shrinking run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShrinkResult {
    /// Minimized event sequence (in original relative time order).
    pub events: Vec<TraceEvent>,
    /// Number of events in the original trace.
    pub original_len: usize,
    /// Number of events remaining after shrinking.
    pub shrunk_len: usize,
    /// Number of event groups removed.
    pub groups_removed: usize,
    /// Failure signature reproduced by both original and shrunk traces.
    pub failure_signature: String,
    /// Total number of predicate evaluations performed.
    pub checks: usize,
}

/// Builds atomic event groups that keep key and touch press/release pairs together.
fn build_groups(events: &[TraceEvent]) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..events.len()).collect();

    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }

    fn union(parent: &mut [usize], a: usize, b: usize) {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb {
            parent[rb] = ra;
        }
    }

    let mut open_keys: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut open_touches: HashMap<u32, Vec<usize>> = HashMap::new();

    for (idx, event) in events.iter().enumerate() {
        match &event.kind {
            TraceEventKind::KeyDown(code) => {
                open_keys.entry(code.as_str()).or_default().push(idx);
            }
            TraceEventKind::KeyUp(code) => {
                if let Some(stack) = open_keys.get_mut(code.as_str())
                    && let Some(down_idx) = stack.pop()
                {
                    union(&mut parent, down_idx, idx);
                }
            }
            TraceEventKind::TouchDown { id, .. } => {
                open_touches.entry(*id).or_default().push(idx);
            }
            TraceEventKind::TouchMove { id, .. } => {
                if let Some(stack) = open_touches.get(id)
                    && let Some(&down_idx) = stack.last()
                {
                    union(&mut parent, down_idx, idx);
                }
            }
            TraceEventKind::TouchUp { id, .. } => {
                if let Some(stack) = open_touches.get_mut(id)
                    && let Some(down_idx) = stack.pop()
                {
                    union(&mut parent, down_idx, idx);
                }
            }
            TraceEventKind::Gesture(_)
            | TraceEventKind::VoiceIntent(_)
            | TraceEventKind::Custom(_) => {}
        }
    }

    let mut by_root: HashMap<usize, Vec<usize>> = HashMap::new();
    for idx in 0..events.len() {
        let root = find(&mut parent, idx);
        by_root.entry(root).or_default().push(idx);
    }

    let mut groups: Vec<Vec<usize>> = by_root.into_values().collect();
    groups.sort_by_key(|g| g[0]);
    groups
}

fn materialize(events: &[TraceEvent], groups: &[Vec<usize>], active: &[bool]) -> Vec<TraceEvent> {
    let mut keep = vec![false; events.len()];
    for (g_idx, group) in groups.iter().enumerate() {
        if active[g_idx] {
            for &e_idx in group {
                keep[e_idx] = true;
            }
        }
    }
    events
        .iter()
        .enumerate()
        .filter(|&(idx, _)| keep[idx])
        .map(|(_, e)| e.clone())
        .collect()
}

/// Shrinks `events` while preserving the exact failure signature returned by `pred`.
///
/// The original slice is never modified. Before shrinking, `pred` is executed twice
/// on the original trace to ensure determinism.
pub fn shrink_trace<F>(events: &[TraceEvent], mut pred: F) -> Result<ShrinkResult, ShrinkError>
where
    F: FnMut(&[TraceEvent]) -> Option<String>,
{
    let first = pred(events);
    let second = pred(events);
    let mut checks = 2;

    if first != second {
        return Err(ShrinkError::NonDeterministic { first, second });
    }
    let Some(target_sig) = first else {
        return Err(ShrinkError::DoesNotFail);
    };

    let groups = build_groups(events);
    let mut active = vec![true; groups.len()];
    let mut chunk_size = groups.len().div_ceil(2).max(1);

    // Delta-debugging: try removing contiguous chunks of active event groups.
    while chunk_size >= 1 {
        let mut removed_any = false;
        let active_indices: Vec<usize> = active
            .iter()
            .enumerate()
            .filter_map(|(i, &on)| on.then_some(i))
            .collect();

        if active_indices.is_empty() {
            break;
        }

        let mut start = 0;
        while start < active_indices.len() {
            let end = (start + chunk_size).min(active_indices.len());
            let mut trial = active.clone();
            for &g_idx in &active_indices[start..end] {
                trial[g_idx] = false;
            }
            let candidate = materialize(events, &groups, &trial);
            checks += 1;
            if pred(&candidate).as_deref() == Some(target_sig.as_str()) {
                active = trial;
                removed_any = true;
            }
            start = end;
        }

        if !removed_any {
            if chunk_size == 1 {
                break;
            }
            chunk_size /= 2;
        }
    }

    let shrunk = materialize(events, &groups, &active);
    let groups_removed = active.iter().filter(|&&on| !on).count();
    Ok(ShrinkResult {
        original_len: events.len(),
        shrunk_len: shrunk.len(),
        groups_removed,
        failure_signature: target_sig,
        checks,
        events: shrunk,
    })
}

/// Shrinks a trace file written as simple line-delimited JSON-like records and writes
/// the minimized output to `output_path` without modifying `input_path`.
///
/// Format: `<time_ms> <seq> <source> <kind>` per line (ignoring blank lines and `#` comments).
pub fn shrink_trace_file<F>(
    input_path: &Path,
    output_path: &Path,
    pred: F,
) -> Result<ShrinkResult, ShrinkError>
where
    F: FnMut(&[TraceEvent]) -> Option<String>,
{
    let raw = fs::read_to_string(input_path)?;
    let events = parse_trace_lines(&raw)?;
    let result = shrink_trace(&events, pred)?;
    let formatted = format_trace_lines(&result.events);
    fs::write(output_path, formatted)?;
    Ok(result)
}

/// Parses line-delimited trace records (`time_ms seq source kind`).
pub fn parse_trace_lines(text: &str) -> Result<Vec<TraceEvent>, ShrinkError> {
    let mut events = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 4 {
            return Err(ShrinkError::Io(format!(
                "line {}: expected at least 4 fields",
                line_no + 1
            )));
        }
        let time_ms = parts[0]
            .parse::<u64>()
            .map_err(|e| ShrinkError::Io(format!("line {}: invalid time_ms: {e}", line_no + 1)))?;
        let seq = parts[1]
            .parse::<u32>()
            .map_err(|e| ShrinkError::Io(format!("line {}: invalid seq: {e}", line_no + 1)))?;
        let source = parts[2].to_string();
        let kind = match parts[3] {
            "key_down" if parts.len() == 5 => TraceEventKind::KeyDown(parts[4].to_string()),
            "key_up" if parts.len() == 5 => TraceEventKind::KeyUp(parts[4].to_string()),
            "touch_down" if parts.len() == 7 => TraceEventKind::TouchDown {
                id: parts[4].parse().map_err(|e| {
                    ShrinkError::Io(format!("line {}: invalid touch id: {e}", line_no + 1))
                })?,
                x: parts[5].parse().map_err(|e| {
                    ShrinkError::Io(format!("line {}: invalid touch x: {e}", line_no + 1))
                })?,
                y: parts[6].parse().map_err(|e| {
                    ShrinkError::Io(format!("line {}: invalid touch y: {e}", line_no + 1))
                })?,
            },
            "touch_move" if parts.len() == 7 => TraceEventKind::TouchMove {
                id: parts[4].parse().map_err(|e| {
                    ShrinkError::Io(format!("line {}: invalid touch id: {e}", line_no + 1))
                })?,
                x: parts[5].parse().map_err(|e| {
                    ShrinkError::Io(format!("line {}: invalid touch x: {e}", line_no + 1))
                })?,
                y: parts[6].parse().map_err(|e| {
                    ShrinkError::Io(format!("line {}: invalid touch y: {e}", line_no + 1))
                })?,
            },
            "touch_up" if parts.len() == 7 => TraceEventKind::TouchUp {
                id: parts[4].parse().map_err(|e| {
                    ShrinkError::Io(format!("line {}: invalid touch id: {e}", line_no + 1))
                })?,
                x: parts[5].parse().map_err(|e| {
                    ShrinkError::Io(format!("line {}: invalid touch x: {e}", line_no + 1))
                })?,
                y: parts[6].parse().map_err(|e| {
                    ShrinkError::Io(format!("line {}: invalid touch y: {e}", line_no + 1))
                })?,
            },
            "gesture" if parts.len() == 5 => TraceEventKind::Gesture(parts[4].to_string()),
            "voice" if parts.len() == 5 => TraceEventKind::VoiceIntent(parts[4].to_string()),
            "custom" if parts.len() == 5 => TraceEventKind::Custom(parts[4].to_string()),
            other => {
                return Err(ShrinkError::Io(format!(
                    "line {}: unknown or malformed event kind '{other}'",
                    line_no + 1
                )));
            }
        };
        events.push(TraceEvent {
            time_ms,
            seq,
            source,
            kind,
        });
    }
    Ok(events)
}

/// Formats trace events back into line-delimited records.
pub fn format_trace_lines(events: &[TraceEvent]) -> String {
    let mut out = String::new();
    for e in events {
        out.push_str(&format!("{} {} {} ", e.time_ms, e.seq, e.source));
        match &e.kind {
            TraceEventKind::KeyDown(code) => out.push_str(&format!("key_down {code}\n")),
            TraceEventKind::KeyUp(code) => out.push_str(&format!("key_up {code}\n")),
            TraceEventKind::TouchDown { id, x, y } => {
                out.push_str(&format!("touch_down {id} {x} {y}\n"));
            }
            TraceEventKind::TouchMove { id, x, y } => {
                out.push_str(&format!("touch_move {id} {x} {y}\n"));
            }
            TraceEventKind::TouchUp { id, x, y } => {
                out.push_str(&format!("touch_up {id} {x} {y}\n"));
            }
            TraceEventKind::Gesture(name) => out.push_str(&format!("gesture {name}\n")),
            TraceEventKind::VoiceIntent(name) => out.push_str(&format!("voice {name}\n")),
            TraceEventKind::Custom(name) => out.push_str(&format!("custom {name}\n")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_event(time_ms: u64, seq: u32, down: bool, code: &str) -> TraceEvent {
        TraceEvent {
            time_ms,
            seq,
            source: "keyboard".into(),
            kind: if down {
                TraceEventKind::KeyDown(code.into())
            } else {
                TraceEventKind::KeyUp(code.into())
            },
        }
    }

    #[test]
    fn shrinks_noise_while_preserving_key_pair_and_timing() {
        let trace = vec![
            key_event(10, 0, true, "A"),
            key_event(20, 0, false, "A"),
            key_event(100, 0, true, "Enter"),
            key_event(150, 0, false, "Enter"),
            key_event(200, 0, true, "B"),
            key_event(220, 0, false, "B"),
            TraceEvent {
                time_ms: 250,
                seq: 0,
                source: "voice".into(),
                kind: TraceEventKind::VoiceIntent("noise".into()),
            },
        ];

        // Fails only when Enter is pressed and released with >= 40ms duration.
        let result = shrink_trace(&trace, |events| {
            let down = events
                .iter()
                .find(|e| e.kind == TraceEventKind::KeyDown("Enter".into()));
            let up = events
                .iter()
                .find(|e| e.kind == TraceEventKind::KeyUp("Enter".into()));
            match (down, up) {
                (Some(d), Some(u)) if u.time_ms.saturating_sub(d.time_ms) >= 40 => {
                    Some("enter-hold-crash".into())
                }
                _ => None,
            }
        })
        .expect("should shrink");

        assert_eq!(result.original_len, 7);
        assert_eq!(result.shrunk_len, 2);
        assert_eq!(result.failure_signature, "enter-hold-crash");
        assert_eq!(result.events[0], key_event(100, 0, true, "Enter"));
        assert_eq!(result.events[1], key_event(150, 0, false, "Enter"));
    }

    #[test]
    fn reports_non_deterministic_predicate() {
        let trace = vec![key_event(0, 0, true, "X"), key_event(10, 0, false, "X")];
        let mut count = 0;
        let err = shrink_trace(&trace, |_| {
            count += 1;
            if count == 1 {
                Some("boom".into())
            } else {
                None
            }
        })
        .expect_err("must diagnose non-determinism");

        assert_eq!(
            err,
            ShrinkError::NonDeterministic {
                first: Some("boom".into()),
                second: None
            }
        );
    }

    #[test]
    fn reports_passing_trace() {
        let trace = vec![key_event(0, 0, true, "X"), key_event(10, 0, false, "X")];
        let err = shrink_trace(&trace, |_| None).expect_err("must report no failure");
        assert_eq!(err, ShrinkError::DoesNotFail);
    }

    #[test]
    fn shrink_trace_file_leaves_original_untouched() {
        let dir = std::env::temp_dir().join(format!("ravomio-88-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let input = dir.join("input.trace");
        let output = dir.join("shrunk.trace");

        let raw = "\
# noise + target
10 0 keyboard key_down A
20 0 keyboard key_up A
100 0 touch touch_down 1 10 20
110 0 touch touch_move 1 15 25
120 0 touch touch_up 1 20 30
200 0 voice voice noise
";
        fs::write(&input, raw).unwrap();

        let res = shrink_trace_file(&input, &output, |events| {
            let has_down = events
                .iter()
                .any(|e| matches!(e.kind, TraceEventKind::TouchDown { id: 1, .. }));
            let has_up = events
                .iter()
                .any(|e| matches!(e.kind, TraceEventKind::TouchUp { id: 1, .. }));
            (has_down && has_up).then(|| "touch-drag-bug".into())
        })
        .expect("should shrink file");

        assert_eq!(res.shrunk_len, 3);
        assert_eq!(fs::read_to_string(&input).unwrap(), raw);
        let shrunk_text = fs::read_to_string(&output).unwrap();
        assert!(shrunk_text.contains("touch_down 1 10 20"));
        assert!(shrunk_text.contains("touch_move 1 15 25"));
        assert!(shrunk_text.contains("touch_up 1 20 30"));
        assert!(!shrunk_text.contains("key_down A"));

        let _ = fs::remove_dir_all(&dir);
    }
}
