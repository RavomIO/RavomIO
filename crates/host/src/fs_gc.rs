//! Simulated SPIFFS-like resource partition garbage-collection (GC) latency harness.
//!
//! This module evaluates tail write latency, GC scan amplification, failure counts,
//! and concurrent frame-interval impact across occupancy levels on an isolated
//! in-memory simulated image. It does **not** change any default storage backend and
//! explicitly forbids destructive fill operations on daily device partitions.

use std::collections::BTreeMap;

/// Target partition classification for GC stress / fill evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionTarget {
    /// Isolated in-memory simulated image (always permitted).
    SimulatedImage,
    /// Opt-in dedicated scratch test partition (never a daily device partition).
    ScratchTestPartition,
    /// Daily device partition — destructive fill tests are explicitly forbidden.
    DailyDevice,
}

/// Errors returned by [`SimResourceFs`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsError {
    /// Refused to run destructive fill or stress test on a daily device partition.
    DestructiveFillForbidden,
    /// Write refused because occupancy would cross the stop-write / reserve threshold.
    ReserveThresholdReached {
        occupancy_pct: u8,
        stop_write_occupancy_pct: u8,
        free_bytes: usize,
        reserve_bytes: usize,
    },
    /// Partition cannot fit the resource even after GC.
    OutOfSpace,
}

/// Policy defining reserved headroom and stop-write cutoff for a resource partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcPolicy {
    /// Minimum free bytes kept reserved so GC can relocate live blocks safely.
    pub reserve_bytes: usize,
    /// Maximum allowed occupancy percentage before new writes are rejected.
    pub stop_write_occupancy_pct: u8,
    /// Base simulated page-program latency in microseconds.
    pub base_write_us: u64,
    /// Simulated cost per GC block scan in microseconds.
    pub gc_scan_us: u64,
    /// Simulated cost per block erase in microseconds.
    pub gc_erase_us: u64,
    /// Nominal UI frame budget in microseconds (default 60 Hz ≈ 16_667 µs).
    pub base_frame_interval_us: u64,
}

impl Default for GcPolicy {
    fn default() -> Self {
        Self {
            // Reserve 2 blocks by default for a 64 KiB (16 × 4 KiB) simulation image.
            reserve_bytes: 8 * 1024,
            // Stop new resource writes at 85% occupancy to avoid multi-scan GC stalls.
            stop_write_occupancy_pct: 85,
            base_write_us: 120,
            gc_scan_us: 450,
            gc_erase_us: 3_500,
            base_frame_interval_us: 16_667,
        }
    }
}

/// Metrics collected for a single occupancy level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OccupancySample {
    pub occupancy_pct: u8,
    pub writes_attempted: usize,
    pub writes_succeeded: usize,
    pub failures: usize,
    pub gc_scans: usize,
    pub p95_write_us: u64,
    pub max_write_us: u64,
    pub max_frame_interval_us: u64,
}

/// Outcome of a single simulated write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteOutcome {
    pub latency_us: u64,
    pub gc_scans: usize,
}

/// Isolated in-memory block-based simulated resource filesystem.
///
/// Tracks live resources and stale bytes so updates near full capacity trigger
/// multi-scan GC passes. Failed writes leave previously committed resources intact.
pub struct SimResourceFs {
    total_bytes: usize,
    block_size: usize,
    live: BTreeMap<String, Vec<u8>>,
    stale_bytes: usize,
    policy: GcPolicy,
    target: PartitionTarget,
}

impl SimResourceFs {
    /// Creates a new simulated filesystem image for `target`.
    ///
    /// Returns [`FsError::DestructiveFillForbidden`] if `target` is
    /// [`PartitionTarget::DailyDevice`].
    pub fn new(
        total_blocks: usize,
        block_size: usize,
        policy: GcPolicy,
        target: PartitionTarget,
    ) -> Result<Self, FsError> {
        if target == PartitionTarget::DailyDevice {
            return Err(FsError::DestructiveFillForbidden);
        }
        Ok(Self {
            total_bytes: total_blocks.saturating_mul(block_size.max(1)),
            block_size: block_size.max(1),
            live: BTreeMap::new(),
            stale_bytes: 0,
            policy,
            target,
        })
    }

    /// Returns the partition target this simulator is bound to.
    pub const fn target(&self) -> PartitionTarget {
        self.target
    }

    /// Total capacity in bytes.
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Bytes occupied by currently readable live resources.
    pub fn live_bytes(&self) -> usize {
        self.live.values().map(Vec::len).sum()
    }

    /// Bytes currently consumed (live + uncollected stale bytes).
    pub fn used_bytes(&self) -> usize {
        self.live_bytes().saturating_add(self.stale_bytes)
    }

    /// Current occupancy percentage (0..=100).
    pub fn occupancy_pct(&self) -> u8 {
        if self.total_bytes == 0 {
            return 100;
        }
        let pct = (self.used_bytes().saturating_mul(100)) / self.total_bytes;
        pct.min(100) as u8
    }

    /// Reads a currently committed usable resource.
    pub fn read_resource(&self, name: &str) -> Option<&[u8]> {
        self.live.get(name).map(Vec::as_slice)
    }

    /// Writes or atomically replaces a resource.
    ///
    /// If the write fails due to reserve/stop-write policy or insufficient space,
    /// the previous version of `name` (if any) remains untouched and readable.
    pub fn write_resource(&mut self, name: &str, data: &[u8]) -> Result<WriteOutcome, FsError> {
        let old_len = self.live.get(name).map_or(0, Vec::len);
        let projected_live = self.live_bytes().saturating_sub(old_len).saturating_add(data.len());
        let projected_live_pct = projected_live
            .saturating_mul(100)
            .checked_div(self.total_bytes)
            .map_or(100, |pct| pct.min(100) as u8);

        let mut gc_scans = 0usize;
        let mut latency_us = self.policy.base_write_us;

        let free_bytes = self.total_bytes.saturating_sub(self.used_bytes());
        if free_bytes < data.len().saturating_add(self.policy.reserve_bytes) && self.stale_bytes > 0
        {
            // Model SPIFFS-style GC scanning more blocks as occupancy approaches full.
            let occ = self.occupancy_pct() as usize;
            let scans = (occ / 15).max(1);
            let reclaimed = self.stale_bytes.min(self.block_size.saturating_mul(scans));
            self.stale_bytes = self.stale_bytes.saturating_sub(reclaimed);
            gc_scans = scans;
            latency_us = latency_us
                .saturating_add((scans as u64).saturating_mul(self.policy.gc_scan_us))
                .saturating_add(self.policy.gc_erase_us);
        }

        let free_after_gc = self.total_bytes.saturating_sub(self.used_bytes());
        if projected_live > self.total_bytes || free_after_gc < data.len() {
            return Err(FsError::OutOfSpace);
        }
        if projected_live_pct > self.policy.stop_write_occupancy_pct
            || free_after_gc.saturating_sub(data.len()) < self.policy.reserve_bytes
        {
            return Err(FsError::ReserveThresholdReached {
                occupancy_pct: projected_live_pct,
                stop_write_occupancy_pct: self.policy.stop_write_occupancy_pct,
                free_bytes: free_after_gc,
                reserve_bytes: self.policy.reserve_bytes,
            });
        }

        // Atomic replace: old data becomes stale until a future GC reclaims it.
        if let Some(prev) = self.live.insert(name.to_string(), data.to_vec()) {
            self.stale_bytes = self.stale_bytes.saturating_add(prev.len());
        }

        Ok(WriteOutcome {
            latency_us,
            gc_scans,
        })
    }
}

/// Computes the nearest-rank P95 percentile from a slice of latency samples.
pub fn percentile_p95(samples: &[u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = (sorted.len().saturating_mul(95)).div_ceil(100).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)]
}

/// Evaluates update latency, GC scans, failure count, and concurrent frame interval
/// across the requested target occupancy percentages using isolated simulated images.
pub fn evaluate_occupancy_sweep(
    total_blocks: usize,
    block_size: usize,
    policy: GcPolicy,
    occupancies_pct: &[u8],
    update_size: usize,
    updates_per_level: usize,
) -> Result<Vec<OccupancySample>, FsError> {
    let mut results = Vec::with_capacity(occupancies_pct.len());

    for &target_occ in occupancies_pct {
        let mut fs = SimResourceFs::new(
            total_blocks,
            block_size,
            policy,
            PartitionTarget::SimulatedImage,
        )?;
        let target_bytes = (fs.total_bytes().saturating_mul(target_occ as usize)) / 100;
        let payload = vec![0xA5u8; update_size.max(1)];

        // Pre-fill up to target occupancy with live baseline resources (best effort).
        let mut seed_idx = 0usize;
        while fs.live_bytes().saturating_add(payload.len()) <= target_bytes {
            let key = format!("res_{seed_idx}");
            if fs.write_resource(&key, &payload).is_err() {
                break;
            }
            seed_idx += 1;
        }
        // Record baseline live occupancy after fill so sweep accurately reflects state.
        let actual_occ = fs.occupancy_pct();
        let mut latencies = Vec::with_capacity(updates_per_level);
        let mut failures = 0usize;
        let mut gc_scans = 0usize;

        for i in 0..updates_per_level {
            let key = if seed_idx > 0 {
                format!("res_{}", i % seed_idx)
            } else {
                format!("res_{i}")
            };
            let next_data = vec![(i & 0xFF) as u8; payload.len()];
            match fs.write_resource(&key, &next_data) {
                Ok(outcome) => {
                    latencies.push(outcome.latency_us);
                    gc_scans = gc_scans.saturating_add(outcome.gc_scans);
                }
                Err(_) => {
                    failures += 1;
                }
            }
        }

        let p95_write_us = percentile_p95(&latencies);
        let max_write_us = latencies.iter().copied().max().unwrap_or(0);
        let max_frame_interval_us = policy.base_frame_interval_us.saturating_add(max_write_us);

        results.push(OccupancySample {
            occupancy_pct: actual_occ,
            writes_attempted: updates_per_level,
            writes_succeeded: latencies.len(),
            failures,
            gc_scans,
            p95_write_us,
            max_write_us,
            max_frame_interval_us,
        });
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbids_destructive_fill_on_daily_device() {
        let err = SimResourceFs::new(16, 4096, GcPolicy::default(), PartitionTarget::DailyDevice);
        assert!(matches!(err, Err(FsError::DestructiveFillForbidden)));
    }

    #[test]
    fn preserves_usable_resource_when_space_insufficient() {
        let policy = GcPolicy {
            reserve_bytes: 4096,
            stop_write_occupancy_pct: 80,
            ..GcPolicy::default()
        };
        let mut fs =
            SimResourceFs::new(4, 4096, policy, PartitionTarget::SimulatedImage).unwrap();

        let original = b"boot-logo-v1".to_vec();
        fs.write_resource("logo", &original).unwrap();

        // Attempt an oversized update that exceeds the partition / reserve threshold.
        let huge = vec![0x5Au8; 15 * 1024];
        let err = fs.write_resource("logo", &huge).unwrap_err();
        assert!(matches!(
            err,
            FsError::OutOfSpace | FsError::ReserveThresholdReached { .. }
        ));
        // Previously committed resource must remain completely intact.
        assert_eq!(fs.read_resource("logo"), Some(original.as_slice()));
    }

    #[test]
    fn occupancy_sweep_reports_p95_max_failures_and_frame_interval() {
        let policy = GcPolicy {
            reserve_bytes: 4096,
            stop_write_occupancy_pct: 90,
            ..GcPolicy::default()
        };
        let sweep =
            evaluate_occupancy_sweep(16, 4096, policy, &[50, 75, 95], 2048, 24).unwrap();
        assert_eq!(sweep.len(), 3);

        for sample in &sweep {
            assert_eq!(
                sample.writes_attempted,
                sample.writes_succeeded + sample.failures
            );
            assert!(sample.p95_write_us <= sample.max_write_us);
            assert_eq!(
                sample.max_frame_interval_us,
                policy.base_frame_interval_us + sample.max_write_us
            );
        }

        // High occupancy should show at least as much tail latency as low occupancy.
        assert!(sweep[2].max_write_us >= sweep[0].max_write_us);
        assert!(sweep[2].gc_scans >= sweep[0].gc_scans);
    }
}
