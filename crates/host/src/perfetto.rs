//! Export RavomIO frame trace CSV logs (#27) as Perfetto-readable Trace Event JSON.
//!
//! Maps pipeline stages into separate tracks (`Input`, `CPU Draw`, `DMA`, `Panel`) while
//! preserving cross-track `frame_id`, overlapping intervals, and missing/dropped sample notes.
//! Missing pair endpoints are emitted as instant events rather than fabricating durations.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

/// Track IDs used in the exported Perfetto Trace Event JSON.
pub const TRACK_INPUT: u32 = 1;
pub const TRACK_CPU_DRAW: u32 = 2;
pub const TRACK_DMA: u32 = 3;
pub const TRACK_PANEL: u32 = 4;

/// Origin of the captured trace events (keeps host simulation distinct from board captures).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TraceSource {
    #[default]
    HostSim,
    Board,
}

impl TraceSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostSim => "host-sim",
            Self::Board => "board",
        }
    }
}

/// Pipeline stages matching `ravomio-ui::trace::TraceStage` CSV names from #27.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostTraceStage {
    InputStart,
    InputEnd,
    DrawStart,
    DrawEnd,
    DmaWaitStart,
    DmaWaitEnd,
    Submit,
    TransferComplete,
    PanelVisible,
}

impl HostTraceStage {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "input_start" => Some(Self::InputStart),
            "input_end" => Some(Self::InputEnd),
            "draw_start" => Some(Self::DrawStart),
            "draw_end" => Some(Self::DrawEnd),
            "dma_wait_start" => Some(Self::DmaWaitStart),
            "dma_wait_end" => Some(Self::DmaWaitEnd),
            "submit" => Some(Self::Submit),
            "transfer_complete" => Some(Self::TransferComplete),
            "panel_visible" => Some(Self::PanelVisible),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InputStart => "input_start",
            Self::InputEnd => "input_end",
            Self::DrawStart => "draw_start",
            Self::DrawEnd => "draw_end",
            Self::DmaWaitStart => "dma_wait_start",
            Self::DmaWaitEnd => "dma_wait_end",
            Self::Submit => "submit",
            Self::TransferComplete => "transfer_complete",
            Self::PanelVisible => "panel_visible",
        }
    }

    pub const fn track_id(self) -> u32 {
        match self {
            Self::InputStart | Self::InputEnd => TRACK_INPUT,
            Self::DrawStart | Self::DrawEnd => TRACK_CPU_DRAW,
            Self::DmaWaitStart | Self::DmaWaitEnd => TRACK_DMA,
            Self::Submit | Self::TransferComplete | Self::PanelVisible => TRACK_PANEL,
        }
    }
}

/// A single trace event parsed from #27 CSV output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostTraceEvent {
    pub frame_id: u32,
    pub stage: HostTraceStage,
    pub timestamp_us: u64,
    pub arg: u32,
}

/// Error returned when parsing a #27 CSV trace log fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceParseError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for TraceParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "trace csv line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for TraceParseError {}

/// Parses the CSV format emitted by `FrameTraceBuffer::export_csv` (#27).
pub fn parse_trace_csv(csv: &str) -> Result<Vec<HostTraceEvent>, TraceParseError> {
    let mut events = Vec::new();
    for (idx, raw_line) in csv.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "frame_id,stage,timestamp_us,arg" {
            continue;
        }
        let mut parts = line.split(',');
        let (Some(frame_s), Some(stage_s), Some(ts_s), Some(arg_s), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(TraceParseError {
                line: line_no,
                message: format!("expected 4 columns, got `{line}`"),
            });
        };

        let frame_id = frame_s.trim().parse::<u32>().map_err(|_| TraceParseError {
            line: line_no,
            message: format!("invalid frame_id `{frame_s}`"),
        })?;
        let stage = HostTraceStage::parse(stage_s.trim()).ok_or_else(|| TraceParseError {
            line: line_no,
            message: format!("unknown stage `{stage_s}`"),
        })?;
        let timestamp_us = ts_s.trim().parse::<u64>().map_err(|_| TraceParseError {
            line: line_no,
            message: format!("invalid timestamp_us `{ts_s}`"),
        })?;
        let arg = arg_s.trim().parse::<u32>().map_err(|_| TraceParseError {
            line: line_no,
            message: format!("invalid arg `{arg_s}`"),
        })?;

        events.push(HostTraceEvent {
            frame_id,
            stage,
            timestamp_us,
            arg,
        });
    }
    Ok(events)
}

/// Export configuration for [`export_perfetto_json`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerfettoExportOptions {
    pub source: TraceSource,
    pub dropped_samples: u32,
    pub pid: u32,
}

impl Default for PerfettoExportOptions {
    fn default() -> Self {
        Self {
            source: TraceSource::HostSim,
            dropped_samples: 0,
            pid: 1,
        }
    }
}

/// Summary statistics for an exported Perfetto trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PerfettoExportReport {
    pub event_count: usize,
    pub paired_slices: usize,
    pub missing_pairs: usize,
    pub dropped_samples: u32,
    pub overlap_frames: usize,
}

#[derive(Default)]
struct FrameSlots {
    input_start: Option<HostTraceEvent>,
    input_end: Option<HostTraceEvent>,
    draw_start: Option<HostTraceEvent>,
    draw_end: Option<HostTraceEvent>,
    dma_start: Option<HostTraceEvent>,
    dma_end: Option<HostTraceEvent>,
    points: Vec<HostTraceEvent>,
}

fn intervals_overlap(a0: u64, a1: u64, b0: u64, b1: u64) -> bool {
    let start = a0.max(b0);
    let end = a1.min(b1);
    end > start
}

struct TraceWriter {
    out: String,
    first: bool,
    pid: u32,
    report: PerfettoExportReport,
}

impl TraceWriter {
    fn new(pid: u32, event_count: usize, dropped_samples: u32) -> Self {
        Self {
            out: String::from(r#"{"traceEvents":["#),
            first: true,
            pid,
            report: PerfettoExportReport {
                event_count,
                dropped_samples,
                ..PerfettoExportReport::default()
            },
        }
    }

    fn sep(&mut self) {
        if !self.first {
            self.out.push(',');
        }
        self.first = false;
    }

    fn metadata_track(&mut self, tid: u32, name: &str) {
        self.sep();
        let _ = write!(
            self.out,
            r#"{{"name":"thread_name","ph":"M","pid":{},"tid":{tid},"args":{{"name":"{name}"}}}}"#,
            self.pid
        );
    }

    fn pair_or_instant(
        &mut self,
        tid: u32,
        slice_name: &str,
        frame_id: u32,
        start: Option<HostTraceEvent>,
        end: Option<HostTraceEvent>,
    ) {
        match (start, end) {
            (Some(s), Some(e)) if e.timestamp_us >= s.timestamp_us => {
                self.sep();
                let _ = write!(
                    self.out,
                    r#"{{"name":"{slice_name}","cat":"frame","ph":"B","ts":{},"pid":{},"tid":{tid},"args":{{"frame_id":{frame_id},"arg":{},"missing_pair":false}}}}"#,
                    s.timestamp_us, self.pid, s.arg
                );
                let _ = write!(
                    self.out,
                    r#",{{"name":"{slice_name}","cat":"frame","ph":"E","ts":{},"pid":{},"tid":{tid},"args":{{"frame_id":{frame_id},"arg":{},"missing_pair":false}}}}"#,
                    e.timestamp_us, self.pid, e.arg
                );
                self.report.paired_slices += 1;
            }
            (s_opt, e_opt) => {
                for ev in [s_opt, e_opt].into_iter().flatten() {
                    self.sep();
                    let _ = write!(
                        self.out,
                        r#"{{"name":"{}","cat":"frame","ph":"i","s":"t","ts":{},"pid":{},"tid":{tid},"args":{{"frame_id":{frame_id},"arg":{},"missing_pair":true}}}}"#,
                        ev.stage.as_str(),
                        ev.timestamp_us,
                        self.pid,
                        ev.arg
                    );
                    self.report.missing_pairs += 1;
                }
            }
        }
    }

    fn finish(mut self, source: TraceSource) -> (String, PerfettoExportReport) {
        let _ = write!(
            self.out,
            r#"],"displayTimeUnit":"ns","otherData":{{"source":"{}","timestamp_unit":"us","dropped_samples":{},"missing_pairs":{},"overlap_frames":{}}}}}"#,
            source.as_str(),
            self.report.dropped_samples,
            self.report.missing_pairs,
            self.report.overlap_frames
        );
        (self.out, self.report)
    }
}

/// Converts parsed #27 trace events into Perfetto-readable Trace Event JSON.
///
/// Timestamps (`ts`) are in microseconds per the Chrome/Perfetto Trace Event JSON spec.
pub fn export_perfetto_json(
    events: &[HostTraceEvent],
    options: PerfettoExportOptions,
) -> (String, PerfettoExportReport) {
    let mut frames: BTreeMap<u32, FrameSlots> = BTreeMap::new();
    for &ev in events {
        let slot = frames.entry(ev.frame_id).or_default();
        match ev.stage {
            HostTraceStage::InputStart => slot.input_start = Some(ev),
            HostTraceStage::InputEnd => slot.input_end = Some(ev),
            HostTraceStage::DrawStart => slot.draw_start = Some(ev),
            HostTraceStage::DrawEnd => slot.draw_end = Some(ev),
            HostTraceStage::DmaWaitStart => slot.dma_start = Some(ev),
            HostTraceStage::DmaWaitEnd => slot.dma_end = Some(ev),
            HostTraceStage::Submit
            | HostTraceStage::TransferComplete
            | HostTraceStage::PanelVisible => slot.points.push(ev),
        }
    }

    let mut w = TraceWriter::new(options.pid, events.len(), options.dropped_samples);
    w.metadata_track(TRACK_INPUT, "Input");
    w.metadata_track(TRACK_CPU_DRAW, "CPU Draw");
    w.metadata_track(TRACK_DMA, "DMA");
    w.metadata_track(TRACK_PANEL, "Panel");

    for (frame_id, slot) in &frames {
        if let (Some(d0), Some(d1), Some(m0), Some(m1)) = (
            slot.draw_start,
            slot.draw_end,
            slot.dma_start,
            slot.dma_end,
        ) && intervals_overlap(
            d0.timestamp_us,
            d1.timestamp_us,
            m0.timestamp_us,
            m1.timestamp_us,
        ) {
            w.report.overlap_frames += 1;
        }

        w.pair_or_instant(TRACK_INPUT, "input", *frame_id, slot.input_start, slot.input_end);
        w.pair_or_instant(TRACK_CPU_DRAW, "cpu_draw", *frame_id, slot.draw_start, slot.draw_end);
        w.pair_or_instant(TRACK_DMA, "dma_wait", *frame_id, slot.dma_start, slot.dma_end);

        for ev in &slot.points {
            w.sep();
            let _ = write!(
                w.out,
                r#"{{"name":"{}","cat":"panel","ph":"i","s":"t","ts":{},"pid":{},"tid":{TRACK_PANEL},"args":{{"frame_id":{frame_id},"arg":{}}}}}"#,
                ev.stage.as_str(),
                ev.timestamp_us,
                w.pid,
                ev.arg
            );
        }
    }

    w.finish(options.source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_export_overlapping_and_missing_samples() {
        let csv = "\
frame_id,stage,timestamp_us,arg
7,input_start,0,0
7,input_end,100,0
7,draw_start,100,0
7,dma_wait_start,400,64
7,draw_end,600,0
7,submit,650,0
7,dma_wait_end,900,64
7,transfer_complete,900,0
7,panel_visible,1200,0
8,draw_start,1300,0
8,dma_wait_end,1500,32
";
        let events = parse_trace_csv(csv).expect("valid csv");
        assert_eq!(events.len(), 11);

        let (json, report) = export_perfetto_json(
            &events,
            PerfettoExportOptions {
                source: TraceSource::HostSim,
                dropped_samples: 2,
                pid: 1,
            },
        );

        assert_eq!(report.event_count, 11);
        assert_eq!(report.paired_slices, 3);
        assert_eq!(report.missing_pairs, 2);
        assert_eq!(report.dropped_samples, 2);
        assert_eq!(report.overlap_frames, 1);

        // Separate tracks present
        assert!(json.contains(r#""tid":1,"args":{"name":"Input"}"#));
        assert!(json.contains(r#""tid":2,"args":{"name":"CPU Draw"}"#));
        assert!(json.contains(r#""tid":3,"args":{"name":"DMA"}"#));
        assert!(json.contains(r#""tid":4,"args":{"name":"Panel"}"#));

        // Paired B/E slices for frame 7 keep frame_id and timestamps in us
        assert!(json.contains(r#""name":"cpu_draw","cat":"frame","ph":"B","ts":100,"pid":1,"tid":2,"args":{"frame_id":7,"arg":0,"missing_pair":false}"#));
        assert!(json.contains(r#""name":"dma_wait","cat":"frame","ph":"E","ts":900,"pid":1,"tid":3,"args":{"frame_id":7,"arg":64,"missing_pair":false}"#));

        // Missing endpoints for frame 8 are emitted as instant events, never fabricated durations
        assert!(json.contains(r#""name":"draw_start","cat":"frame","ph":"i","s":"t","ts":1300,"pid":1,"tid":2,"args":{"frame_id":8,"arg":0,"missing_pair":true}"#));
        assert!(json.contains(r#""name":"dma_wait_end","cat":"frame","ph":"i","s":"t","ts":1500,"pid":1,"tid":3,"args":{"frame_id":8,"arg":32,"missing_pair":true}"#));
        assert!(!json.contains(r#""dur":"#));

        // Metadata records source, unit, dropped samples, missing pairs, overlap
        assert!(json.contains(r#""source":"host-sim""#));
        assert!(json.contains(r#""timestamp_unit":"us""#));
        assert!(json.contains(r#""dropped_samples":2"#));
        assert!(json.contains(r#""missing_pairs":2"#));
        assert!(json.contains(r#""overlap_frames":1"#));
    }

    #[test]
    fn parse_csv_rejects_invalid_row() {
        let err = parse_trace_csv("7,bogus_stage,100,0\n").unwrap_err();
        assert_eq!(err.line, 1);
        assert!(err.to_string().contains("unknown stage"));
    }
}
