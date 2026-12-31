//! Application-layer heap fragmentation probe for allocator-backed apps and simulators.
//!
//! Inspired by ESP-IDF's `heap_debug` diagnostics, this module tracks both total free RAM
//! and the largest contiguous free block so callers can distinguish genuine out-of-memory
//! conditions from fragmentation where total free memory appears sufficient but a large
//! buffer allocation still fails.
//!
//! The `ravomio-ui` core stays zero-heap; this module itself is `#![no_std]` and performs
//! no allocation. Targets whose allocator cannot report both metrics should return
//! [`HeapSample::unknown`] (or use [`UnsupportedHeapProbe`]).

/// Outcome of checking whether a contiguous buffer allocation is likely to succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocRisk {
    /// Largest contiguous free block can satisfy the request.
    Ok,
    /// Total free RAM is sufficient, but no single contiguous block is large enough.
    Fragmented,
    /// Even total free RAM is smaller than the requested size.
    OutOfMemory,
    /// The allocator does not expose both total free RAM and largest contiguous block.
    Unknown,
}

/// Lifecycle phase around which a heap transition is sampled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseTransition {
    /// Loading or releasing assets (fonts, images, themes).
    AssetLoad,
    /// Switching between UI pages/screens.
    PageSwitch,
    /// Any other application-defined transition.
    Custom,
}

/// Point-in-time snapshot of heap availability and sampling overhead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapSample {
    /// Total free bytes across all heap blocks, or `None` if unsupported.
    pub total_free_bytes: Option<usize>,
    /// Size in bytes of the largest single contiguous free block, or `None` if unsupported.
    pub largest_free_block_bytes: Option<usize>,
    /// Measured sampling overhead in microseconds.
    pub sample_cost_us: u32,
}

impl HeapSample {
    /// Creates a sample with known total free bytes and largest contiguous block size.
    pub const fn known(
        total_free_bytes: usize,
        largest_free_block_bytes: usize,
        sample_cost_us: u32,
    ) -> Self {
        Self {
            total_free_bytes: Some(total_free_bytes),
            largest_free_block_bytes: Some(largest_free_block_bytes),
            sample_cost_us,
        }
    }

    /// Creates a sample indicating the allocator does not support heap introspection.
    pub const fn unknown(sample_cost_us: u32) -> Self {
        Self {
            total_free_bytes: None,
            largest_free_block_bytes: None,
            sample_cost_us,
        }
    }

    /// Returns `true` when both total free RAM and largest contiguous block are known.
    pub const fn is_known(&self) -> bool {
        self.total_free_bytes.is_some() && self.largest_free_block_bytes.is_some()
    }

    /// Assesses allocation risk for a contiguous request of `required_bytes`.
    pub const fn assess_large_alloc(&self, required_bytes: usize) -> AllocRisk {
        match (self.total_free_bytes, self.largest_free_block_bytes) {
            (Some(total), Some(largest)) => {
                if largest >= required_bytes {
                    AllocRisk::Ok
                } else if total >= required_bytes {
                    AllocRisk::Fragmented
                } else {
                    AllocRisk::OutOfMemory
                }
            }
            _ => AllocRisk::Unknown,
        }
    }

    /// Returns fragmentation ratio in permille (`0` = fully contiguous, `1000` = fully fragmented).
    ///
    /// Returns `None` when the sample is unknown or `total_free_bytes` is `0`.
    pub fn fragmentation_ratio_permille(&self) -> Option<u16> {
        let (total, largest) = (self.total_free_bytes?, self.largest_free_block_bytes?);
        if total == 0 {
            return None;
        }
        let usable = largest.min(total);
        let lost = total - usable;
        let ratio = (lost as u128).saturating_mul(1000) / (total as u128);
        Some(ratio as u16)
    }
}

/// Trait implemented by allocator-backed applications and simulators to expose heap state.
pub trait HeapProbe {
    /// Captures the current heap snapshot along with its sampling overhead.
    fn sample(&self) -> HeapSample;
}

/// Probe implementation for targets whose allocator cannot report heap metrics.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedHeapProbe;

impl HeapProbe for UnsupportedHeapProbe {
    fn sample(&self) -> HeapSample {
        HeapSample::unknown(0)
    }
}

/// Signed difference between two [`HeapSample`] snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapDelta {
    /// Snapshot captured before the transition.
    pub before: HeapSample,
    /// Snapshot captured after the transition.
    pub after: HeapSample,
    /// Change in total free bytes (`after - before`), if both samples report it.
    pub total_free_delta: Option<isize>,
    /// Change in largest contiguous free block (`after - before`), if both samples report it.
    pub largest_block_delta: Option<isize>,
}

impl HeapDelta {
    /// Computes the delta between `before` and `after` snapshots.
    pub fn between(before: HeapSample, after: HeapSample) -> Self {
        let diff = |b: Option<usize>, a: Option<usize>| match (b, a) {
            (Some(b), Some(a)) => Some(a as isize - b as isize),
            _ => None,
        };
        Self {
            before,
            after,
            total_free_delta: diff(before.total_free_bytes, after.total_free_bytes),
            largest_block_delta: diff(
                before.largest_free_block_bytes,
                after.largest_free_block_bytes,
            ),
        }
    }

    /// Returns the combined sampling overhead in microseconds for both snapshots.
    pub const fn total_sample_cost_us(&self) -> u32 {
        self.before
            .sample_cost_us
            .saturating_add(self.after.sample_cost_us)
    }
}

/// Heap delta paired with the lifecycle phase that caused it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapTransitionReport {
    /// Phase label for the measured operation.
    pub phase: PhaseTransition,
    /// Before/after heap delta and sampling overhead.
    pub delta: HeapDelta,
}

impl HeapTransitionReport {
    /// Runs `op` while capturing heap snapshots immediately before and after it.
    pub fn measure<P: HeapProbe, F: FnOnce() -> R, R>(
        probe: &P,
        phase: PhaseTransition,
        op: F,
    ) -> (R, Self) {
        let before = probe.sample();
        let result = op();
        let after = probe.sample();
        let report = Self {
            phase,
            delta: HeapDelta::between(before, after),
        };
        (result, report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    struct SequenceProbe<'a> {
        samples: &'a [HeapSample],
        idx: Cell<usize>,
    }

    impl<'a> SequenceProbe<'a> {
        fn new(samples: &'a [HeapSample]) -> Self {
            Self {
                samples,
                idx: Cell::new(0),
            }
        }
    }

    impl HeapProbe for SequenceProbe<'_> {
        fn sample(&self) -> HeapSample {
            let i = self.idx.get();
            self.idx.set(i.saturating_add(1));
            self.samples[i.min(self.samples.len() - 1)]
        }
    }

    #[test]
    fn distinguishes_contiguous_and_fragmented_layouts_with_same_total_free() {
        let contiguous = HeapSample::known(16_384, 16_384, 12);
        let fragmented = HeapSample::known(16_384, 4_096, 18);

        assert_eq!(contiguous.assess_large_alloc(8_192), AllocRisk::Ok);
        assert_eq!(fragmented.assess_large_alloc(8_192), AllocRisk::Fragmented);
        assert_eq!(fragmented.assess_large_alloc(20_000), AllocRisk::OutOfMemory);

        assert_eq!(contiguous.fragmentation_ratio_permille(), Some(0));
        assert_eq!(fragmented.fragmentation_ratio_permille(), Some(750));
    }

    #[test]
    fn unsupported_allocator_reports_unknown_and_preserves_sample_cost() {
        let probe = UnsupportedHeapProbe;
        let sample = probe.sample();
        assert!(!sample.is_known());
        assert_eq!(sample.assess_large_alloc(1_024), AllocRisk::Unknown);
        assert_eq!(sample.fragmentation_ratio_permille(), None);
        assert_eq!(sample.sample_cost_us, 0);

        let partial = HeapSample {
            total_free_bytes: Some(8_192),
            largest_free_block_bytes: None,
            sample_cost_us: 45,
        };
        assert!(!partial.is_known());
        assert_eq!(partial.assess_large_alloc(512), AllocRisk::Unknown);
        assert_eq!(partial.sample_cost_us, 45);
    }

    #[test]
    fn measures_asset_load_and_page_switch_deltas_with_overhead() {
        let samples = [
            HeapSample::known(32_768, 32_768, 10),
            HeapSample::known(24_576, 12_288, 14),
            HeapSample::known(24_576, 6_144, 15),
        ];
        let probe = SequenceProbe::new(&samples);

        let (val, asset_report) =
            HeapTransitionReport::measure(&probe, PhaseTransition::AssetLoad, || 42usize);
        assert_eq!(val, 42);
        assert_eq!(asset_report.phase, PhaseTransition::AssetLoad);
        assert_eq!(asset_report.delta.total_free_delta, Some(-8_192));
        assert_eq!(asset_report.delta.largest_block_delta, Some(-20_480));
        assert_eq!(asset_report.delta.total_sample_cost_us(), 24);

        let before_switch = samples[1];
        let after_switch = samples[2];
        let switch_delta = HeapDelta::between(before_switch, after_switch);
        assert_eq!(switch_delta.total_free_delta, Some(0));
        assert_eq!(switch_delta.largest_block_delta, Some(-6_144));
        assert_eq!(switch_delta.total_sample_cost_us(), 29);
        assert_eq!(after_switch.assess_large_alloc(8_192), AllocRisk::Fragmented);
    }

    #[test]
    fn fragmentation_ratio_handles_zero_and_clamped_bounds() {
        assert_eq!(HeapSample::known(0, 0, 1).fragmentation_ratio_permille(), None);
        assert_eq!(
            HeapSample::known(4_096, 8_192, 1).fragmentation_ratio_permille(),
            Some(0)
        );
    }
}
