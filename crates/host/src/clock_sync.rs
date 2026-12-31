//! Host-to-MCU clock synchronization, offset/drift calibration, and uncertainty tracking.
//!
//! Designed for cross-device benchmarking (Issue #92 / #27):
//! - Preserves raw, unconverted bidirectional ping-pong timestamps (`t1`, `t2`, `t3`, `t4`).
//! - Labels [`ClockSource::HostSimulated`] vs [`ClockSource::BoardMeasured`] explicitly.
//! - Splits trajectories into contiguous [`ClockSegment`]s on MCU reset / backward jump.
//! - Filters burst-delay outliers using a robust RTT multiplier relative to the segment minimum.
//! - Marks segments with insufficient samples, short time spans, or excessive RTT asymmetry
//!   uncertainty as `precision_sufficient = false` rather than reporting false microsecond accuracy.

/// Origin of a clock synchronization trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockSource {
    /// Synthesized or simulated on the host machine.
    HostSimulated,
    /// Captured from a physical MCU / board link.
    BoardMeasured,
}

/// Raw bidirectional timestamp exchange between host and MCU (in microseconds).
///
/// The raw fields are never mutated or overwritten during calibration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncSample {
    /// Host monotonic timestamp immediately before sending the probe.
    pub t1_host_us: u64,
    /// MCU monotonic timestamp upon receiving the probe.
    pub t2_mcu_us: u64,
    /// MCU monotonic timestamp immediately before sending the reply.
    pub t3_mcu_us: u64,
    /// Host monotonic timestamp upon receiving the reply.
    pub t4_host_us: u64,
}

impl SyncSample {
    /// Net round-trip transport delay excluding MCU turnaround time.
    ///
    /// Returns `None` if timestamps violate local monotonicity or turnaround exceeds host elapsed.
    pub fn rtt_us(&self) -> Option<u64> {
        let host_elapsed = self.t4_host_us.checked_sub(self.t1_host_us)?;
        let mcu_turnaround = self.t3_mcu_us.checked_sub(self.t2_mcu_us)?;
        host_elapsed.checked_sub(mcu_turnaround)
    }

    /// Standard NTP/PTP midpoint offset estimate (`mcu - host`) in microseconds.
    pub fn offset_us(&self) -> Option<i128> {
        self.rtt_us()?;
        let a = i128::from(self.t2_mcu_us) - i128::from(self.t1_host_us);
        let b = i128::from(self.t3_mcu_us) - i128::from(self.t4_host_us);
        Some((a + b) / 2)
    }

    /// Upper bound on offset error caused by one-way delay asymmetry (`rtt / 2`).
    pub fn uncertainty_us(&self) -> Option<u64> {
        self.rtt_us().map(|rtt| rtt / 2)
    }

    /// Host midpoint timestamp for this exchange.
    pub fn host_midpoint_us(&self) -> Option<u64> {
        self.t4_host_us.checked_sub(self.t1_host_us)?;
        Some(self.t1_host_us + (self.t4_host_us - self.t1_host_us) / 2)
    }

    /// MCU midpoint timestamp for this exchange.
    pub fn mcu_midpoint_us(&self) -> Option<u64> {
        self.t3_mcu_us.checked_sub(self.t2_mcu_us)?;
        Some(self.t2_mcu_us + (self.t3_mcu_us - self.t2_mcu_us) / 2)
    }
}

/// Configuration thresholds for outlier rejection and precision gating.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncConfig {
    /// Reject samples whose RTT exceeds `min_rtt_us * max_rtt_multiplier`.
    pub max_rtt_multiplier: f64,
    /// Optional absolute RTT ceiling in microseconds.
    pub max_rtt_us: Option<u64>,
    /// Minimum host time span required to trust a linear drift estimate.
    pub min_span_us: u64,
    /// Maximum allowed asymmetry uncertainty (`rtt / 2`) for microsecond-level claims.
    pub max_uncertainty_us: u64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            max_rtt_multiplier: 2.5,
            max_rtt_us: None,
            min_span_us: 10_000,
            max_uncertainty_us: 500,
        }
    }
}

/// A mapped MCU timestamp projected onto the host monotonic timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MappedTimestamp {
    /// Original unconverted MCU timestamp.
    pub raw_mcu_us: u64,
    /// Estimated host timestamp in microseconds.
    pub host_us: f64,
    /// Conservative asymmetry uncertainty bound (`+/- us`).
    pub uncertainty_us: u64,
    /// Segment index used for the projection.
    pub segment_id: usize,
}

/// Calibration result for a single contiguous (reset-free) clock segment.
#[derive(Debug, Clone, PartialEq)]
pub struct ClockSegment {
    pub segment_id: usize,
    pub source: ClockSource,
    /// Unconverted raw samples belonging to this segment.
    pub raw_samples: Vec<SyncSample>,
    pub inlier_count: usize,
    pub outlier_count: usize,
    pub anchor_host_us: f64,
    pub anchor_mcu_us: f64,
    /// Estimated `mcu - host` offset at the first inlier anchor.
    pub offset_at_anchor_us: f64,
    /// Estimated frequency drift in parts per million (`(d_mcu/d_host - 1) * 1e6`).
    pub drift_ppm: f64,
    pub min_rtt_us: u64,
    pub max_uncertainty_us: u64,
    /// Whether this segment meets precision requirements for microsecond-level mapping.
    pub precision_sufficient: bool,
    /// Short machine-readable reason when `precision_sufficient` is `false` (or `"ok"`).
    pub precision_note: &'static str,
}

impl ClockSegment {
    /// Projects an MCU timestamp onto the host timeline if precision is sufficient.
    pub fn map_mcu_to_host_us(&self, mcu_us: u64) -> Option<MappedTimestamp> {
        if !self.precision_sufficient {
            return None;
        }
        let slope = 1.0 + self.drift_ppm / 1_000_000.0;
        let host_us = self.anchor_host_us + (mcu_us as f64 - self.anchor_mcu_us) / slope;
        Some(MappedTimestamp {
            raw_mcu_us: mcu_us,
            host_us,
            uncertainty_us: self.max_uncertainty_us,
            segment_id: self.segment_id,
        })
    }
}

/// Complete calibration output across one or more reset-separated segments.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncReport {
    pub source: ClockSource,
    pub segments: Vec<ClockSegment>,
    /// Indices in the original input slice where an MCU reset was detected.
    pub reset_indices: Vec<usize>,
    pub raw_sample_count: usize,
}

/// Calibrates host-to-MCU offset and drift from a sequence of raw ping-pong samples.
pub fn calibrate(samples: &[SyncSample], source: ClockSource, config: &SyncConfig) -> SyncReport {
    let mut groups: Vec<Vec<SyncSample>> = Vec::new();
    let mut reset_indices = Vec::new();
    let mut prev_mcu: Option<(u64, u64)> = None;

    for (idx, &sample) in samples.iter().enumerate() {
        let is_reset = match prev_mcu {
            Some((prev_t2, prev_t3)) => sample.t2_mcu_us < prev_t2 || sample.t3_mcu_us < prev_t3,
            None => false,
        };
        if is_reset {
            reset_indices.push(idx);
            groups.push(Vec::new());
        } else if groups.is_empty() {
            groups.push(Vec::new());
        }
        groups.last_mut().expect("segment initialized").push(sample);
        if sample.rtt_us().is_some() {
            prev_mcu = Some((sample.t2_mcu_us, sample.t3_mcu_us));
        }
    }

    let segments = groups
        .into_iter()
        .enumerate()
        .map(|(segment_id, raw_samples)| calibrate_segment(segment_id, source, raw_samples, config))
        .collect();

    SyncReport {
        source,
        segments,
        reset_indices,
        raw_sample_count: samples.len(),
    }
}

fn calibrate_segment(
    segment_id: usize,
    source: ClockSource,
    raw_samples: Vec<SyncSample>,
    config: &SyncConfig,
) -> ClockSegment {
    let valid: Vec<(SyncSample, u64, u64, u64)> = raw_samples
        .iter()
        .copied()
        .filter_map(|s| {
            let rtt = s.rtt_us()?;
            let h_mid = s.host_midpoint_us()?;
            let m_mid = s.mcu_midpoint_us()?;
            Some((s, rtt, h_mid, m_mid))
        })
        .collect();

    let min_rtt_us = valid.iter().map(|v| v.1).min().unwrap_or(0);
    let rtt_limit = {
        let mult_limit = (min_rtt_us.max(1) as f64 * config.max_rtt_multiplier).ceil() as u64;
        match config.max_rtt_us {
            Some(cap) => mult_limit.min(cap),
            None => mult_limit,
        }
    };

    let inliers: Vec<(u64, u64, u64)> = valid
        .iter()
        .filter(|(_, rtt, _, _)| *rtt <= rtt_limit)
        .map(|(_, rtt, h_mid, m_mid)| (*rtt, *h_mid, *m_mid))
        .collect();

    let outlier_count = valid.len().saturating_sub(inliers.len());
    let inlier_count = inliers.len();
    let max_uncertainty_us = inliers.iter().map(|(rtt, _, _)| rtt / 2).max().unwrap_or(0);

    if inlier_count < 2 {
        let (anchor_host_us, anchor_mcu_us) = inliers
            .first()
            .map(|(_, h, m)| (*h as f64, *m as f64))
            .unwrap_or((0.0, 0.0));
        return ClockSegment {
            segment_id,
            source,
            raw_samples,
            inlier_count,
            outlier_count,
            anchor_host_us,
            anchor_mcu_us,
            offset_at_anchor_us: anchor_mcu_us - anchor_host_us,
            drift_ppm: 0.0,
            min_rtt_us,
            max_uncertainty_us,
            precision_sufficient: false,
            precision_note: "insufficient_samples",
        };
    }

    let first_h = inliers.first().unwrap().1;
    let last_h = inliers.last().unwrap().1;
    let span_us = last_h.saturating_sub(first_h);
    let anchor_host_us = first_h as f64;
    let anchor_mcu_us = inliers.first().unwrap().2 as f64;

    // Linear regression: y = a + b * x, where x = host - anchor_host, y = mcu - anchor_mcu
    let n = inlier_count as f64;
    let mut sum_x = 0.0;
    let mut sum_y = 0.0;
    let mut sum_xx = 0.0;
    let mut sum_xy = 0.0;
    for &(_, h_mid, m_mid) in &inliers {
        let x = h_mid as f64 - anchor_host_us;
        let y = m_mid as f64 - anchor_mcu_us;
        sum_x += x;
        sum_y += y;
        sum_xx += x * x;
        sum_xy += x * y;
    }

    let denom = n * sum_xx - sum_x * sum_x;
    let (slope, intercept) = if denom.abs() > f64::EPSILON {
        let b = (n * sum_xy - sum_x * sum_y) / denom;
        let a = (sum_y - b * sum_x) / n;
        (b, a)
    } else {
        (1.0, sum_y / n)
    };

    let drift_ppm = (slope - 1.0) * 1_000_000.0;
    let offset_at_anchor_us = (anchor_mcu_us + intercept) - anchor_host_us;

    let (precision_sufficient, precision_note) = if span_us < config.min_span_us {
        (false, "span_too_short")
    } else if max_uncertainty_us > config.max_uncertainty_us {
        (false, "uncertainty_too_high")
    } else {
        (true, "ok")
    };

    ClockSegment {
        segment_id,
        source,
        raw_samples,
        inlier_count,
        outlier_count,
        anchor_host_us,
        anchor_mcu_us: anchor_mcu_us + intercept,
        offset_at_anchor_us,
        drift_ppm,
        min_rtt_us,
        max_uncertainty_us,
        precision_sufficient,
        precision_note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_sample(
        t1_host_us: u64,
        offset_us: i64,
        drift_ppm: f64,
        up_delay_us: u64,
        down_delay_us: u64,
        mcu_turnaround_us: u64,
    ) -> SyncSample {
        let slope = 1.0 + drift_ppm / 1_000_000.0;
        let t2_host = t1_host_us + up_delay_us;
        let t2_mcu = (t2_host as f64 * slope + offset_us as f64).round() as u64;
        let t3_mcu = t2_mcu + mcu_turnaround_us;
        let t3_host = ((t3_mcu as f64 - offset_us as f64) / slope).round() as u64;
        let t4_host_us = t3_host + down_delay_us;
        SyncSample {
            t1_host_us,
            t2_mcu_us: t2_mcu,
            t3_mcu_us: t3_mcu,
            t4_host_us,
        }
    }

    #[test]
    fn calibrates_known_offset_and_drift_and_preserves_raw_samples() {
        let mut samples = Vec::new();
        for i in 0..10 {
            let t1 = 100_000 + i * 20_000;
            samples.push(synth_sample(t1, 5_000, 120.0, 100, 100, 50));
        }
        let report = calibrate(&samples, ClockSource::HostSimulated, &SyncConfig::default());
        assert_eq!(report.source, ClockSource::HostSimulated);
        assert_eq!(report.segments.len(), 1);
        assert!(report.reset_indices.is_empty());

        let seg = &report.segments[0];
        assert_eq!(seg.raw_samples, samples);
        assert_eq!(seg.inlier_count, 10);
        assert_eq!(seg.outlier_count, 0);
        assert!(seg.precision_sufficient);
        assert_eq!(seg.precision_note, "ok");
        assert!((seg.drift_ppm - 120.0).abs() < 2.0, "drift={}", seg.drift_ppm);

        let mapped = seg.map_mcu_to_host_us(samples[5].t2_mcu_us).unwrap();
        assert_eq!(mapped.raw_mcu_us, samples[5].t2_mcu_us);
        assert!((mapped.host_us - (samples[5].t1_host_us as f64 + 100.0)).abs() < 2.0);
        assert_eq!(mapped.uncertainty_us, 100);
    }

    #[test]
    fn rejects_burst_delay_outliers_and_splits_on_reset() {
        let mut samples = Vec::new();
        // Segment 0: normal samples + 1 burst delay spike
        for i in 0..5 {
            let t1 = 10_000 + i * 10_000;
            let (up, down) = if i == 2 { (5_000, 100) } else { (100, 100) };
            samples.push(synth_sample(t1, 1_000, 50.0, up, down, 40));
        }
        // Segment 1: MCU resets (counter drops back to ~1_000)
        for i in 0..5 {
            let t1 = 100_000 + i * 10_000;
            samples.push(synth_sample(t1, -99_000, -30.0, 100, 100, 40));
        }

        let report = calibrate(&samples, ClockSource::BoardMeasured, &SyncConfig::default());
        assert_eq!(report.source, ClockSource::BoardMeasured);
        assert_eq!(report.reset_indices, vec![5]);
        assert_eq!(report.segments.len(), 2);

        let seg0 = &report.segments[0];
        assert_eq!(seg0.inlier_count, 4);
        assert_eq!(seg0.outlier_count, 1);
        assert!(seg0.precision_sufficient);

        let seg1 = &report.segments[1];
        assert_eq!(seg1.inlier_count, 5);
        assert_eq!(seg1.outlier_count, 0);
        assert!(seg1.precision_sufficient);
        assert!((seg1.drift_ppm - (-30.0)).abs() < 5.0, "drift={}", seg1.drift_ppm);
    }

    #[test]
    fn marks_insufficient_precision_when_uncertainty_too_high_or_span_too_short() {
        let short_span = vec![
            synth_sample(1_000, 0, 0.0, 100, 100, 20),
            synth_sample(2_000, 0, 0.0, 100, 100, 20),
        ];
        let report_short = calibrate(
            &short_span,
            ClockSource::HostSimulated,
            &SyncConfig::default(),
        );
        assert!(!report_short.segments[0].precision_sufficient);
        assert_eq!(report_short.segments[0].precision_note, "span_too_short");
        assert!(report_short.segments[0].map_mcu_to_host_us(1_500).is_none());

        let high_rtt = vec![
            synth_sample(10_000, 0, 0.0, 2_000, 2_000, 20),
            synth_sample(50_000, 0, 0.0, 2_000, 2_000, 20),
        ];
        let report_high = calibrate(
            &high_rtt,
            ClockSource::BoardMeasured,
            &SyncConfig::default(),
        );
        assert!(!report_high.segments[0].precision_sufficient);
        assert_eq!(
            report_high.segments[0].precision_note,
            "uncertainty_too_high"
        );
        assert!(report_high.segments[0].map_mcu_to_host_us(20_000).is_none());
    }
}
