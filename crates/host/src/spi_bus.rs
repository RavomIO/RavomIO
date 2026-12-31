//! Optional virtual SPI display bus for deterministic host-side latency simulation.
//!
//! **Model scope & assumptions (host simulation only, NOT board measurement):**
//! - Models payload transfer time as `(payload_bytes * bits_per_byte * 1e9) / clock_hz`
//!   using exact integer division (truncating sub-nanosecond fractions).
//! - Adds a configurable fixed `window_overhead_ns` per window/flush command to account
//!   for CASET/RASET/RAMWR setup and D/C switching.
//! - When `double_buffered` is `false` (default), each `submit_window` blocks and advances
//!   `virtual_time_ns` by the full window cost.
//! - When `double_buffered` is `true`, transfers run asynchronously on the virtual bus
//!   and overlap with CPU work advanced via [`VirtualSpiBus::advance_cpu_ns`] without
//!   double-counting overlapped time.
//! - Does not model physical SPI jitter, flash/PSRAM contention, DMA arbitration, or
//!   panel TE/refresh-rate synchronization.

use ravomio_ui::IRect;

use crate::OsPal;

/// Configuration for [`VirtualSpiBus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpiBusConfig {
    /// SPI clock frequency in Hz (e.g. `20_000_000` for 20 MHz, `40_000_000` for 40 MHz).
    pub clock_hz: u64,
    /// Bits transmitted per payload byte (default `8`).
    pub bits_per_byte: u64,
    /// Fixed command/window setup overhead in nanoseconds per flush window (default `0`).
    pub window_overhead_ns: u64,
    /// Enable double-buffered transfer overlap with CPU work (default `false`).
    pub double_buffered: bool,
}

impl Default for SpiBusConfig {
    fn default() -> Self {
        Self {
            clock_hz: 40_000_000,
            bits_per_byte: 8,
            window_overhead_ns: 0,
            double_buffered: false,
        }
    }
}

impl SpiBusConfig {
    /// Ideal SPI bus preset with zero fixed window overhead.
    pub const fn ideal(clock_hz: u64) -> Self {
        Self {
            clock_hz,
            bits_per_byte: 8,
            window_overhead_ns: 0,
            double_buffered: false,
        }
    }
}

/// Snapshot of cumulative virtual SPI bus statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpiTransferStats {
    pub window_count: u64,
    pub payload_bytes: u64,
    pub total_transfer_ns: u64,
    pub virtual_time_ns: u64,
    pub busy_until_ns: u64,
    pub overlap_saved_ns: u64,
}

/// Deterministic virtual SPI display bus that advances virtual time by payload, window,
/// and transfer-overlap costs.
#[derive(Debug, Clone)]
pub struct VirtualSpiBus {
    config: SpiBusConfig,
    window_count: u64,
    payload_bytes: u64,
    total_transfer_ns: u64,
    virtual_time_ns: u64,
    busy_until_ns: u64,
    overlap_saved_ns: u64,
}

impl VirtualSpiBus {
    /// Creates a new virtual SPI bus with the given configuration.
    pub const fn new(config: SpiBusConfig) -> Self {
        Self {
            config,
            window_count: 0,
            payload_bytes: 0,
            total_transfer_ns: 0,
            virtual_time_ns: 0,
            busy_until_ns: 0,
            overlap_saved_ns: 0,
        }
    }

    /// Returns the active bus configuration.
    #[inline]
    pub const fn config(&self) -> SpiBusConfig {
        self.config
    }

    /// Computes the ideal transfer duration in nanoseconds for `payload_bytes` plus window overhead.
    pub fn transfer_duration_ns(&self, payload_bytes: u64) -> u64 {
        let clock = self.config.clock_hz.max(1) as u128;
        let bits = (payload_bytes as u128).saturating_mul(self.config.bits_per_byte.max(1) as u128);
        let payload_ns = bits.saturating_mul(1_000_000_000) / clock;
        (payload_ns as u64).saturating_add(self.config.window_overhead_ns)
    }

    /// Submits a single display window transfer of `payload_bytes`.
    ///
    /// Returns the window's individual transfer duration in nanoseconds.
    pub fn submit_window(&mut self, payload_bytes: u64) -> u64 {
        let dur_ns = self.transfer_duration_ns(payload_bytes);
        let start_ns = self.virtual_time_ns.max(self.busy_until_ns);
        self.busy_until_ns = start_ns.saturating_add(dur_ns);
        self.window_count = self.window_count.saturating_add(1);
        self.payload_bytes = self.payload_bytes.saturating_add(payload_bytes);
        self.total_transfer_ns = self.total_transfer_ns.saturating_add(dur_ns);

        if !self.config.double_buffered {
            self.virtual_time_ns = self.busy_until_ns;
        }
        dur_ns
    }

    /// Submits a rectangular window transfer with `bytes_per_pixel`.
    /// Empty rectangles are ignored and return `0`.
    pub fn submit_rect(&mut self, rect: IRect, bytes_per_pixel: u64) -> u64 {
        if rect.is_empty() {
            return 0;
        }
        let pixels = (rect.width().max(0) as u64).saturating_mul(rect.height().max(0) as u64);
        self.submit_window(pixels.saturating_mul(bytes_per_pixel))
    }

    /// Advances the virtual CPU clock by `cpu_ns`.
    ///
    /// When the virtual SPI bus is currently busy (e.g. in double-buffered mode),
    /// the overlapping interval is recorded in `overlap_saved_ns` and is not
    /// double-counted when [`wait_idle`](Self::wait_idle) is called.
    pub fn advance_cpu_ns(&mut self, cpu_ns: u64) {
        let old_time = self.virtual_time_ns;
        let new_time = old_time.saturating_add(cpu_ns);
        if old_time < self.busy_until_ns {
            let overlap_end = new_time.min(self.busy_until_ns);
            self.overlap_saved_ns = self
                .overlap_saved_ns
                .saturating_add(overlap_end.saturating_sub(old_time));
        }
        self.virtual_time_ns = new_time;
    }

    /// Blocks until all queued transfers finish, returning the resulting `virtual_time_ns`.
    pub fn wait_idle(&mut self) -> u64 {
        if self.virtual_time_ns < self.busy_until_ns {
            self.virtual_time_ns = self.busy_until_ns;
        }
        self.virtual_time_ns
    }

    /// Returns a snapshot of current transfer statistics.
    pub const fn stats(&self) -> SpiTransferStats {
        SpiTransferStats {
            window_count: self.window_count,
            payload_bytes: self.payload_bytes,
            total_transfer_ns: self.total_transfer_ns,
            virtual_time_ns: self.virtual_time_ns,
            busy_until_ns: self.busy_until_ns,
            overlap_saved_ns: self.overlap_saved_ns,
        }
    }

    /// Resets all counters and the virtual clock to zero.
    pub fn reset(&mut self) {
        self.window_count = 0;
        self.payload_bytes = 0;
        self.total_transfer_ns = 0;
        self.virtual_time_ns = 0;
        self.busy_until_ns = 0;
        self.overlap_saved_ns = 0;
    }

    /// Synchronizes an [`OsPal`] virtual millisecond clock with this bus's `virtual_time_ns`.
    #[inline]
    pub fn sync_pal_ms(&self, pal: &mut OsPal) {
        pal.set_virtual_ms((self.virtual_time_ns / 1_000_000) as u32);
    }

    /// Formats a human-readable report explicitly stating model assumptions.
    pub fn format_report(&self) -> String {
        let s = self.stats();
        format!(
            "[host-sim virtual-spi] clock={}Hz bits/byte={} overhead={}ns double_buffered={} | windows={} payload={}B transfer_ns={} virtual_time_ns={} overlap_saved_ns={} | assumptions: ideal host model, integer ns division, no physical jitter/TE/arbitration (not board measurement)",
            self.config.clock_hz,
            self.config.bits_per_byte,
            self.config.window_overhead_ns,
            self.config.double_buffered,
            s.window_count,
            s.payload_bytes,
            s.total_transfer_ns,
            s.virtual_time_ns,
            s.overlap_saved_ns,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ideal_fullscreen_20mhz_and_40mhz_match_formula() {
        // 240 x 320 RGB565 (2 bytes/pixel) = 153_600 bytes = 1_228_800 bits
        let rect = IRect::new(0, 0, 240, 320);

        let mut bus20 = VirtualSpiBus::new(SpiBusConfig::ideal(20_000_000));
        let dur20 = bus20.submit_rect(rect, 2);
        assert_eq!(dur20, 61_440_000);
        assert_eq!(bus20.stats().virtual_time_ns, 61_440_000);
        assert_eq!(bus20.stats().payload_bytes, 153_600);

        let mut bus40 = VirtualSpiBus::new(SpiBusConfig::ideal(40_000_000));
        let dur40 = bus40.submit_rect(rect, 2);
        assert_eq!(dur40, 30_720_000);
        assert_eq!(bus40.stats().virtual_time_ns, 30_720_000);
        assert_eq!(dur20, dur40 * 2);

        let report = bus40.format_report();
        assert!(report.contains("host-sim virtual-spi"));
        assert!(report.contains("assumptions:"));
        assert!(report.contains("not board measurement"));
    }

    #[test]
    fn same_pixels_more_windows_is_slower() {
        let cfg = SpiBusConfig {
            clock_hz: 40_000_000,
            bits_per_byte: 8,
            window_overhead_ns: 20_000, // 20 us per window command setup
            double_buffered: false,
        };

        let mut single = VirtualSpiBus::new(cfg);
        single.submit_rect(IRect::new(0, 0, 240, 100), 2);

        let mut multi = VirtualSpiBus::new(cfg);
        for strip in 0..10 {
            multi.submit_rect(IRect::new(0, strip * 10, 240, 10), 2);
        }

        assert_eq!(single.stats().payload_bytes, multi.stats().payload_bytes);
        assert!(multi.stats().virtual_time_ns > single.stats().virtual_time_ns);
        assert_eq!(
            multi.stats().virtual_time_ns - single.stats().virtual_time_ns,
            9 * 20_000
        );
    }

    #[test]
    fn double_buffered_overlap_does_not_double_count() {
        let cfg = SpiBusConfig {
            clock_hz: 40_000_000,
            bits_per_byte: 8,
            window_overhead_ns: 0,
            double_buffered: true,
        };

        let mut bus = VirtualSpiBus::new(cfg);
        let tx_ns = bus.submit_rect(IRect::new(0, 0, 240, 320), 2); // 30_720_000 ns
        assert_eq!(bus.stats().virtual_time_ns, 0);

        // CPU renders next frame for 10 ms while DMA/SPI transmits
        bus.advance_cpu_ns(10_000_000);
        assert_eq!(bus.stats().virtual_time_ns, 10_000_000);
        assert_eq!(bus.stats().overlap_saved_ns, 10_000_000);

        // Wait for remaining SPI transfer (20.72 ms) -> total is 30.72 ms, NOT 40.72 ms
        let final_ns = bus.wait_idle();
        assert_eq!(final_ns, tx_ns);
        assert_eq!(bus.stats().virtual_time_ns, 30_720_000);
    }

    #[test]
    fn sync_pal_ms_updates_virtual_clock() {
        let mut bus = VirtualSpiBus::new(SpiBusConfig::ideal(20_000_000));
        let mut pal = OsPal::new_virtual(240, 320, 0);
        bus.submit_rect(IRect::new(0, 0, 240, 320), 2); // 61.44 ms
        bus.sync_pal_ms(&mut pal);
        assert_eq!(ravomio_ui::pal::Pal::now_ms(&pal), 61);
    }
}
