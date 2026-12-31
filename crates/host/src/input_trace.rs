//! Deterministic multi-source input trace recording and headless replay.
//!
//! Built on top of [`OsPal`](crate::OsPal) virtual time, this module records relative
//! timestamps, input source tags (`key`, `touch`, `gesture`, `voice_intent`), and
//! same-tick ordering sequence numbers so traces can be replayed identically without
//! opening a window.

use std::fmt;

use crate::OsPal;

/// Current supported text format header for input traces.
pub const TRACE_FORMAT_HEADER: &str = "ravomio-input-trace v1";

/// Source category for a recorded input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSource {
    Key,
    Touch,
    Gesture,
    VoiceIntent,
}

impl InputSource {
    /// Returns the canonical wire label for this source.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Touch => "touch",
            Self::Gesture => "gesture",
            Self::VoiceIntent => "voice_intent",
        }
    }
}

/// Touch phase for [`InputEventPayload::Touch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
}

impl TouchPhase {
    /// Returns the canonical wire label for this phase.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Down => "down",
            Self::Move => "move",
            Self::Up => "up",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "down" => Some(Self::Down),
            "move" => Some(Self::Move),
            "up" => Some(Self::Up),
            _ => None,
        }
    }
}

/// Event payload carried by a [`TraceEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEventPayload {
    Key { name: String },
    Touch { phase: TouchPhase, x: i32, y: i32 },
    Gesture { name: String },
    VoiceIntent { intent: String },
}

impl InputEventPayload {
    /// Returns the [`InputSource`] corresponding to this payload.
    pub const fn source(&self) -> InputSource {
        match self {
            Self::Key { .. } => InputSource::Key,
            Self::Touch { .. } => InputSource::Touch,
            Self::Gesture { .. } => InputSource::Gesture,
            Self::VoiceIntent { .. } => InputSource::VoiceIntent,
        }
    }
}

/// A single timestamped input event with explicit same-tick ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEvent {
    pub rel_ms: u32,
    pub seq: u32,
    pub source: InputSource,
    pub payload: InputEventPayload,
}

/// Line-aware parse error for [`InputTrace::parse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceParseError {
    MissingHeader,
    UnsupportedVersion { line: usize, found: String },
    InvalidLine { line: usize, detail: String },
    TimeOutOfOrder { line: usize, prev_ms: u32, got_ms: u32 },
    UnknownEvent { line: usize, event: String },
}

impl fmt::Display for TraceParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHeader => write!(f, "line 1: missing header '{TRACE_FORMAT_HEADER}'"),
            Self::UnsupportedVersion { line, found } => {
                write!(
                    f,
                    "line {line}: unsupported format version '{found}' (expected '{TRACE_FORMAT_HEADER}')"
                )
            }
            Self::InvalidLine { line, detail } => write!(f, "line {line}: {detail}"),
            Self::TimeOutOfOrder {
                line,
                prev_ms,
                got_ms,
            } => write!(
                f,
                "line {line}: timestamp out of order (prev {prev_ms}ms > got {got_ms}ms)"
            ),
            Self::UnknownEvent { line, event } => {
                write!(f, "line {line}: unknown event kind '{event}'")
            }
        }
    }
}

impl std::error::Error for TraceParseError {}

/// Per-frame state digest emitted during headless replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSummary {
    pub rel_ms: u32,
    pub seq: u32,
    pub focus: String,
    pub page: String,
    pub output_hash: u64,
}

/// Aggregated result of a headless replay run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayReport {
    pub frames: Vec<FrameSummary>,
}

/// Computes a deterministic 64-bit FNV-1a digest over a `u32` pixel slice.
pub fn fnv1a_u32_slice(pixels: &[u32]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &p in pixels {
        for b in p.to_le_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

/// Records multi-source input events using relative virtual timestamps.
#[derive(Debug, Clone)]
pub struct InputTraceRecorder {
    start_ms: u32,
    last_rel_ms: Option<u32>,
    next_seq: u32,
    events: Vec<TraceEvent>,
}

impl InputTraceRecorder {
    /// Creates a new recorder anchored at `start_ms`.
    pub fn new(start_ms: u32) -> Self {
        Self {
            start_ms,
            last_rel_ms: None,
            next_seq: 0,
            events: Vec::new(),
        }
    }

    /// Records an event at virtual timestamp `now_ms`.
    pub fn record(&mut self, now_ms: u32, payload: InputEventPayload) {
        let rel_ms = now_ms.saturating_sub(self.start_ms);
        let seq = match self.last_rel_ms {
            Some(prev) if prev == rel_ms => {
                let s = self.next_seq;
                self.next_seq = self.next_seq.saturating_add(1);
                s
            }
            _ => {
                self.last_rel_ms = Some(rel_ms);
                self.next_seq = 1;
                0
            }
        };
        let source = payload.source();
        self.events.push(TraceEvent {
            rel_ms,
            seq,
            source,
            payload,
        });
    }

    /// Finishes recording and returns the immutable [`InputTrace`].
    pub fn finish(self) -> InputTrace {
        InputTrace {
            events: self.events,
        }
    }
}

/// A deterministic sequence of multi-source input events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputTrace {
    events: Vec<TraceEvent>,
}

impl InputTrace {
    /// Creates a trace from already-constructed events.
    pub fn new(events: Vec<TraceEvent>) -> Self {
        Self { events }
    }

    /// Returns the recorded events in playback order.
    pub fn events(&self) -> &[TraceEvent] {
        &self.events
    }

    /// Serializes the trace to the line-oriented text format.
    pub fn to_text(&self) -> String {
        let mut out = String::from(TRACE_FORMAT_HEADER);
        out.push('\n');
        for ev in &self.events {
            match &ev.payload {
                InputEventPayload::Key { name } => {
                    out.push_str(&format!("{} {} key {name}\n", ev.rel_ms, ev.seq));
                }
                InputEventPayload::Touch { phase, x, y } => {
                    out.push_str(&format!(
                        "{} {} touch {} {x} {y}\n",
                        ev.rel_ms,
                        ev.seq,
                        phase.as_str()
                    ));
                }
                InputEventPayload::Gesture { name } => {
                    out.push_str(&format!("{} {} gesture {name}\n", ev.rel_ms, ev.seq));
                }
                InputEventPayload::VoiceIntent { intent } => {
                    out.push_str(&format!("{} {} voice_intent {intent}\n", ev.rel_ms, ev.seq));
                }
            }
        }
        out
    }

    /// Parses a trace from the line-oriented text format with line-numbered errors.
    pub fn parse(text: &str) -> Result<Self, TraceParseError> {
        let mut header_seen = false;
        let mut prev_ms: Option<u32> = None;
        let mut events = Vec::new();

        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if !header_seen {
                if line == TRACE_FORMAT_HEADER {
                    header_seen = true;
                    continue;
                }
                return Err(TraceParseError::UnsupportedVersion {
                    line: line_no,
                    found: line.to_string(),
                });
            }

            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 4 {
                return Err(TraceParseError::InvalidLine {
                    line: line_no,
                    detail: format!("expected at least 4 fields, found {}", parts.len()),
                });
            }

            let rel_ms: u32 = parts[0].parse().map_err(|_| TraceParseError::InvalidLine {
                line: line_no,
                detail: format!("invalid rel_ms '{}'", parts[0]),
            })?;
            if let Some(prev) = prev_ms
                && rel_ms < prev
            {
                return Err(TraceParseError::TimeOutOfOrder {
                    line: line_no,
                    prev_ms: prev,
                    got_ms: rel_ms,
                });
            }
            prev_ms = Some(rel_ms);

            let seq: u32 = parts[1].parse().map_err(|_| TraceParseError::InvalidLine {
                line: line_no,
                detail: format!("invalid seq '{}'", parts[1]),
            })?;

            let payload = match parts[2] {
                "key" => InputEventPayload::Key {
                    name: parts[3].to_string(),
                },
                "touch" => {
                    if parts.len() != 6 {
                        return Err(TraceParseError::InvalidLine {
                            line: line_no,
                            detail: format!("touch event expects 6 fields, found {}", parts.len()),
                        });
                    }
                    let phase = TouchPhase::parse(parts[3]).ok_or_else(|| {
                        TraceParseError::InvalidLine {
                            line: line_no,
                            detail: format!("invalid touch phase '{}'", parts[3]),
                        }
                    })?;
                    let x: i32 = parts[4].parse().map_err(|_| TraceParseError::InvalidLine {
                        line: line_no,
                        detail: format!("invalid touch x '{}'", parts[4]),
                    })?;
                    let y: i32 = parts[5].parse().map_err(|_| TraceParseError::InvalidLine {
                        line: line_no,
                        detail: format!("invalid touch y '{}'", parts[5]),
                    })?;
                    InputEventPayload::Touch { phase, x, y }
                }
                "gesture" => InputEventPayload::Gesture {
                    name: parts[3].to_string(),
                },
                "voice_intent" => InputEventPayload::VoiceIntent {
                    intent: parts[3].to_string(),
                },
                other => {
                    return Err(TraceParseError::UnknownEvent {
                        line: line_no,
                        event: other.to_string(),
                    });
                }
            };

            let source = payload.source();
            events.push(TraceEvent {
                rel_ms,
                seq,
                source,
                payload,
            });
        }

        if !header_seen {
            return Err(TraceParseError::MissingHeader);
        }

        Ok(Self { events })
    }

    /// Replays all events on a headless [`OsPal`] driven by virtual time.
    pub fn replay_headless<F>(
        &self,
        width: i32,
        height: i32,
        initial_ms: u32,
        mut on_event: F,
    ) -> ReplayReport
    where
        F: FnMut(&mut OsPal, &TraceEvent) -> FrameSummary,
    {
        let mut pal = OsPal::new_virtual(width, height, initial_ms);
        let mut frames = Vec::with_capacity(self.events.len());
        for ev in &self.events {
            pal.set_virtual_ms(initial_ms.wrapping_add(ev.rel_ms));
            frames.push(on_event(&mut pal, ev));
        }
        ReplayReport { frames }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_three_identical_headless_replays() {
        let mut rec = InputTraceRecorder::new(100);
        rec.record(
            100,
            InputEventPayload::Key {
                name: "Tab".to_string(),
            },
        );
        rec.record(
            100,
            InputEventPayload::VoiceIntent {
                intent: "open_settings".to_string(),
            },
        );
        rec.record(
            116,
            InputEventPayload::Touch {
                phase: TouchPhase::Down,
                x: 12,
                y: 24,
            },
        );
        rec.record(
            132,
            InputEventPayload::Gesture {
                name: "swipe_right".to_string(),
            },
        );

        let trace = rec.finish();
        let text = trace.to_text();
        let parsed = InputTrace::parse(&text).expect("valid trace must parse");
        assert_eq!(parsed, trace);
        assert_eq!(parsed.events()[0].rel_ms, 0);
        assert_eq!(parsed.events()[0].seq, 0);
        assert_eq!(parsed.events()[1].rel_ms, 0);
        assert_eq!(parsed.events()[1].seq, 1);

        let run = |t: &InputTrace| {
            let mut page = "home".to_string();
            let mut focus = "root".to_string();
            t.replay_headless(64, 64, 1000, |pal, ev| {
                match &ev.payload {
                    InputEventPayload::Key { name } => focus = format!("key:{name}"),
                    InputEventPayload::Touch { phase, x, y } => {
                        focus = format!("touch:{}:{x},{y}", phase.as_str());
                    }
                    InputEventPayload::Gesture { name } => page = format!("gesture:{name}"),
                    InputEventPayload::VoiceIntent { intent } => {
                        page = format!("voice:{intent}");
                    }
                }
                let output_hash = fnv1a_u32_slice(pal.framebuffer().pixels());
                FrameSummary {
                    rel_ms: ev.rel_ms,
                    seq: ev.seq,
                    focus: focus.clone(),
                    page: page.clone(),
                    output_hash,
                }
            })
        };

        let r1 = run(&parsed);
        let r2 = run(&parsed);
        let r3 = run(&parsed);
        assert_eq!(r1, r2);
        assert_eq!(r2, r3);
        assert_eq!(r1.frames.len(), 4);
    }

    #[test]
    fn parse_errors_report_line_numbers() {
        let bad_version = "ravomio-input-trace v99\n0 0 key Enter\n";
        assert_eq!(
            InputTrace::parse(bad_version),
            Err(TraceParseError::UnsupportedVersion {
                line: 1,
                found: "ravomio-input-trace v99".to_string(),
            })
        );

        let out_of_order = "ravomio-input-trace v1\n20 0 key Tab\n10 0 key Enter\n";
        assert_eq!(
            InputTrace::parse(out_of_order),
            Err(TraceParseError::TimeOutOfOrder {
                line: 3,
                prev_ms: 20,
                got_ms: 10,
            })
        );

        let unknown = "ravomio-input-trace v1\n0 0 brainwave focus\n";
        assert_eq!(
            InputTrace::parse(unknown),
            Err(TraceParseError::UnknownEvent {
                line: 2,
                event: "brainwave".to_string(),
            })
        );
    }
}
