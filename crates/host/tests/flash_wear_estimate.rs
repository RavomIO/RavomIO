//! Virtual Flash/NVS write-amplification and endurance estimate tests (Refs #174).
//!
//! All endurance numbers produced here are **simulated host-side estimates** based
//! on typical NOR Flash datasheet assumptions (e.g. 100,000 P/E cycles/sector),
//! NOT measured hardware lifetime on a physical board.
//!
//! Estimation formula (wear-leveled across `sector_count` sectors):
//! ```text
//! total_erase_budget = sector_count * endurance_cycles_per_sector
//! estimated_days     = total_erase_budget / erases_per_day
//! write_amplification = (payload_bytes + metadata_bytes + gc_moved_bytes) / payload_bytes
//! ```
//! Assumptions:
//! - Typical SPI/internal NOR Flash endurance: 100,000 erase cycles per sector
//!   (source: common vendor datasheets such as Winbond W25Qxx / GigaDevice GD25Qxx
//!   "Minimum 100,000 program/erase cycles per sector"; ST/ESP/RISC-V internal Flash
//!   can be lower, e.g. 10,000 cycles, so callers pass the target parameter explicitly).
//! - Uniform wear leveling across all `sector_count` sectors.
//! - Constant daily workload (`erases_per_day` derived from replayed trace).
//! - Zero power-loss recovery overhead beyond normal sector GC.

use std::collections::BTreeMap;

/// Counters tracked by the virtual NVS simulator.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct WearStats {
    write_calls: usize,
    skipped_unchanged: usize,
    committed_writes: usize,
    payload_bytes: usize,
    metadata_bytes: usize,
    gc_moved_bytes: usize,
    sector_erases: usize,
}

impl WearStats {
    fn total_flash_bytes_written(&self) -> usize {
        self.payload_bytes + self.metadata_bytes + self.gc_moved_bytes
    }

    fn write_amplification(&self) -> f64 {
        if self.payload_bytes == 0 {
            0.0
        } else {
            self.total_flash_bytes_written() as f64 / self.payload_bytes as f64
        }
    }
}

/// Minimal append-only multi-sector virtual NVS model inspired by Zephyr NVS.
struct VirtualNvs {
    sector_count: usize,
    sector_size: usize,
    record_header_bytes: usize,
    skip_unchanged: bool,
    active_sector: usize,
    active_used: usize,
    /// Latest committed value per key.
    latest: BTreeMap<u16, Vec<u8>>,
    stats: WearStats,
}

impl VirtualNvs {
    fn new(
        sector_count: usize,
        sector_size: usize,
        record_header_bytes: usize,
        skip_unchanged: bool,
    ) -> Self {
        assert!(
            sector_count >= 2,
            "need at least 2 sectors for cross-sector reclaim"
        );
        Self {
            sector_count,
            sector_size,
            record_header_bytes,
            skip_unchanged,
            active_sector: 0,
            active_used: 0,
            latest: BTreeMap::new(),
            stats: WearStats::default(),
        }
    }

    fn set(&mut self, key: u16, value: &[u8]) {
        self.stats.write_calls += 1;

        if self.skip_unchanged
            && let Some(prev) = self.latest.get(&key)
            && prev.as_slice() == value
        {
            self.stats.skipped_unchanged += 1;
            return;
        }

        let record_len = self.record_header_bytes + value.len();
        assert!(
            record_len <= self.sector_size,
            "record size ({record_len}) exceeds sector size ({})",
            self.sector_size
        );

        if self.active_used + record_len > self.sector_size {
            self.reclaim_and_advance();
        }

        self.active_used += record_len;
        self.latest.insert(key, value.to_vec());
        self.stats.committed_writes += 1;
        self.stats.payload_bytes += value.len();
        self.stats.metadata_bytes += self.record_header_bytes;
    }

    fn reclaim_and_advance(&mut self) {
        // Rotate to the next sector, erase it, and copy all live keys into it.
        self.active_sector = (self.active_sector + 1) % self.sector_count;
        self.stats.sector_erases += 1;
        self.active_used = 0;

        let live_bytes: usize = self
            .latest
            .values()
            .map(|v| self.record_header_bytes + v.len())
            .sum();
        assert!(
            live_bytes <= self.sector_size,
            "live data ({live_bytes}) exceeds single sector size ({})",
            self.sector_size
        );

        self.active_used = live_bytes;
        self.stats.gc_moved_bytes += live_bytes;
    }

    fn estimated_lifetime_days(&self, erases_per_day: f64, endurance_cycles_per_sector: u64) -> f64 {
        if erases_per_day <= 0.0 {
            return f64::INFINITY;
        }
        let total_erase_budget = (self.sector_count as f64) * (endurance_cycles_per_sector as f64);
        total_erase_budget / erases_per_day
    }
}

const KEY_BRIGHTNESS: u16 = 1;
const KEY_THEME: u16 = 2;
const NOR_FLASH_ENDURANCE_CYCLES: u64 = 100_000;

#[test]
fn repeated_same_value_skips_write_and_avoids_erase() {
    let mut nvs_skip = VirtualNvs::new(2, 64, 8, true);
    let mut nvs_always = VirtualNvs::new(2, 64, 8, false);

    for _ in 0..20 {
        nvs_skip.set(KEY_BRIGHTNESS, &[80]);
        nvs_always.set(KEY_BRIGHTNESS, &[80]);
    }

    assert_eq!(nvs_skip.stats.write_calls, 20);
    assert_eq!(nvs_skip.stats.skipped_unchanged, 19);
    assert_eq!(nvs_skip.stats.committed_writes, 1);
    assert_eq!(nvs_skip.stats.payload_bytes, 1);
    assert_eq!(nvs_skip.stats.metadata_bytes, 8);
    assert_eq!(nvs_skip.stats.gc_moved_bytes, 0);
    assert_eq!(nvs_skip.stats.sector_erases, 0);

    // Without skip-on-unchanged, the same 20 calls trigger multiple sector erases.
    assert_eq!(nvs_always.stats.committed_writes, 20);
    assert_eq!(nvs_always.stats.skipped_unchanged, 0);
    assert!(nvs_always.stats.sector_erases >= 2);
}

#[test]
fn change_then_revert_writes_new_and_original_values() {
    let mut nvs = VirtualNvs::new(2, 128, 8, true);

    // Initial state, change, revert back to original, then repeat original.
    nvs.set(KEY_THEME, &[0]); // committed (light)
    nvs.set(KEY_THEME, &[1]); // committed (dark)
    nvs.set(KEY_THEME, &[0]); // committed (reverted to light)
    nvs.set(KEY_THEME, &[0]); // skipped (unchanged)

    assert_eq!(nvs.stats.write_calls, 4);
    assert_eq!(nvs.stats.committed_writes, 3);
    assert_eq!(nvs.stats.skipped_unchanged, 1);
    assert_eq!(nvs.stats.payload_bytes, 3);
    assert_eq!(nvs.stats.metadata_bytes, 24);
    assert_eq!(nvs.stats.sector_erases, 0);
    assert_eq!(nvs.latest.get(&KEY_THEME).map(Vec::as_slice), Some(&[0][..]));
}

#[test]
fn cross_sector_reclaim_tracks_gc_and_erases() {
    // 2 sectors * 64 bytes, 8-byte record header (key + len + seq/crc), skip unchanged on.
    let mut nvs = VirtualNvs::new(2, 64, 8, true);

    // Replay a typical brightness-drag + theme-switch trace (like #53 settings workloads).
    for step in 0u8..30 {
        nvs.set(KEY_BRIGHTNESS, &[step * 3]);
        if step % 5 == 0 {
            nvs.set(KEY_THEME, &[step % 2]);
        }
    }

    assert_eq!(nvs.stats.write_calls, 36);
    assert_eq!(nvs.stats.committed_writes, 36);
    assert_eq!(nvs.stats.payload_bytes, 36);
    assert_eq!(nvs.stats.metadata_bytes, 36 * 8);
    assert!(nvs.stats.gc_moved_bytes > 0);
    assert!(nvs.stats.sector_erases > 0);
    assert!(nvs.stats.sector_erases < nvs.stats.write_calls);
    assert!(nvs.stats.write_amplification() > 1.0);

    // Simulated lifetime check using the documented formula:
    // total_erase_budget = sector_count * endurance_cycles_per_sector = 200,000
    // If this trace represents one day's activity:
    let estimated_days =
        nvs.estimated_lifetime_days(nvs.stats.sector_erases as f64, NOR_FLASH_ENDURANCE_CYCLES);
    let expected_days = (2 * NOR_FLASH_ENDURANCE_CYCLES) as f64 / (nvs.stats.sector_erases as f64);
    assert!((estimated_days - expected_days).abs() < f64::EPSILON);
    assert!(estimated_days > 1_000.0);
}
