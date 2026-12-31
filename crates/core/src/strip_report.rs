use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// Distinguishes host-side theoretical/simulated estimates from on-board measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DataSource {
    Simulated,
    Measured,
}

/// Buffering mode evaluated in a strip report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BufferMode {
    Single,
    Double,
}

impl BufferMode {
    pub const fn buffer_count(self) -> usize {
        match self {
            Self::Single => 1,
            Self::Double => 2,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Double => "double",
        }
    }
}

/// Input parameters for generating a board strip-height and buffer recommendation report.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct StripReportInput {
    pub width: u16,
    pub height: u16,
    pub bytes_per_pixel: u8,
    pub ram_budget_bytes: usize,
    pub alignment_bytes: usize,
    pub spi_clock_hz: u32,
    pub data_source: DataSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_note: Option<String>,
}

/// A single candidate `(mode, strip_rows)` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct StripCandidate {
    pub mode: BufferMode,
    pub strip_rows: u16,
    pub strip_count: u16,
    pub last_strip_rows: u16,
    pub bytes_per_buffer: usize,
    pub total_buffer_bytes: usize,
    pub last_strip_bytes: usize,
    pub full_frame_bytes: usize,
    pub theory_frame_transfer_us: u64,
    pub theory_strip_transfer_us: u64,
    pub recommended: bool,
    pub reason: String,
}

/// Versioned report recommending strip height and single/double buffer combinations.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct StripReport {
    pub schema_version: u32,
    pub input: StripReportInput,
    pub row_bytes: usize,
    pub aligned_row_bytes: usize,
    pub horizontal_split_required: bool,
    pub note: String,
    pub candidates: Vec<StripCandidate>,
}

const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

fn transfer_time_us(bytes: usize, spi_clock_hz: u32) -> u64 {
    let bits = (bytes as u128) * 8;
    let hz = spi_clock_hz as u128;
    // Ceiling division so non-zero payloads never report 0 us.
    bits.saturating_mul(1_000_000).div_ceil(hz) as u64
}

/// Generates a strip-height and buffer combination report for the given display and RAM constraints.
///
/// When `ram_budget_bytes` is smaller than one aligned row, `horizontal_split_required` is set to
/// `true` and `candidates` is empty with an explicit explanation in `note`.
pub fn generate_strip_report(input: &StripReportInput) -> Result<StripReport> {
    ensure!(input.width > 0, "width must be positive");
    ensure!(input.height > 0, "height must be positive");
    ensure!(
        input.bytes_per_pixel > 0,
        "bytes_per_pixel must be positive"
    );
    ensure!(
        input.ram_budget_bytes > 0,
        "ram_budget_bytes must be positive"
    );
    ensure!(
        input.alignment_bytes > 0 && input.alignment_bytes.is_power_of_two(),
        "alignment_bytes must be a positive power of two"
    );
    ensure!(input.spi_clock_hz > 0, "spi_clock_hz must be positive");

    let row_bytes = (input.width as usize) * (input.bytes_per_pixel as usize);
    let aligned_row_bytes = align_up(row_bytes, input.alignment_bytes);
    let full_frame_bytes = row_bytes * (input.height as usize);
    let source_label = match input.data_source {
        DataSource::Simulated => "host-simulated / theoretical lower bound",
        DataSource::Measured => "on-board measured",
    };

    if input.ram_budget_bytes < aligned_row_bytes {
        return Ok(StripReport {
            schema_version: 1,
            input: input.clone(),
            row_bytes,
            aligned_row_bytes,
            horizontal_split_required: true,
            note: format!(
                "RAM budget ({} B) is smaller than 1 aligned row ({} B, raw {} B); \
                 horizontal tiling/splitting is required. Source: {}.",
                input.ram_budget_bytes, aligned_row_bytes, row_bytes, source_label
            ),
            candidates: Vec::new(),
        });
    }

    let theory_frame_transfer_us = transfer_time_us(full_frame_bytes, input.spi_clock_hz);
    let mut candidates = Vec::new();

    for mode in [BufferMode::Single, BufferMode::Double] {
        let count = mode.buffer_count();
        let max_per_buf = input.ram_budget_bytes / count;
        let max_rows = (max_per_buf / row_bytes).min(input.height as usize) as u16;
        if max_rows == 0 {
            continue;
        }

        // Collect a compact, explainable set of candidate heights fitting the budget.
        let mut heights = Vec::new();
        for h in [1u16, 4, 8, 12, 16, 20, 24, 30, 32, 40, 48, 60, 64, 80, 120] {
            if h <= max_rows {
                heights.push(h);
            }
        }
        if !heights.contains(&max_rows) {
            heights.push(max_rows);
        }
        heights.sort_unstable();
        heights.dedup();

        for strip_rows in heights {
            let raw_strip_bytes = row_bytes * (strip_rows as usize);
            let bytes_per_buffer = align_up(raw_strip_bytes, input.alignment_bytes);
            let total_buffer_bytes = bytes_per_buffer * count;
            if total_buffer_bytes > input.ram_budget_bytes {
                continue;
            }
            let strip_count = input.height.div_ceil(strip_rows);
            let rem = input.height % strip_rows;
            let last_strip_rows = if rem == 0 { strip_rows } else { rem };
            let last_strip_bytes = row_bytes * (last_strip_rows as usize);
            let theory_strip_transfer_us = transfer_time_us(raw_strip_bytes, input.spi_clock_hz);

            candidates.push(StripCandidate {
                mode,
                strip_rows,
                strip_count,
                last_strip_rows,
                bytes_per_buffer,
                total_buffer_bytes,
                last_strip_bytes,
                full_frame_bytes,
                theory_frame_transfer_us,
                theory_strip_transfer_us,
                recommended: false,
                reason: String::new(),
            });
        }
    }

    // Prefer the largest double-buffered candidate (overlap CPU/DMA); fall back to largest single.
    let best_idx = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.mode == BufferMode::Double)
        .max_by_key(|(_, c)| (c.strip_rows, usize::MAX - c.strip_count as usize))
        .or_else(|| {
            candidates
                .iter()
                .enumerate()
                .max_by_key(|(_, c)| (c.strip_rows, usize::MAX - c.strip_count as usize))
        })
        .map(|(i, _)| i);

    if let Some(idx) = best_idx {
        let c = &mut candidates[idx];
        c.recommended = true;
        c.reason = match c.mode {
            BufferMode::Double => format!(
                "largest double-buffered strip ({} rows) within {} B budget for DMA/CPU overlap",
                c.strip_rows, input.ram_budget_bytes
            ),
            BufferMode::Single => format!(
                "double-buffer does not fit; largest single-buffered strip ({} rows) within {} B budget",
                c.strip_rows, input.ram_budget_bytes
            ),
        };
    }

    let note = if let Some(cal) = &input.calibration_note {
        format!("Source: {}. Calibration: {}.", source_label, cal)
    } else {
        format!("Source: {}.", source_label)
    };

    Ok(StripReport {
        schema_version: 1,
        input: input.clone(),
        row_bytes,
        aligned_row_bytes,
        horizontal_split_required: false,
        note,
        candidates,
    })
}

/// Formats a `StripReport` as a compact human-readable table.
pub fn format_strip_report_text(report: &StripReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Strip report: {}x{} @ {} B/px, budget {} B, align {} B, SPI {} Hz\n",
        report.input.width,
        report.input.height,
        report.input.bytes_per_pixel,
        report.input.ram_budget_bytes,
        report.input.alignment_bytes,
        report.input.spi_clock_hz
    ));
    out.push_str(&format!(
        "Row bytes: {} B (aligned: {} B)\n{}\n",
        report.row_bytes, report.aligned_row_bytes, report.note
    ));
    if report.horizontal_split_required {
        return out;
    }
    out.push_str("mode    rows  strips  last_rows  buf_B   total_B  last_B  strip_us  frame_us  rec\n");
    for c in &report.candidates {
        let rec = if c.recommended { "*" } else { "" };
        out.push_str(&format!(
            "{:<6}  {:>4}  {:>6}  {:>9}  {:>6}  {:>7}  {:>6}  {:>8}  {:>8}  {}\n",
            c.mode.as_str(),
            c.strip_rows,
            c.strip_count,
            c.last_strip_rows,
            c.bytes_per_buffer,
            c.total_buffer_bytes,
            c.last_strip_bytes,
            c.theory_strip_transfer_us,
            c.theory_frame_transfer_us,
            rec
        ));
    }
    if let Some(best) = report.candidates.iter().find(|c| c.recommended) {
        out.push_str(&format!("Recommended: {}\n", best.reason));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input(width: u16, height: u16, ram_budget_bytes: usize) -> StripReportInput {
        StripReportInput {
            width,
            height,
            bytes_per_pixel: 2,
            ram_budget_bytes,
            alignment_bytes: 4,
            spi_clock_hz: 40_000_000,
            data_source: DataSource::Simulated,
            calibration_note: None,
        }
    }

    #[test]
    fn report_284x240_and_240x240_produce_candidates_and_recommendation() {
        for (w, h) in [(284, 240), (240, 240)] {
            let report = generate_strip_report(&sample_input(w, h, 32 * 1024)).unwrap();
            assert!(!report.horizontal_split_required);
            assert!(!report.candidates.is_empty());
            assert_eq!(report.row_bytes, w as usize * 2);
            let rec_count = report.candidates.iter().filter(|c| c.recommended).count();
            assert_eq!(rec_count, 1);
            let rec = report.candidates.iter().find(|c| c.recommended).unwrap();
            assert_eq!(rec.mode, BufferMode::Double);
            assert!(rec.total_buffer_bytes <= 32 * 1024);
            assert!(rec.theory_frame_transfer_us > 0);
            let text = format_strip_report_text(&report);
            assert!(text.contains(&format!("{w}x{h}")));
            assert!(text.contains("host-simulated"));
        }
    }

    #[test]
    fn budget_smaller_than_one_row_flags_horizontal_split() {
        let report = generate_strip_report(&sample_input(284, 240, 200)).unwrap();
        assert!(report.horizontal_split_required);
        assert!(report.candidates.is_empty());
        assert!(report.note.contains("horizontal"));
        assert!(report.note.contains("568"));
    }

    #[test]
    fn single_buffer_recommended_when_double_cannot_fit() {
        // 240x240 RGB565 row = 480 B; budget 600 B fits 1 row single, 0 rows double.
        let report = generate_strip_report(&sample_input(240, 240, 600)).unwrap();
        assert!(!report.horizontal_split_required);
        let rec = report.candidates.iter().find(|c| c.recommended).unwrap();
        assert_eq!(rec.mode, BufferMode::Single);
        assert_eq!(rec.strip_rows, 1);
    }
}
