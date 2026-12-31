//! Logic-analyzer CSV parser for separating SPI inter-transaction gaps from active clock transfer.
//!
//! Designed for `#![no_std]` zero-heap analysis of 3-wire/4-wire ST7789 captures using `SCK` and
//! `DC` to classify command, pixel, and idle segments. In CS-less mode, `CS` is optional and is
//! never required as the sole transaction delimiter.

/// A single decoded logic-analyzer sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpiLineSample {
    /// Sample timestamp in nanoseconds (monotonically non-decreasing).
    pub timestamp_ns: u64,
    /// `SCK` clock line state.
    pub sck_high: bool,
    /// `DC` (Data/Command) line state (`false` = command, `true` = pixel/data).
    pub dc_high: bool,
    /// Optional `CS` active state (ignored as sole delimiter in CS-less mode).
    pub cs_active: Option<bool>,
}

/// Classification of an SPI capture interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpiSegmentKind {
    /// Clocking with `DC` low (command / address window setup).
    Command,
    /// Clocking with `DC` high (pixel payload transfer).
    Pixel,
    /// Clock idle interval between active bursts.
    Idle,
}

/// Summary statistics produced by [`analyze_logic_csv`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpiGapSummary {
    /// Total elapsed capture duration in nanoseconds.
    pub total_duration_ns: u64,
    /// Active clocking duration with `DC` low (command phase).
    pub cmd_clock_ns: u64,
    /// Active clocking duration with `DC` high (pixel phase).
    pub pixel_clock_ns: u64,
    /// Total active clocking duration (`cmd_clock_ns + pixel_clock_ns`).
    pub active_clock_ns: u64,
    /// Total idle gap duration (intervals without SCK edges lasting `>= gap_threshold_ns`).
    pub idle_gap_ns: u64,
    /// Longest single idle gap in nanoseconds.
    pub max_gap_ns: u64,
    /// Number of observed command-to-pixel transfer windows.
    pub window_count: u32,
    /// Whether the capture appears truncated or ended abnormally.
    pub incomplete: bool,
    /// Optional capture sample rate in Hz (for real-board logs).
    pub sample_rate_hz: Option<u64>,
}

impl SpiGapSummary {
    /// Active clock ratio in permille (`0..=1000`).
    #[must_use]
    pub const fn active_clock_ratio_permille(&self) -> u16 {
        if self.total_duration_ns == 0 {
            return 0;
        }
        let ratio = (self.active_clock_ns as u128 * 1000) / self.total_duration_ns as u128;
        if ratio > 1000 { 1000 } else { ratio as u16 }
    }

    /// Average non-pixel overhead (command clock + idle gaps) per observed window in nanoseconds.
    #[must_use]
    pub const fn avg_window_overhead_ns(&self) -> u64 {
        if self.window_count == 0 {
            return 0;
        }
        (self.cmd_clock_ns + self.idle_gap_ns) / self.window_count as u64
    }
}

/// Errors returned while parsing a logic-analyzer CSV capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpiProfError {
    /// No valid sample rows were found.
    Empty,
    /// A sample row could not be parsed.
    InvalidLine,
    /// Sample timestamps went backwards.
    NonMonotonicTimestamp,
}

fn parse_bit(token: &str) -> Result<bool, SpiProfError> {
    match token.trim() {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(SpiProfError::InvalidLine),
    }
}

/// Parse a single CSV sample row: `timestamp_ns,sck,dc` or `timestamp_ns,sck,dc,cs`.
pub fn parse_logic_csv_line(line: &str) -> Result<SpiLineSample, SpiProfError> {
    let mut parts = line.split(',');
    let ts_str = parts.next().ok_or(SpiProfError::InvalidLine)?.trim();
    let sck_str = parts.next().ok_or(SpiProfError::InvalidLine)?;
    let dc_str = parts.next().ok_or(SpiProfError::InvalidLine)?;
    let cs_active = match parts.next() {
        Some(cs_str) => {
            if parts.next().is_some() {
                return Err(SpiProfError::InvalidLine);
            }
            let t = cs_str.trim();
            if t.is_empty() {
                None
            } else {
                Some(parse_bit(t)?)
            }
        }
        None => None,
    };

    let timestamp_ns = ts_str
        .parse::<u64>()
        .map_err(|_| SpiProfError::InvalidLine)?;
    let sck_high = parse_bit(sck_str)?;
    let dc_high = parse_bit(dc_str)?;

    Ok(SpiLineSample {
        timestamp_ns,
        sck_high,
        dc_high,
        cs_active,
    })
}

fn is_header_or_comment(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic())
}

/// Analyze a logic-analyzer CSV capture into active clock, gap, and window-overhead metrics.
///
/// `gap_threshold_ns` specifies the minimum duration without `SCK` edges that counts as an
/// inter-transaction idle gap rather than a normal intra-byte half-cycle.
///
/// Malformed trailing lines or captures ending mid-pixel-transfer mark `incomplete = true`.
pub fn analyze_logic_csv(
    csv: &str,
    gap_threshold_ns: u64,
    sample_rate_hz: Option<u64>,
) -> Result<SpiGapSummary, SpiProfError> {
    let mut prev: Option<SpiLineSample> = None;
    let mut first_ts: Option<u64> = None;
    let mut last_ts: u64 = 0;

    let mut cmd_clock_ns: u64 = 0;
    let mut pixel_clock_ns: u64 = 0;
    let mut idle_gap_ns: u64 = 0;
    let mut max_gap_ns: u64 = 0;
    let mut window_count: u32 = 0;
    let mut incomplete = false;
    let mut saw_pixel_in_window = false;
    let mut saw_trailing_edge = false;

    for raw_line in csv.lines() {
        let trimmed = raw_line.trim();
        if is_header_or_comment(trimmed) {
            continue;
        }

        let sample = match parse_logic_csv_line(trimmed) {
            Ok(s) => s,
            Err(_) => {
                // Treat a truncated/corrupted line after at least one valid sample as incomplete.
                if prev.is_some() {
                    incomplete = true;
                    break;
                }
                return Err(SpiProfError::InvalidLine);
            }
        };

        if let Some(p) = prev {
            if sample.timestamp_ns < p.timestamp_ns {
                return Err(SpiProfError::NonMonotonicTimestamp);
            }
            let dt = sample.timestamp_ns - p.timestamp_ns;
            let sck_edge = sample.sck_high != p.sck_high;

            if dt >= gap_threshold_ns && !sck_edge {
                idle_gap_ns = idle_gap_ns.saturating_add(dt);
                if dt > max_gap_ns {
                    max_gap_ns = dt;
                }
                saw_trailing_edge = false;
            } else if dt >= gap_threshold_ns {
                // Long quiet period ended by an SCK edge.
                idle_gap_ns = idle_gap_ns.saturating_add(dt);
                if dt > max_gap_ns {
                    max_gap_ns = dt;
                }
                saw_trailing_edge = true;
            } else if p.dc_high {
                pixel_clock_ns = pixel_clock_ns.saturating_add(dt);
                saw_trailing_edge = sck_edge;
            } else {
                cmd_clock_ns = cmd_clock_ns.saturating_add(dt);
                saw_trailing_edge = sck_edge;
            }

            if !p.dc_high && sample.dc_high && !saw_pixel_in_window {
                window_count = window_count.saturating_add(1);
                saw_pixel_in_window = true;
            } else if p.dc_high && !sample.dc_high {
                saw_pixel_in_window = false;
            }
        } else {
            first_ts = Some(sample.timestamp_ns);
        }

        last_ts = sample.timestamp_ns;
        prev = Some(sample);
    }

    let start_ts = first_ts.ok_or(SpiProfError::Empty)?;
    if let Some(last) = prev
        && (last.dc_high || saw_trailing_edge)
    {
        incomplete = true;
    }

    let total_duration_ns = last_ts.saturating_sub(start_ts);
    let active_clock_ns = cmd_clock_ns.saturating_add(pixel_clock_ns);

    Ok(SpiGapSummary {
        total_duration_ns,
        cmd_clock_ns,
        pixel_clock_ns,
        active_clock_ns,
        idle_gap_ns,
        max_gap_ns,
        window_count,
        incomplete,
        sample_rate_hz,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_trace_measures_ratio_max_gap_and_window_overhead() {
        // CS-less 3-column CSV: timestamp_ns,sck,dc
        // Window 1: cmd (0..20ns), pixel (20..80ns), gap (80..280ns = 200ns)
        // Window 2: cmd (280..300ns), pixel (300..360ns), end idle (360..400ns)
        let csv = "\
# synthetic ST7789 CS-less capture
timestamp_ns,sck,dc
0,0,0
10,1,0
20,0,1
30,1,1
40,0,1
50,1,1
60,0,1
70,1,1
80,0,0
280,0,0
290,1,0
300,0,1
310,1,1
320,0,1
330,1,1
340,0,1
350,1,1
360,0,0
400,0,0
";
        let summary = analyze_logic_csv(csv, 100, Some(100_000_000)).expect("parse csv");
        assert_eq!(summary.total_duration_ns, 400);
        assert_eq!(summary.cmd_clock_ns, 80); // 0..20 + 280..300 + 360..400
        assert_eq!(summary.pixel_clock_ns, 120); // 20..80 + 300..360
        assert_eq!(summary.active_clock_ns, 200);
        assert_eq!(summary.idle_gap_ns, 200);
        assert_eq!(summary.max_gap_ns, 200);
        assert_eq!(summary.window_count, 2);
        assert_eq!(summary.active_clock_ratio_permille(), 500);
        assert_eq!(summary.avg_window_overhead_ns(), 140); // (80 + 200) / 2
        assert!(!summary.incomplete);
        assert_eq!(summary.sample_rate_hz, Some(100_000_000));
    }

    #[test]
    fn truncated_capture_is_marked_incomplete() {
        let csv = "\
timestamp_ns,sck,dc,cs
0,0,0,1
10,1,0,1
20,0,1,1
30,1,1
";
        let summary = analyze_logic_csv(csv, 100, None).expect("partial parse");
        assert!(summary.incomplete);
        assert_eq!(summary.window_count, 1);
    }

    #[test]
    fn corrupt_trailing_line_marks_incomplete() {
        let csv = "\
timestamp_ns,sck,dc
0,0,0
10,1,0
20,0,0
30,1
";
        let summary = analyze_logic_csv(csv, 100, None).expect("partial parse");
        assert!(summary.incomplete);
        assert_eq!(summary.total_duration_ns, 20);
    }

    #[test]
    fn non_monotonic_timestamp_returns_error() {
        let csv = "\
timestamp_ns,sck,dc
10,0,0
5,1,0
";
        assert_eq!(
            analyze_logic_csv(csv, 100, None),
            Err(SpiProfError::NonMonotonicTimestamp)
        );
    }
}
