//! Compact binary event recording and build-bound dictionary decoding (Issue #211).
//!
//! Offloads string formatting from constrained targets to host tools by emitting
//! a build-bound stream header followed by compact `[timestamp_us, event_id, args]`
//! records. When the host dictionary version or build ID does not match, raw
//! records are preserved along with an explicit mismatch reason so callers can
//! still inspect order, timestamps, and payloads (and fall back to text logs).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Magic bytes identifying a compact binary event stream (`MIOE`).
pub const STREAM_MAGIC: [u8; 4] = *b"MIOE";
/// Byte size of the serialized [`StreamHeader`].
pub const HEADER_LEN: usize = 4 + 4 + 8;
/// Fixed header size per encoded event record (`u64` timestamp + `u16` id + `u8` arg count).
pub const RECORD_PREFIX_LEN: usize = 8 + 2 + 1;

/// Build-bound schema entry for a single compact event ID.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct EventSchema {
    pub id: u16,
    pub name: String,
    /// Human-readable format template using `{}` placeholders for `u32` arguments.
    pub format: String,
    pub arg_count: u8,
}

/// Host-side dictionary bound to a specific firmware build.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct EventDictionary {
    pub version: u32,
    pub build_id: u64,
    pub events: BTreeMap<u16, EventSchema>,
}

impl EventDictionary {
    /// Creates a new dictionary from a list of event schemas.
    pub fn new(version: u32, build_id: u64, schemas: impl IntoIterator<Item = EventSchema>) -> Self {
        let mut events = BTreeMap::new();
        for schema in schemas {
            events.insert(schema.id, schema);
        }
        Self {
            version,
            build_id,
            events,
        }
    }

    /// Returns the matching [`StreamHeader`] for this dictionary.
    pub const fn header(&self) -> StreamHeader {
        StreamHeader {
            dict_version: self.version,
            build_id: self.build_id,
        }
    }

    /// Looks up an event schema by ID.
    pub fn lookup(&self, id: u16) -> Option<&EventSchema> {
        self.events.get(&id)
    }

    /// Checks whether a stream header matches this dictionary's version and build ID.
    pub const fn is_compatible(&self, header: &StreamHeader) -> bool {
        self.version == header.dict_version && self.build_id == header.build_id
    }

    /// Formats a compact event into a human-readable message using its schema template.
    pub fn format_message(&self, event_id: u16, args: &[u32]) -> Option<String> {
        let schema = self.lookup(event_id)?;
        let mut out = String::with_capacity(schema.format.len() + args.len() * 8);
        let mut arg_idx = 0usize;
        let mut rest = schema.format.as_str();
        while let Some(pos) = rest.find("{}") {
            out.push_str(&rest[..pos]);
            if let Some(val) = args.get(arg_idx) {
                out.push_str(&val.to_string());
                arg_idx += 1;
            } else {
                out.push_str("{}");
            }
            rest = &rest[pos + 2..];
        }
        out.push_str(rest);
        Some(out)
    }
}

/// Header prepended to every compact binary event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct StreamHeader {
    pub dict_version: u32,
    pub build_id: u64,
}

impl StreamHeader {
    /// Serializes the header into 16 little-endian bytes.
    pub fn to_bytes(self) -> [u8; HEADER_LEN] {
        let mut buf = [0u8; HEADER_LEN];
        buf[0..4].copy_from_slice(&STREAM_MAGIC);
        buf[4..8].copy_from_slice(&self.dict_version.to_le_bytes());
        buf[8..16].copy_from_slice(&self.build_id.to_le_bytes());
        buf
    }

    /// Parses a header from the front of `bytes`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < HEADER_LEN {
            return Err(format!(
                "truncated stream header: expected {HEADER_LEN} bytes, got {}",
                bytes.len()
            ));
        }
        if bytes[0..4] != STREAM_MAGIC {
            return Err(format!(
                "invalid stream magic: expected {:?}, got {:?}",
                STREAM_MAGIC,
                &bytes[0..4]
            ));
        }
        let dict_version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let build_id = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        Ok(Self {
            dict_version,
            build_id,
        })
    }
}

/// A single compact event record before encoding.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct CompactEvent {
    pub timestamp_us: u64,
    pub event_id: u16,
    pub args: Vec<u32>,
}

/// Encodes a header and slice of events into a compact binary stream.
pub fn encode_stream(header: &StreamHeader, events: &[CompactEvent]) -> Vec<u8> {
    let estimated = HEADER_LEN
        + events
            .iter()
            .map(|e| RECORD_PREFIX_LEN + e.args.len() * 4)
            .sum::<usize>();
    let mut out = Vec::with_capacity(estimated);
    out.extend_from_slice(&header.to_bytes());
    for event in events {
        out.extend_from_slice(&event.timestamp_us.to_le_bytes());
        out.extend_from_slice(&event.event_id.to_le_bytes());
        let count = u8::try_from(event.args.len()).unwrap_or(u8::MAX);
        out.push(count);
        for arg in event.args.iter().take(count as usize) {
            out.extend_from_slice(&arg.to_le_bytes());
        }
    }
    out
}

/// Encodes the same event stream as plain text lines (for comparison and fallback).
pub fn encode_text_stream(dict: &EventDictionary, events: &[CompactEvent]) -> String {
    let mut out = String::new();
    for event in events {
        let name = dict
            .lookup(event.event_id)
            .map(|s| s.name.as_str())
            .unwrap_or("unknown");
        let msg = dict
            .format_message(event.event_id, &event.args)
            .unwrap_or_else(|| format!("event_id={} args={:?}", event.event_id, event.args));
        out.push_str(&format!("[{:>8}us] {name}: {msg}\n", event.timestamp_us));
    }
    out
}

/// Outcome of decoding a single record from a compact binary stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedRecord {
    Decoded {
        timestamp_us: u64,
        event_id: u16,
        name: String,
        message: String,
        args: Vec<u32>,
    },
    UnknownEvent {
        timestamp_us: u64,
        event_id: u16,
        args: Vec<u32>,
        reason: String,
    },
    VersionMismatch {
        timestamp_us: u64,
        event_id: u16,
        args: Vec<u32>,
        reason: String,
    },
}

impl DecodedRecord {
    /// Returns the record's original timestamp in microseconds.
    pub const fn timestamp_us(&self) -> u64 {
        match self {
            Self::Decoded { timestamp_us, .. }
            | Self::UnknownEvent { timestamp_us, .. }
            | Self::VersionMismatch { timestamp_us, .. } => *timestamp_us,
        }
    }

    /// Returns the record's original event ID.
    pub const fn event_id(&self) -> u16 {
        match self {
            Self::Decoded { event_id, .. }
            | Self::UnknownEvent { event_id, .. }
            | Self::VersionMismatch { event_id, .. } => *event_id,
        }
    }
}

/// Result of decoding a compact binary event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeReport {
    pub header: Option<StreamHeader>,
    pub records: Vec<DecodedRecord>,
    pub dict_mismatch: Option<String>,
    pub truncated: bool,
    pub truncated_reason: Option<String>,
    pub bytes_consumed: usize,
}

/// Decodes a compact binary event stream against `dict`.
///
/// Preserves raw records with an explicit reason when the dictionary version or
/// build ID mismatches, when an event ID is unknown, or when the stream is
/// truncated mid-record.
pub fn decode_stream(bytes: &[u8], dict: &EventDictionary) -> DecodeReport {
    let header = match StreamHeader::from_bytes(bytes) {
        Ok(h) => h,
        Err(reason) => {
            return DecodeReport {
                header: None,
                records: Vec::new(),
                dict_mismatch: None,
                truncated: true,
                truncated_reason: Some(reason),
                bytes_consumed: 0,
            };
        }
    };

    let dict_mismatch = if dict.is_compatible(&header) {
        None
    } else {
        Some(format!(
            "dictionary mismatch: stream has v{} build_id=0x{:x}, host has v{} build_id=0x{:x}",
            header.dict_version, header.build_id, dict.version, dict.build_id
        ))
    };

    let mut offset = HEADER_LEN;
    let mut records = Vec::new();
    let mut truncated = false;
    let mut truncated_reason = None;

    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        if remaining < RECORD_PREFIX_LEN {
            truncated = true;
            truncated_reason = Some(format!(
                "truncated record prefix at byte {offset}: need {RECORD_PREFIX_LEN} bytes, got {remaining}"
            ));
            break;
        }
        let timestamp_us = u64::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]);
        let event_id = u16::from_le_bytes([bytes[offset + 8], bytes[offset + 9]]);
        let arg_count = bytes[offset + 10] as usize;
        let payload_len = arg_count * 4;
        let record_len = RECORD_PREFIX_LEN + payload_len;
        if remaining < record_len {
            truncated = true;
            truncated_reason = Some(format!(
                "truncated record args at byte {offset}: event_id={event_id} needs {record_len} bytes, got {remaining}"
            ));
            break;
        }
        let mut args = Vec::with_capacity(arg_count);
        for i in 0..arg_count {
            let base = offset + RECORD_PREFIX_LEN + i * 4;
            args.push(u32::from_le_bytes([
                bytes[base],
                bytes[base + 1],
                bytes[base + 2],
                bytes[base + 3],
            ]));
        }
        offset += record_len;

        if let Some(reason) = &dict_mismatch {
            records.push(DecodedRecord::VersionMismatch {
                timestamp_us,
                event_id,
                args,
                reason: reason.clone(),
            });
        } else if let Some(schema) = dict.lookup(event_id) {
            let message = dict
                .format_message(event_id, &args)
                .unwrap_or_else(|| schema.format.clone());
            records.push(DecodedRecord::Decoded {
                timestamp_us,
                event_id,
                name: schema.name.clone(),
                message,
                args,
            });
        } else {
            records.push(DecodedRecord::UnknownEvent {
                timestamp_us,
                event_id,
                args,
                reason: format!("unknown event_id={event_id} in dictionary v{}", dict.version),
            });
        }
    }

    DecodeReport {
        header: Some(header),
        records,
        dict_mismatch,
        truncated,
        truncated_reason,
        bytes_consumed: offset,
    }
}

/// Byte-size comparison between plain-text and compact binary encodings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SizeComparison {
    pub text_bytes: usize,
    pub binary_bytes: usize,
    pub saved_bytes: isize,
    pub ratio: f64,
}

/// Compares encoded byte sizes of the same event stream in text vs binary form.
pub fn compare_text_vs_binary(dict: &EventDictionary, events: &[CompactEvent]) -> SizeComparison {
    let text_bytes = encode_text_stream(dict, events).len();
    let binary_bytes = encode_stream(&dict.header(), events).len();
    let saved_bytes = text_bytes as isize - binary_bytes as isize;
    let ratio = if text_bytes == 0 {
        1.0
    } else {
        binary_bytes as f64 / text_bytes as f64
    };
    SizeComparison {
        text_bytes,
        binary_bytes,
        saved_bytes,
        ratio,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_dict() -> EventDictionary {
        EventDictionary::new(
            1,
            0xDEAD_BEEF_CAFE_0001,
            [
                EventSchema {
                    id: 1,
                    name: "frame_done".to_string(),
                    format: "frame {} took {} us".to_string(),
                    arg_count: 2,
                },
                EventSchema {
                    id: 2,
                    name: "dma_flush".to_string(),
                    format: "dma flushed {} bytes in {} us".to_string(),
                    arg_count: 2,
                },
            ],
        )
    }

    fn sample_events() -> Vec<CompactEvent> {
        vec![
            CompactEvent {
                timestamp_us: 1000,
                event_id: 1,
                args: vec![1, 420],
            },
            CompactEvent {
                timestamp_us: 2500,
                event_id: 2,
                args: vec![4096, 180],
            },
            CompactEvent {
                timestamp_us: 4000,
                event_id: 1,
                args: vec![2, 390],
            },
        ]
    }

    #[test]
    fn roundtrip_preserves_order_and_timestamps() {
        let dict = sample_dict();
        let events = sample_events();
        let bytes = encode_stream(&dict.header(), &events);
        let report = decode_stream(&bytes, &dict);

        assert!(report.dict_mismatch.is_none());
        assert!(!report.truncated);
        assert_eq!(report.bytes_consumed, bytes.len());
        assert_eq!(report.records.len(), 3);

        let timestamps: Vec<u64> = report.records.iter().map(|r| r.timestamp_us()).collect();
        assert_eq!(timestamps, vec![1000, 2500, 4000]);

        match &report.records[0] {
            DecodedRecord::Decoded { name, message, .. } => {
                assert_eq!(name, "frame_done");
                assert_eq!(message, "frame 1 took 420 us");
            }
            other => panic!("expected Decoded, got {other:?}"),
        }
    }

    #[test]
    fn unknown_event_is_preserved_with_reason() {
        let dict = sample_dict();
        let mut events = sample_events();
        events.insert(
            1,
            CompactEvent {
                timestamp_us: 1500,
                event_id: 99,
                args: vec![7],
            },
        );
        let bytes = encode_stream(&dict.header(), &events);
        let report = decode_stream(&bytes, &dict);

        assert!(!report.truncated);
        assert_eq!(report.records.len(), 4);
        let timestamps: Vec<u64> = report.records.iter().map(|r| r.timestamp_us()).collect();
        assert_eq!(timestamps, vec![1000, 1500, 2500, 4000]);

        match &report.records[1] {
            DecodedRecord::UnknownEvent {
                event_id,
                args,
                reason,
                ..
            } => {
                assert_eq!(*event_id, 99);
                assert_eq!(args, &vec![7]);
                assert!(reason.contains("99"));
            }
            other => panic!("expected UnknownEvent, got {other:?}"),
        }
    }

    #[test]
    fn dictionary_version_mismatch_preserves_raw_records() {
        let producer = sample_dict();
        let consumer = EventDictionary::new(2, 0xDEAD_BEEF_CAFE_0002, []);
        let events = sample_events();
        let bytes = encode_stream(&producer.header(), &events);
        let report = decode_stream(&bytes, &consumer);

        assert!(report.dict_mismatch.is_some());
        assert!(!report.truncated);
        assert_eq!(report.records.len(), 3);
        let timestamps: Vec<u64> = report.records.iter().map(|r| r.timestamp_us()).collect();
        assert_eq!(timestamps, vec![1000, 2500, 4000]);

        for rec in &report.records {
            assert!(matches!(rec, DecodedRecord::VersionMismatch { .. }));
        }
    }

    #[test]
    fn truncated_stream_keeps_preceding_records() {
        let dict = sample_dict();
        let events = sample_events();
        let mut bytes = encode_stream(&dict.header(), &events);
        // Cut off the last 5 bytes in the middle of the third record's arguments.
        bytes.truncate(bytes.len() - 5);

        let report = decode_stream(&bytes, &dict);
        assert!(report.truncated);
        assert!(report.truncated_reason.is_some());
        assert_eq!(report.records.len(), 2);
        let timestamps: Vec<u64> = report.records.iter().map(|r| r.timestamp_us()).collect();
        assert_eq!(timestamps, vec![1000, 2500]);
    }

    #[test]
    fn binary_is_smaller_than_text_for_same_stream() {
        let dict = sample_dict();
        let events = sample_events();
        let cmp = compare_text_vs_binary(&dict, &events);
        assert!(
            cmp.binary_bytes < cmp.text_bytes,
            "expected binary ({}) < text ({})",
            cmp.binary_bytes,
            cmp.text_bytes
        );
        assert!(cmp.saved_bytes > 0);
        assert!(cmp.ratio < 1.0);
    }
}
