//! Simulator runtime snapshot save and mid-run checkpoint restore.
//!
//! Unlike full-history replay from frame 0, [`SimSnapshot`] captures a host
//! session at an arbitrary point in time:
//! - explicit business model state via [`SnapshotState`],
//! - deterministic virtual clock timestamp (`virtual_ms`),
//! - virtual panel dimensions,
//! - unconsumed [`PalEvent`] queue.
//!
//! On restore, format version, project identifier, event encoding, and model
//! state are fully validated *before* mutating the target [`OsPal`] or model,
//! so an incompatible or corrupted snapshot never corrupts a live session.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use ravomio_ui::pal::{AgentContext, AgentState, GestureDirection, GestureKind, Pal, PalEvent, VoiceIntent};

use crate::OsPal;

/// Magic header identifying a RavomIO simulator snapshot binary.
pub const SNAPSHOT_MAGIC: &[u8; 8] = b"MIOSNAP1";

/// Current binary format version for [`SimSnapshot`].
pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;

/// Explicit serialization contract for business models participating in checkpoint restore.
pub trait SnapshotState: Sized {
    /// Encodes the model's runtime state into bytes.
    fn encode_state(&self) -> Vec<u8>;

    /// Decodes the model's runtime state from bytes.
    fn decode_state(bytes: &[u8]) -> Result<Self, SnapshotError>;
}

/// Errors returned when decoding or restoring a [`SimSnapshot`].
#[derive(Debug)]
pub enum SnapshotError {
    InvalidMagic,
    Truncated,
    UnsupportedVersion { found: u32, expected: u32 },
    ProjectMismatch { found: String, expected: String },
    InvalidEventTag(u8),
    InvalidUtf8,
    InvalidState(String),
    Io(io::Error),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMagic => f.write_str("invalid snapshot magic header"),
            Self::Truncated => f.write_str("snapshot payload is truncated"),
            Self::UnsupportedVersion { found, expected } => write!(
                f,
                "unsupported snapshot format version: found {found}, expected {expected}"
            ),
            Self::ProjectMismatch { found, expected } => write!(
                f,
                "snapshot project_id mismatch: found '{found}', expected '{expected}'"
            ),
            Self::InvalidEventTag(tag) => write!(f, "invalid PalEvent tag in snapshot: {tag}"),
            Self::InvalidUtf8 => f.write_str("snapshot contains invalid UTF-8 string"),
            Self::InvalidState(msg) => write!(f, "invalid model snapshot state: {msg}"),
            Self::Io(err) => write!(f, "snapshot I/O error: {err}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

impl From<io::Error> for SnapshotError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Point-in-time host simulator checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimSnapshot<S> {
    pub format_version: u32,
    pub project_id: String,
    pub virtual_ms: u32,
    pub panel_width: i32,
    pub panel_height: i32,
    pub pending_events: Vec<PalEvent>,
    pub model: S,
}

impl<S> SimSnapshot<S> {
    /// Captures the current virtual clock, panel size, unconsumed events, and model state.
    pub fn capture(project_id: impl Into<String>, pal: &OsPal, model: S) -> Self {
        Self {
            format_version: SNAPSHOT_FORMAT_VERSION,
            project_id: project_id.into(),
            virtual_ms: pal.now_ms(),
            panel_width: pal.framebuffer().width(),
            panel_height: pal.framebuffer().height(),
            pending_events: pal.pending_events(),
            model,
        }
    }
}

impl<S: SnapshotState> SimSnapshot<S> {
    /// Serializes this snapshot into a self-contained byte vector.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(SNAPSHOT_MAGIC);
        write_u32(&mut out, self.format_version);
        write_string(&mut out, &self.project_id);
        write_u32(&mut out, self.virtual_ms);
        write_i32(&mut out, self.panel_width);
        write_i32(&mut out, self.panel_height);
        write_u32(&mut out, self.pending_events.len() as u32);
        for &ev in &self.pending_events {
            encode_event(&mut out, ev);
        }
        let state_bytes = self.model.encode_state();
        write_u32(&mut out, state_bytes.len() as u32);
        out.extend_from_slice(&state_bytes);
        out
    }

    /// Decodes and validates a snapshot against [`SNAPSHOT_FORMAT_VERSION`] and `expected_project_id`.
    pub fn decode(bytes: &[u8], expected_project_id: &str) -> Result<Self, SnapshotError> {
        let mut cur = Cursor::new(bytes);
        let magic = cur.read_bytes(8)?;
        if magic != SNAPSHOT_MAGIC {
            return Err(SnapshotError::InvalidMagic);
        }
        let format_version = cur.read_u32()?;
        if format_version != SNAPSHOT_FORMAT_VERSION {
            return Err(SnapshotError::UnsupportedVersion {
                found: format_version,
                expected: SNAPSHOT_FORMAT_VERSION,
            });
        }
        let project_id = cur.read_string()?;
        if project_id != expected_project_id {
            return Err(SnapshotError::ProjectMismatch {
                found: project_id,
                expected: expected_project_id.to_owned(),
            });
        }
        let virtual_ms = cur.read_u32()?;
        let panel_width = cur.read_i32()?;
        let panel_height = cur.read_i32()?;
        let event_count = cur.read_u32()? as usize;
        let mut pending_events = Vec::with_capacity(event_count.min(1024));
        for _ in 0..event_count {
            pending_events.push(decode_event(&mut cur)?);
        }
        let state_len = cur.read_u32()? as usize;
        let state_bytes = cur.read_bytes(state_len)?;
        let model = S::decode_state(state_bytes)?;
        Ok(Self {
            format_version,
            project_id,
            virtual_ms,
            panel_width,
            panel_height,
            pending_events,
            model,
        })
    }

    /// Saves this snapshot to `path`.
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> Result<(), SnapshotError> {
        fs::write(path, self.encode())?;
        Ok(())
    }

    /// Loads and validates a snapshot from `path`.
    pub fn load_from_file(
        path: impl AsRef<Path>,
        expected_project_id: &str,
    ) -> Result<Self, SnapshotError> {
        let bytes = fs::read(path)?;
        Self::decode(&bytes, expected_project_id)
    }

    /// Atomically validates `bytes` and restores into `pal` and `model`.
    ///
    /// If validation or decoding fails, neither `pal` nor `model` is modified.
    pub fn restore_into(
        bytes: &[u8],
        expected_project_id: &str,
        pal: &mut OsPal,
        model: &mut S,
    ) -> Result<(), SnapshotError> {
        let snap = Self::decode(bytes, expected_project_id)?;
        pal.set_panel_size(snap.panel_width, snap.panel_height);
        pal.set_virtual_ms(snap.virtual_ms);
        pal.replace_pending_events(snap.pending_events);
        *model = snap.model;
        Ok(())
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self.pos.checked_add(len).ok_or(SnapshotError::Truncated)?;
        if end > self.bytes.len() {
            return Err(SnapshotError::Truncated);
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, SnapshotError> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, SnapshotError> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_i32(&mut self) -> Result<i32, SnapshotError> {
        let b = self.read_bytes(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_string(&mut self) -> Result<String, SnapshotError> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| SnapshotError::InvalidUtf8)
    }
}

#[inline]
fn write_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn write_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn write_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_string(out: &mut Vec<u8>, s: &str) {
    write_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn encode_dir(d: GestureDirection) -> u8 {
    match d {
        GestureDirection::Up => 0,
        GestureDirection::Down => 1,
        GestureDirection::Left => 2,
        GestureDirection::Right => 3,
    }
}

fn decode_dir(b: u8) -> Result<GestureDirection, SnapshotError> {
    match b {
        0 => Ok(GestureDirection::Up),
        1 => Ok(GestureDirection::Down),
        2 => Ok(GestureDirection::Left),
        3 => Ok(GestureDirection::Right),
        _ => Err(SnapshotError::InvalidEventTag(b)),
    }
}

fn encode_event(out: &mut Vec<u8>, ev: PalEvent) {
    match ev {
        PalEvent::PointerMove { x, y } => {
            out.push(0);
            write_i32(out, x);
            write_i32(out, y);
        }
        PalEvent::PointerDown { x, y } => {
            out.push(1);
            write_i32(out, x);
            write_i32(out, y);
        }
        PalEvent::PointerUp { x, y } => {
            out.push(2);
            write_i32(out, x);
            write_i32(out, y);
        }
        PalEvent::FocusNext => out.push(3),
        PalEvent::FocusPrev => out.push(4),
        PalEvent::Adjust(delta) => {
            out.push(5);
            write_i32(out, delta);
        }
        PalEvent::Confirm => out.push(6),
        PalEvent::RedrawRequested => out.push(7),
        PalEvent::Quit => out.push(8),
        PalEvent::VoiceIntent { intent, confidence } => {
            out.push(9);
            out.push(confidence);
            match intent {
                VoiceIntent::Wake => out.push(0),
                VoiceIntent::Confirm => out.push(1),
                VoiceIntent::Cancel => out.push(2),
                VoiceIntent::NavigateNext => out.push(3),
                VoiceIntent::NavigatePrev => out.push(4),
                VoiceIntent::Adjust(d) => {
                    out.push(5);
                    write_i32(out, d);
                }
                VoiceIntent::Command(id) => {
                    out.push(6);
                    write_u16(out, id);
                }
            }
        }
        PalEvent::Gesture(kind) => {
            out.push(10);
            match kind {
                GestureKind::Tap => out.push(0),
                GestureKind::DoubleTap => out.push(1),
                GestureKind::LongPress => out.push(2),
                GestureKind::Swipe(d) => {
                    out.push(3);
                    out.push(encode_dir(d));
                }
                GestureKind::Shake => out.push(4),
                GestureKind::Tilt(d) => {
                    out.push(5);
                    out.push(encode_dir(d));
                }
                GestureKind::Custom(id) => {
                    out.push(6);
                    write_u16(out, id);
                }
            }
        }
        PalEvent::AgentContext(ctx) => {
            out.push(11);
            match ctx {
                AgentContext::StateChanged(st) => {
                    out.push(0);
                    out.push(match st {
                        AgentState::Idle => 0,
                        AgentState::Listening => 1,
                        AgentState::Thinking => 2,
                        AgentState::Speaking => 3,
                    });
                }
                AgentContext::FocusTarget(idx) => {
                    out.push(1);
                    write_u32(out, idx as u32);
                }
                AgentContext::SuggestAction(id) => {
                    out.push(2);
                    write_u16(out, id);
                }
                AgentContext::ContextTag(id) => {
                    out.push(3);
                    write_u16(out, id);
                }
            }
        }
    }
}

fn decode_event(cur: &mut Cursor<'_>) -> Result<PalEvent, SnapshotError> {
    let tag = cur.read_u8()?;
    Ok(match tag {
        0 => PalEvent::PointerMove {
            x: cur.read_i32()?,
            y: cur.read_i32()?,
        },
        1 => PalEvent::PointerDown {
            x: cur.read_i32()?,
            y: cur.read_i32()?,
        },
        2 => PalEvent::PointerUp {
            x: cur.read_i32()?,
            y: cur.read_i32()?,
        },
        3 => PalEvent::FocusNext,
        4 => PalEvent::FocusPrev,
        5 => PalEvent::Adjust(cur.read_i32()?),
        6 => PalEvent::Confirm,
        7 => PalEvent::RedrawRequested,
        8 => PalEvent::Quit,
        9 => {
            let confidence = cur.read_u8()?;
            let sub = cur.read_u8()?;
            let intent = match sub {
                0 => VoiceIntent::Wake,
                1 => VoiceIntent::Confirm,
                2 => VoiceIntent::Cancel,
                3 => VoiceIntent::NavigateNext,
                4 => VoiceIntent::NavigatePrev,
                5 => VoiceIntent::Adjust(cur.read_i32()?),
                6 => VoiceIntent::Command(cur.read_u16()?),
                _ => return Err(SnapshotError::InvalidEventTag(sub)),
            };
            PalEvent::VoiceIntent { intent, confidence }
        }
        10 => {
            let sub = cur.read_u8()?;
            let kind = match sub {
                0 => GestureKind::Tap,
                1 => GestureKind::DoubleTap,
                2 => GestureKind::LongPress,
                3 => GestureKind::Swipe(decode_dir(cur.read_u8()?)?),
                4 => GestureKind::Shake,
                5 => GestureKind::Tilt(decode_dir(cur.read_u8()?)?),
                6 => GestureKind::Custom(cur.read_u16()?),
                _ => return Err(SnapshotError::InvalidEventTag(sub)),
            };
            PalEvent::Gesture(kind)
        }
        11 => {
            let sub = cur.read_u8()?;
            let ctx = match sub {
                0 => {
                    let st = match cur.read_u8()? {
                        0 => AgentState::Idle,
                        1 => AgentState::Listening,
                        2 => AgentState::Thinking,
                        3 => AgentState::Speaking,
                        other => return Err(SnapshotError::InvalidEventTag(other)),
                    };
                    AgentContext::StateChanged(st)
                }
                1 => AgentContext::FocusTarget(cur.read_u32()? as usize),
                2 => AgentContext::SuggestAction(cur.read_u16()?),
                3 => AgentContext::ContextTag(cur.read_u16()?),
                _ => return Err(SnapshotError::InvalidEventTag(sub)),
            };
            PalEvent::AgentContext(ctx)
        }
        _ => return Err(SnapshotError::InvalidEventTag(tag)),
    })
}
