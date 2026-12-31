//! `#![no_std]` data-cache maintenance contract for CPU ↔ DMA visibility boundaries.
//!
//! Defines the minimal interface for board backends that sit behind a non-coherent D-cache:
//! - [`DmaCacheOps::clean_for_dma`]: CPU write → DMA read (flush dirty lines to backing RAM).
//! - [`DmaCacheOps::invalidate_after_dma`]: DMA write → CPU read (discard stale lines so the CPU
//!   re-reads from backing RAM).
//! - [`DmaCacheOps::clean_and_invalidate`]: flush dirty bytes before invalidating, required when
//!   a DMA buffer shares a leading or trailing cache line with another CPU-modified object.
//! - [`NoCache`]: zero-cost no-op implementation for platforms without a data cache.
//! - [`CacheLineRange`]: checked cache-line alignment helper (handles zero-length ranges safely).
//! - [`DualCopyModel`]: host/test dual-copy memory model verifying stale reads, shared boundary
//!   cache lines, and zero-length no-ops without hardware.
//!
//! Host simulation via [`DualCopyModel`] is strictly separate from on-target D-cache measurement.

/// Cache-line aligned byte range `[start, end)` covering a buffer of `len` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CacheLineRange {
    /// Inclusive aligned start address.
    pub start: usize,
    /// Exclusive aligned end address (`end >= start`).
    pub end: usize,
    /// Cache line size in bytes (power of two).
    pub line_size: usize,
}

impl CacheLineRange {
    /// Computes the smallest cache-line aligned range covering `[addr, addr + len)`.
    ///
    /// Returns `None` if `line_size` is not a power of two or if address arithmetic overflows.
    /// For `len == 0`, returns an empty range (`is_empty() == true`) so maintenance is a no-op.
    #[inline]
    pub const fn align(addr: usize, len: usize, line_size: usize) -> Option<Self> {
        if !line_size.is_power_of_two() {
            return None;
        }
        if len == 0 {
            return Some(Self {
                start: addr,
                end: addr,
                line_size,
            });
        }
        let mask = line_size - 1;
        let start = addr & !mask;
        let Some(raw_end) = addr.checked_add(len) else {
            return None;
        };
        let Some(end_plus) = raw_end.checked_add(mask) else {
            return None;
        };
        let end = end_plus & !mask;
        Some(Self {
            start,
            end,
            line_size,
        })
    }

    /// Returns `true` when `addr` and `len` are both exact multiples of `line_size`.
    #[inline]
    pub const fn is_aligned(addr: usize, len: usize, line_size: usize) -> bool {
        if !line_size.is_power_of_two() {
            return false;
        }
        let mask = line_size - 1;
        (addr & mask) == 0 && (len & mask) == 0
    }

    /// Returns `true` if this range covers zero bytes.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Aligned byte length covered by this range.
    #[inline]
    pub const fn len(&self) -> usize {
        self.end - self.start
    }

    /// Number of cache lines spanned by this range.
    #[inline]
    pub const fn line_count(&self) -> usize {
        if self.is_empty() {
            0
        } else {
            (self.end - self.start) / self.line_size
        }
    }
}

/// Platform data-cache maintenance operations for DMA buffers.
pub trait DmaCacheOps {
    /// Data cache line size in bytes (`1` for [`NoCache`]).
    const LINE_SIZE: usize;

    /// Ensures CPU writes in `[addr, addr + len)` are visible to a subsequent DMA read.
    fn clean_for_dma(&mut self, addr: usize, len: usize);

    /// Ensures DMA writes in `[addr, addr + len)` are visible to a subsequent CPU read.
    ///
    /// Note: on hardware where `[addr, addr + len)` shares its first or last cache line with an
    /// adjacent dirty object, callers must either align the DMA buffer to `Self::LINE_SIZE` or
    /// use [`Self::clean_and_invalidate`].
    fn invalidate_after_dma(&mut self, addr: usize, len: usize);

    /// Cleans dirty lines before invalidating so adjacent pending CPU writes on shared boundary
    /// cache lines are not lost.
    fn clean_and_invalidate(&mut self, addr: usize, len: usize);
}

/// Zero-cost no-op cache backend for platforms without a data cache (default behavior).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoCache;

impl DmaCacheOps for NoCache {
    const LINE_SIZE: usize = 1;

    #[inline]
    fn clean_for_dma(&mut self, _addr: usize, _len: usize) {}

    #[inline]
    fn invalidate_after_dma(&mut self, _addr: usize, _len: usize) {}

    #[inline]
    fn clean_and_invalidate(&mut self, _addr: usize, _len: usize) {}
}

/// Minimal dual-copy memory model for host-side verification of CPU ↔ DMA visibility.
///
/// Tracks separate backing RAM (`dma_ram`) and per-line CPU cache state (`cache`, `valid`,
/// `dirty`) so tests can deterministically reproduce stale reads, un-cleaned DMA reads, and
/// shared-line clobbering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DualCopyModel<const LINES: usize, const LINE_SIZE: usize> {
    dma_ram: [[u8; LINE_SIZE]; LINES],
    cache: [[u8; LINE_SIZE]; LINES],
    valid: [bool; LINES],
    dirty: [bool; LINES],
}

impl<const LINES: usize, const LINE_SIZE: usize> Default for DualCopyModel<LINES, LINE_SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const LINES: usize, const LINE_SIZE: usize> DualCopyModel<LINES, LINE_SIZE> {
    /// Creates a zero-initialized dual-copy model with all cache lines invalid and clean.
    pub const fn new() -> Self {
        Self {
            dma_ram: [[0u8; LINE_SIZE]; LINES],
            cache: [[0u8; LINE_SIZE]; LINES],
            valid: [false; LINES],
            dirty: [false; LINES],
        }
    }

    /// Writes a byte from the CPU into the D-cache (write-back; does not immediately update RAM).
    pub fn cpu_write(&mut self, addr: usize, value: u8) {
        let (line, off) = self.split_addr(addr);
        if !self.valid[line] {
            self.cache[line] = self.dma_ram[line];
            self.valid[line] = true;
        }
        self.cache[line][off] = value;
        self.dirty[line] = true;
    }

    /// Reads a byte as seen by the CPU (serves from cache if valid, otherwise fills from RAM).
    pub fn cpu_read(&mut self, addr: usize) -> u8 {
        let (line, off) = self.split_addr(addr);
        if !self.valid[line] {
            self.cache[line] = self.dma_ram[line];
            self.valid[line] = true;
            self.dirty[line] = false;
        }
        self.cache[line][off]
    }

    /// Writes a byte directly to backing RAM as a DMA peripheral would.
    pub fn dma_write(&mut self, addr: usize, value: u8) {
        let (line, off) = self.split_addr(addr);
        self.dma_ram[line][off] = value;
    }

    /// Reads a byte directly from backing RAM as a DMA peripheral would.
    pub fn dma_read(&self, addr: usize) -> u8 {
        let (line, off) = self.split_addr(addr);
        self.dma_ram[line][off]
    }

    #[inline]
    fn split_addr(&self, addr: usize) -> (usize, usize) {
        assert!(LINE_SIZE.is_power_of_two(), "LINE_SIZE must be a power of two");
        let line = addr / LINE_SIZE;
        let off = addr % LINE_SIZE;
        assert!(line < LINES, "address out of bounds for DualCopyModel");
        (line, off)
    }

    fn for_each_line(&mut self, addr: usize, len: usize, mut f: impl FnMut(&mut Self, usize)) {
        let range = CacheLineRange::align(addr, len, LINE_SIZE)
            .expect("invalid cache-line range or overflow");
        if range.is_empty() {
            return;
        }
        let first = range.start / LINE_SIZE;
        let last = range.end / LINE_SIZE;
        assert!(last <= LINES, "cache maintenance range out of bounds");
        for line in first..last {
            f(self, line);
        }
    }
}

impl<const LINES: usize, const LINE_SIZE: usize> DmaCacheOps for DualCopyModel<LINES, LINE_SIZE> {
    const LINE_SIZE: usize = LINE_SIZE;

    fn clean_for_dma(&mut self, addr: usize, len: usize) {
        self.for_each_line(addr, len, |this, line| {
            if this.valid[line] && this.dirty[line] {
                this.dma_ram[line] = this.cache[line];
                this.dirty[line] = false;
            }
        });
    }

    fn invalidate_after_dma(&mut self, addr: usize, len: usize) {
        self.for_each_line(addr, len, |this, line| {
            this.valid[line] = false;
            this.dirty[line] = false;
        });
    }

    fn clean_and_invalidate(&mut self, addr: usize, len: usize) {
        self.for_each_line(addr, len, |this, line| {
            if this.valid[line] && this.dirty[line] {
                this.dma_ram[line] = this.cache[line];
            }
            this.valid[line] = false;
            this.dirty[line] = false;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_handles_zero_len_and_unaligned_bounds() {
        let empty = CacheLineRange::align(17, 0, 32).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.line_count(), 0);

        let r = CacheLineRange::align(16, 40, 32).unwrap();
        assert_eq!(r.start, 0);
        assert_eq!(r.end, 64);
        assert_eq!(r.line_count(), 2);

        assert!(CacheLineRange::is_aligned(32, 64, 32));
        assert!(!CacheLineRange::is_aligned(33, 64, 32));
        assert!(!CacheLineRange::is_aligned(32, 63, 32));
        assert!(CacheLineRange::align(0, 8, 3).is_none());
    }

    #[test]
    fn stale_read_negative_and_invalidate_fix() {
        let mut m = DualCopyModel::<4, 16>::new();
        // Prime CPU cache line 0 with old value 0x11.
        m.dma_write(0, 0x11);
        assert_eq!(m.cpu_read(0), 0x11);

        // DMA writes new value 0xAA directly to backing RAM.
        m.dma_write(0, 0xAA);
        // Without invalidate, CPU reads stale data.
        assert_eq!(m.cpu_read(0), 0x11);

        // After invalidate, CPU reads updated value.
        m.invalidate_after_dma(0, 16);
        assert_eq!(m.cpu_read(0), 0xAA);
    }

    #[test]
    fn cpu_write_clean_for_dma_visibility() {
        let mut m = DualCopyModel::<4, 16>::new();
        m.cpu_write(16, 0x5A);
        // Before clean, DMA still sees 0x00 in backing RAM.
        assert_eq!(m.dma_read(16), 0x00);

        m.clean_for_dma(16, 16);
        assert_eq!(m.dma_read(16), 0x5A);
    }

    #[test]
    fn shared_boundary_lines_preserve_adjacent_dirty_writes() {
        let mut m = DualCopyModel::<4, 16>::new();
        // Adjacent CPU objects share line 0 (byte 0) and line 2 (byte 47) with DMA range [8, 40).
        m.cpu_write(0, 0xFE);
        m.cpu_write(47, 0xED);

        // clean_and_invalidate must flush adjacent dirty bytes before discarding cache lines.
        m.clean_and_invalidate(8, 32);
        assert_eq!(m.dma_read(0), 0xFE);
        assert_eq!(m.dma_read(47), 0xED);
        assert_eq!(m.cpu_read(0), 0xFE);
        assert_eq!(m.cpu_read(47), 0xED);
    }

    #[test]
    fn zero_length_maintenance_is_noop() {
        let mut m = DualCopyModel::<2, 16>::new();
        m.cpu_write(0, 0x33);
        m.clean_for_dma(0, 0);
        assert_eq!(m.dma_read(0), 0x00);
        m.invalidate_after_dma(0, 0);
        assert_eq!(m.cpu_read(0), 0x33);
    }

    #[test]
    fn no_cache_backend_is_noop() {
        let mut nc = NoCache;
        assert_eq!(NoCache::LINE_SIZE, 1);
        nc.clean_for_dma(0, 64);
        nc.invalidate_after_dma(0, 64);
        nc.clean_and_invalidate(0, 64);
    }
}
