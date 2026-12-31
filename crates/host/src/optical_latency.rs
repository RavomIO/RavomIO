//! Offline optical input-to-photon latency waveform analysis.
//!
//! This module provides pure data parsing, edge detection, outlier rejection,
//! and measurement uncertainty calculation for synchronized button-voltage and
//! photodiode (screen brightness) traces.
//!
//! It does **not** drive or require external hardware. Without a real
//! oscilloscope/photodiode capture, results should be tagged with
//! [`MeasurementSource::Synthetic`] or [`MeasurementSource::HostSimulation`]
//! and real board latency must remain marked as unmeasured (do not substitute
//! serial log timestamps for optical measurements).

/// Origin of the waveform samples being analyzed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeasurementSource {
    /// Synthetic waveform generated in tests or documentation examples.
    Synthetic,
    /// Simulated host-side trace (not physical panel light output).
    HostSimulation,
    /// Captured with an external optical probe/photodiode on real hardware.
    ExternalOpticalHardware,
}

/// Screen region monitored by the optical sensor, recorded independently of
/// the waveform samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanPosition {
    /// Top-left X coordinate in pixels.
    pub x: u32,
    /// Top-left Y coordinate in pixels.
    pub y: u32,
    /// Monitored region width in pixels.
    pub width: u32,
    /// Monitored region height in pixels.
    pub height: u32,
}

/// Detection thresholds and outlier-rejection rules for edge analysis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThresholdConfig {
    /// Rising-edge threshold for the input button signal (millivolts).
    pub input_high_mv: f64,
    /// Rising-edge threshold for the optical photodiode signal (millivolts).
    pub optical_high_mv: f64,
    /// Hysteresis band below each high threshold to suppress chatter (millivolts).
    pub hysteresis_mv: f64,
    /// Minimum duration a high level must persist to be accepted as a valid edge (µs).
    pub min_pulse_us: u64,
    /// Maximum allowed input-to-optical latency before rejecting as an outlier (µs).
    pub max_latency_us: u64,
}

/// A single synchronized sample of input voltage and optical sensor voltage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WaveformSample {
    /// Monotonic sample timestamp in microseconds.
    pub timestamp_us: u64,
    /// Button/input electrical level in millivolts.
    pub input_mv: f64,
    /// Photodiode/optical sensor level in millivolts.
    pub optical_mv: f64,
}

/// A paired input-to-optical latency measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencyMeasurement {
    /// Detected input rising-edge timestamp (µs).
    pub input_edge_us: u64,
    /// Detected optical rising-edge timestamp (µs).
    pub optical_edge_us: u64,
    /// Measured delay `optical_edge_us - input_edge_us` (µs).
    pub latency_us: u64,
}

/// An edge or pair rejected during analysis, with the reason recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectedEvent {
    /// Input edge timestamp if applicable (µs).
    pub input_edge_us: Option<u64>,
    /// Optical edge timestamp if applicable (µs).
    pub optical_edge_us: Option<u64>,
    /// Human-readable rejection reason.
    pub reason: &'static str,
}

/// Summary report produced by [`analyze_waveforms`].
#[derive(Debug, Clone, PartialEq)]
pub struct LatencyReport {
    /// Origin of the analyzed samples.
    pub source: MeasurementSource,
    /// Independently recorded optical sensor scan position.
    pub scan_position: ScanPosition,
    /// Thresholds and rejection criteria applied.
    pub thresholds: ThresholdConfig,
    /// Accepted input-to-optical latency pairs.
    pub measurements: Vec<LatencyMeasurement>,
    /// Rejected glitches, outliers, or unpaired edges.
    pub rejected: Vec<RejectedEvent>,
    /// Maximum observed interval between consecutive samples (µs).
    pub sample_interval_us: u64,
    /// Conservative sampling error bound (µs).
    pub error_bound_us: u64,
    /// Mean accepted latency (µs), if any valid pair exists.
    pub mean_latency_us: Option<f64>,
    /// Minimum accepted latency (µs), if any valid pair exists.
    pub min_latency_us: Option<u64>,
    /// Maximum accepted latency (µs), if any valid pair exists.
    pub max_latency_us: Option<u64>,
    /// True when no valid measurement could be obtained.
    pub unmeasured: bool,
}

/// Parse synchronized waveform samples from CSV text.
///
/// Expected columns: `timestamp_us,input_mv,optical_mv`.
/// Blank lines, `#` comments, and a header line starting with `timestamp_us`
/// are ignored.
pub fn parse_csv(input: &str) -> Result<Vec<WaveformSample>, String> {
    let mut samples = Vec::new();
    for (idx, raw) in input.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("timestamp_us") {
            continue;
        }
        let mut parts = line.split(',').map(str::trim);
        let ts = parts
            .next()
            .ok_or_else(|| format!("line {}: missing timestamp_us", idx + 1))?
            .parse::<u64>()
            .map_err(|e| format!("line {}: invalid timestamp_us: {e}", idx + 1))?;
        let input_mv = parts
            .next()
            .ok_or_else(|| format!("line {}: missing input_mv", idx + 1))?
            .parse::<f64>()
            .map_err(|e| format!("line {}: invalid input_mv: {e}", idx + 1))?;
        let optical_mv = parts
            .next()
            .ok_or_else(|| format!("line {}: missing optical_mv", idx + 1))?
            .parse::<f64>()
            .map_err(|e| format!("line {}: invalid optical_mv: {e}", idx + 1))?;
        if parts.next().is_some() {
            return Err(format!("line {}: unexpected extra column", idx + 1));
        }
        samples.push(WaveformSample {
            timestamp_us: ts,
            input_mv,
            optical_mv,
        });
    }
    Ok(samples)
}

fn detect_rising_edges<F>(
    samples: &[WaveformSample],
    high_mv: f64,
    hysteresis_mv: f64,
    min_pulse_us: u64,
    is_input: bool,
    rejected: &mut Vec<RejectedEvent>,
    value_of: F,
) -> Vec<u64>
where
    F: Fn(&WaveformSample) -> f64,
{
    let low_mv = high_mv - hysteresis_mv;
    let mut is_high = false;
    let mut pending_edge: Option<u64> = None;
    let mut edges = Vec::new();

    for sample in samples {
        let v = value_of(sample);
        if !is_high && v >= high_mv {
            is_high = true;
            pending_edge = Some(sample.timestamp_us);
        } else if is_high && v <= low_mv {
            is_high = false;
            if let Some(edge_ts) = pending_edge.take() {
                if sample.timestamp_us.saturating_sub(edge_ts) >= min_pulse_us {
                    edges.push(edge_ts);
                } else {
                    rejected.push(RejectedEvent {
                        input_edge_us: if is_input { Some(edge_ts) } else { None },
                        optical_edge_us: if is_input { None } else { Some(edge_ts) },
                        reason: "pulse shorter than min_pulse_us",
                    });
                }
            }
        }
    }

    // Flush a final edge that stayed high until the end of capture.
    if let Some(edge_ts) = pending_edge {
        let end_ts = samples.last().map_or(edge_ts, |s| s.timestamp_us);
        if end_ts.saturating_sub(edge_ts) >= min_pulse_us {
            edges.push(edge_ts);
        } else {
            rejected.push(RejectedEvent {
                input_edge_us: if is_input { Some(edge_ts) } else { None },
                optical_edge_us: if is_input { None } else { Some(edge_ts) },
                reason: "pulse shorter than min_pulse_us",
            });
        }
    }

    edges
}

/// Analyze synchronized input and optical samples for rising-edge latency.
pub fn analyze_waveforms(
    samples: &[WaveformSample],
    scan_position: ScanPosition,
    thresholds: ThresholdConfig,
    source: MeasurementSource,
) -> LatencyReport {
    let mut rejected = Vec::new();
    let sample_interval_us = samples
        .windows(2)
        .map(|w| w[1].timestamp_us.saturating_sub(w[0].timestamp_us))
        .max()
        .unwrap_or(0);
    // Quantization uncertainty on each edge is up to one sample interval;
    // combined conservative bound for a pair of edges is 1x max step when
    // sampled synchronously on the same clock.
    let error_bound_us = sample_interval_us;

    let input_edges = detect_rising_edges(
        samples,
        thresholds.input_high_mv,
        thresholds.hysteresis_mv,
        thresholds.min_pulse_us,
        true,
        &mut rejected,
        |s| s.input_mv,
    );
    let optical_edges = detect_rising_edges(
        samples,
        thresholds.optical_high_mv,
        thresholds.hysteresis_mv,
        thresholds.min_pulse_us,
        false,
        &mut rejected,
        |s| s.optical_mv,
    );

    let mut measurements = Vec::new();
    let mut opt_idx = 0;
    for in_ts in input_edges {
        while opt_idx < optical_edges.len() && optical_edges[opt_idx] < in_ts {
            rejected.push(RejectedEvent {
                input_edge_us: None,
                optical_edge_us: Some(optical_edges[opt_idx]),
                reason: "optical edge preceded input edge",
            });
            opt_idx += 1;
        }
        if let Some(&opt_ts) = optical_edges.get(opt_idx) {
            let latency_us = opt_ts - in_ts;
            if latency_us > thresholds.max_latency_us {
                rejected.push(RejectedEvent {
                    input_edge_us: Some(in_ts),
                    optical_edge_us: Some(opt_ts),
                    reason: "latency exceeded max_latency_us",
                });
            } else {
                measurements.push(LatencyMeasurement {
                    input_edge_us: in_ts,
                    optical_edge_us: opt_ts,
                    latency_us,
                });
            }
            opt_idx += 1;
        } else {
            rejected.push(RejectedEvent {
                input_edge_us: Some(in_ts),
                optical_edge_us: None,
                reason: "unpaired input edge",
            });
        }
    }

    while opt_idx < optical_edges.len() {
        rejected.push(RejectedEvent {
            input_edge_us: None,
            optical_edge_us: Some(optical_edges[opt_idx]),
            reason: "unpaired optical edge",
        });
        opt_idx += 1;
    }

    let unmeasured = measurements.is_empty();
    let (mean_latency_us, min_latency_us, max_latency_us) = if unmeasured {
        (None, None, None)
    } else {
        let sum: u64 = measurements.iter().map(|m| m.latency_us).sum();
        let min = measurements.iter().map(|m| m.latency_us).min();
        let max = measurements.iter().map(|m| m.latency_us).max();
        (Some(sum as f64 / measurements.len() as f64), min, max)
    };

    LatencyReport {
        source,
        scan_position,
        thresholds,
        measurements,
        rejected,
        sample_interval_us,
        error_bound_us,
        mean_latency_us,
        min_latency_us,
        max_latency_us,
        unmeasured,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_scan() -> ScanPosition {
        ScanPosition {
            x: 10,
            y: 20,
            width: 16,
            height: 16,
        }
    }

    fn default_thresholds() -> ThresholdConfig {
        ThresholdConfig {
            input_high_mv: 2000.0,
            optical_high_mv: 1500.0,
            hysteresis_mv: 300.0,
            min_pulse_us: 200,
            max_latency_us: 50_000,
        }
    }

    #[test]
    fn parses_csv_with_header_and_comments() {
        let csv = "\
# synthetic trace
timestamp_us,input_mv,optical_mv
0,0.0,100.0
1000,3300.0,100.0

2000,3300.0,2200.0
";
        let samples = parse_csv(csv).expect("valid csv");
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[1].timestamp_us, 1000);
        assert_eq!(samples[2].optical_mv, 2200.0);
    }

    #[test]
    fn rejects_invalid_csv_row() {
        let csv = "timestamp_us,input_mv,optical_mv\n0,100.0\n";
        assert!(parse_csv(csv).is_err());
    }

    #[test]
    fn pairs_synthetic_rising_edges_with_error_bound() {
        let samples = vec![
            WaveformSample { timestamp_us: 0, input_mv: 0.0, optical_mv: 0.0 },
            WaveformSample { timestamp_us: 1000, input_mv: 3300.0, optical_mv: 0.0 },
            WaveformSample { timestamp_us: 2000, input_mv: 3300.0, optical_mv: 0.0 },
            WaveformSample { timestamp_us: 13_000, input_mv: 0.0, optical_mv: 2500.0 },
            WaveformSample { timestamp_us: 14_000, input_mv: 0.0, optical_mv: 0.0 },
        ];
        let report = analyze_waveforms(
            &samples,
            default_scan(),
            default_thresholds(),
            MeasurementSource::Synthetic,
        );
        assert!(!report.unmeasured);
        assert_eq!(report.measurements.len(), 1);
        assert_eq!(report.measurements[0].latency_us, 12_000);
        assert_eq!(report.min_latency_us, Some(12_000));
        assert_eq!(report.max_latency_us, Some(12_000));
        assert_eq!(report.mean_latency_us, Some(12_000.0));
        assert_eq!(report.sample_interval_us, 11_000);
        assert_eq!(report.error_bound_us, 11_000);
        assert!(report.rejected.is_empty());
    }

    #[test]
    fn rejects_short_glitch_pulse() {
        let samples = vec![
            WaveformSample { timestamp_us: 0, input_mv: 0.0, optical_mv: 0.0 },
            WaveformSample { timestamp_us: 100, input_mv: 3300.0, optical_mv: 0.0 },
            WaveformSample { timestamp_us: 200, input_mv: 0.0, optical_mv: 0.0 }, // 100 us < 200 us
        ];
        let report = analyze_waveforms(
            &samples,
            default_scan(),
            default_thresholds(),
            MeasurementSource::Synthetic,
        );
        assert!(report.unmeasured);
        assert_eq!(report.rejected.len(), 1);
        assert_eq!(report.rejected[0].reason, "pulse shorter than min_pulse_us");
    }

    #[test]
    fn rejects_latency_outlier() {
        let samples = vec![
            WaveformSample { timestamp_us: 0, input_mv: 0.0, optical_mv: 0.0 },
            WaveformSample { timestamp_us: 1000, input_mv: 3300.0, optical_mv: 0.0 },
            WaveformSample { timestamp_us: 2000, input_mv: 0.0, optical_mv: 0.0 },
            WaveformSample { timestamp_us: 80_000, input_mv: 0.0, optical_mv: 2500.0 },
            WaveformSample { timestamp_us: 81_000, input_mv: 0.0, optical_mv: 0.0 },
        ];
        let report = analyze_waveforms(
            &samples,
            default_scan(),
            default_thresholds(),
            MeasurementSource::Synthetic,
        );
        assert!(report.unmeasured);
        assert_eq!(report.rejected.len(), 1);
        assert_eq!(report.rejected[0].reason, "latency exceeded max_latency_us");
    }

    #[test]
    fn empty_trace_is_marked_unmeasured() {
        let report = analyze_waveforms(
            &[],
            default_scan(),
            default_thresholds(),
            MeasurementSource::ExternalOpticalHardware,
        );
        assert!(report.unmeasured);
        assert!(report.mean_latency_us.is_none());
        assert_eq!(report.error_bound_us, 0);
    }
}
