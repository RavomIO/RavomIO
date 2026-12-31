//! Opt-in fair scheduling helpers for sharing an SPI bus between display flushes and touch polling.
//!
//! Only boards with a hardware chip-select (`CS`) line that explicitly opt into sharing may
//! construct a [`SliceConfig`]. CS-less targets (such as CATCAT) are rejected by default via
//! [`BusCapabilities::csless_exclusive`].
//!
//! The module is `#![no_std]` and zero-allocation so both firmware and host simulations can share
//! the same window-recovery and fairness evaluation logic.

/// Hardware and board-policy capabilities governing SPI bus sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct BusCapabilities {
    /// Whether the display exposes a dedicated hardware chip-select (`CS`) line.
    pub has_chip_select: bool,
    /// Whether board policy permits interleaving touch transactions with display flushes.
    pub allow_sharing: bool,
}

impl BusCapabilities {
    /// Default capability profile for CS-less displays (e.g. CATCAT): sharing is disabled.
    #[inline]
    pub const fn csless_exclusive() -> Self {
        Self {
            has_chip_select: false,
            allow_sharing: false,
        }
    }

    /// Capability profile for boards with a hardware `CS` line that opt into shared SPI access.
    #[inline]
    pub const fn shared_with_cs() -> Self {
        Self {
            has_chip_select: true,
            allow_sharing: true,
        }
    }

    /// Returns `true` only when the bus has a hardware `CS` line and sharing is enabled.
    #[inline]
    pub const fn can_share(&self) -> bool {
        self.has_chip_select && self.allow_sharing
    }
}

/// Reason a shared SPI scheduling configuration was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ShareError {
    /// The display lacks a hardware chip-select (`CS`) line.
    NoChipSelect,
    /// Board policy explicitly disables sharing on this bus.
    SharingDisabled,
    /// `rows_per_slice` must be greater than zero.
    InvalidRowsPerSlice,
}

/// Validated row-slice budget for yielding a shared SPI bus to touch transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SliceConfig {
    rows_per_slice: u16,
}

impl SliceConfig {
    /// Validate `caps` and `rows_per_slice`, rejecting unsupported hardware or disabled boards.
    pub const fn new(rows_per_slice: u16, caps: BusCapabilities) -> Result<Self, ShareError> {
        if !caps.has_chip_select {
            return Err(ShareError::NoChipSelect);
        }
        if !caps.allow_sharing {
            return Err(ShareError::SharingDisabled);
        }
        if rows_per_slice == 0 {
            return Err(ShareError::InvalidRowsPerSlice);
        }
        Ok(Self { rows_per_slice })
    }

    /// Maximum number of display rows transmitted before yielding the SPI bus.
    #[inline]
    pub const fn rows_per_slice(&self) -> u16 {
        self.rows_per_slice
    }
}

/// Axis-aligned display write window (`x`, `y`, `w`, `h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct WindowRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

/// Tracks progress across a display write window so it can be restored after yielding the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowCursor {
    window: WindowRect,
    next_row: u16,
}

impl WindowCursor {
    /// Start a new display write window at row offset `0`.
    #[inline]
    pub const fn new(window: WindowRect) -> Self {
        Self {
            window,
            next_row: 0,
        }
    }

    /// Returns `true` when every row in the window has been flushed.
    #[inline]
    pub const fn is_complete(&self) -> bool {
        self.next_row >= self.window.h
    }

    /// Remaining rows left to flush in the current window.
    #[inline]
    pub const fn remaining_rows(&self) -> u16 {
        self.window.h.saturating_sub(self.next_row)
    }

    /// Sub-window to restore when re-acquiring the SPI bus after a touch transaction.
    #[inline]
    pub const fn resume_window(&self) -> Option<WindowRect> {
        if self.is_complete() {
            None
        } else {
            Some(WindowRect {
                x: self.window.x,
                y: self.window.y.saturating_add(self.next_row),
                w: self.window.w,
                h: self.remaining_rows(),
            })
        }
    }

    /// Returns the next slice window capped at `max_rows`, advancing the cursor.
    pub fn next_slice(&mut self, max_rows: u16) -> Option<WindowRect> {
        if self.is_complete() || max_rows == 0 {
            return None;
        }
        let rows = self.remaining_rows().min(max_rows);
        let slice = WindowRect {
            x: self.window.x,
            y: self.window.y.saturating_add(self.next_row),
            w: self.window.w,
            h: rows,
        };
        self.next_row = self.next_row.saturating_add(rows);
        Some(slice)
    }
}

/// Parameters for a deterministic host simulation of continuous fullscreen flush + periodic touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimParams {
    /// Display height in rows (e.g. `240`).
    pub height: u16,
    /// Rows flushed per slice before yielding the SPI bus.
    pub rows_per_slice: u16,
    /// Time in microseconds to transfer one display row.
    pub row_us: u32,
    /// Time in microseconds to issue/restore a display address window (`CASET`/`RASET`/`RAMWR`).
    pub window_setup_us: u32,
    /// Time in microseconds to complete one touch SPI transaction.
    pub touch_us: u32,
    /// Period in microseconds between touch requests.
    pub touch_interval_us: u32,
    /// Number of consecutive fullscreen frames to simulate.
    pub frames: u32,
}

/// Summary metrics produced by [`simulate_shared_spi`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimReport {
    /// Total simulated elapsed time in microseconds.
    pub total_time_us: u64,
    /// Total display rows flushed (`frames * height`).
    pub total_rows: u64,
    /// Number of window-restore commands issued after yielding to touch.
    pub window_restores: u32,
    /// Number of touch requests served.
    pub touch_count: usize,
    /// 95th-percentile touch wait latency in microseconds.
    pub touch_wait_p95_us: u32,
    /// Worst-case touch wait latency in microseconds.
    pub touch_wait_max_us: u32,
    /// Display throughput in rows per second.
    pub throughput_rows_per_sec: u64,
}

/// Simulate continuous fullscreen display flushes interleaved with periodic touch requests.
///
/// `waits_buf` stores per-request wait durations (in microseconds) and is sorted in place to
/// compute P95 latency without heap allocation.
pub fn simulate_shared_spi(params: SimParams, waits_buf: &mut [u32]) -> SimReport {
    let mut now_us: u64 = 0;
    let mut next_touch_us: u64 = params.touch_interval_us as u64;
    let mut total_rows: u64 = 0;
    let mut window_restores: u32 = 0;
    let mut touch_count: usize = 0;
    let mut touch_wait_max_us: u32 = 0;

    let slice_rows = params.rows_per_slice.max(1);

    for _ in 0..params.frames {
        let mut cursor = WindowCursor::new(WindowRect {
            x: 0,
            y: 0,
            w: 1,
            h: params.height,
        });
        let mut need_window_setup = true;

        while let Some(slice) = cursor.next_slice(slice_rows) {
            if need_window_setup {
                now_us += params.window_setup_us as u64;
                need_window_setup = false;
            }
            now_us += (slice.h as u64) * (params.row_us as u64);
            total_rows += slice.h as u64;

            if now_us >= next_touch_us {
                let wait = (now_us - next_touch_us) as u32;
                if touch_count < waits_buf.len() {
                    waits_buf[touch_count] = wait;
                    touch_count += 1;
                }
                if wait > touch_wait_max_us {
                    touch_wait_max_us = wait;
                }
                now_us += params.touch_us as u64;
                next_touch_us = now_us + params.touch_interval_us as u64;
                if !cursor.is_complete() {
                    window_restores += 1;
                    need_window_setup = true;
                }
            }
        }
    }

    let waits = &mut waits_buf[..touch_count];
    waits.sort_unstable();
    let touch_wait_p95_us = if waits.is_empty() {
        0
    } else {
        let idx = (waits.len().saturating_mul(95).div_ceil(100)).saturating_sub(1);
        waits[idx.min(waits.len() - 1)]
    };

    let throughput_rows_per_sec = total_rows
        .saturating_mul(1_000_000)
        .checked_div(now_us)
        .unwrap_or(0);

    SimReport {
        total_time_us: now_us,
        total_rows,
        window_restores,
        touch_count,
        touch_wait_p95_us,
        touch_wait_max_us,
        throughput_rows_per_sec,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_csless_and_disabled_boards() {
        assert_eq!(
            SliceConfig::new(16, BusCapabilities::csless_exclusive()),
            Err(ShareError::NoChipSelect)
        );
        assert_eq!(
            SliceConfig::new(
                16,
                BusCapabilities {
                    has_chip_select: true,
                    allow_sharing: false,
                }
            ),
            Err(ShareError::SharingDisabled)
        );
        assert_eq!(
            SliceConfig::new(0, BusCapabilities::shared_with_cs()),
            Err(ShareError::InvalidRowsPerSlice)
        );
        let cfg = SliceConfig::new(16, BusCapabilities::shared_with_cs()).unwrap();
        assert_eq!(cfg.rows_per_slice(), 16);
    }

    #[test]
    fn window_cursor_restores_remaining_region_accurately() {
        let mut cursor = WindowCursor::new(WindowRect {
            x: 10,
            y: 20,
            w: 100,
            h: 50,
        });
        assert_eq!(
            cursor.next_slice(16),
            Some(WindowRect {
                x: 10,
                y: 20,
                w: 100,
                h: 16
            })
        );
        assert_eq!(
            cursor.resume_window(),
            Some(WindowRect {
                x: 10,
                y: 36,
                w: 100,
                h: 34
            })
        );
        assert_eq!(
            cursor.next_slice(20),
            Some(WindowRect {
                x: 10,
                y: 36,
                w: 100,
                h: 20
            })
        );
        assert_eq!(
            cursor.next_slice(20),
            Some(WindowRect {
                x: 10,
                y: 56,
                w: 100,
                h: 14
            })
        );
        assert!(cursor.is_complete());
        assert_eq!(cursor.resume_window(), None);
        assert_eq!(cursor.next_slice(16), None);
    }

    #[test]
    fn fair_slicing_reduces_touch_wait_p95_and_max_vs_fullscreen_blocking() {
        let mut blocking_waits = [0u32; 128];
        let blocking = simulate_shared_spi(
            SimParams {
                height: 240,
                rows_per_slice: 240,
                row_us: 100,
                window_setup_us: 20,
                touch_us: 150,
                touch_interval_us: 5_000,
                frames: 10,
            },
            &mut blocking_waits,
        );

        let mut sliced_waits = [0u32; 128];
        let sliced = simulate_shared_spi(
            SimParams {
                height: 240,
                rows_per_slice: 16,
                row_us: 100,
                window_setup_us: 20,
                touch_us: 150,
                touch_interval_us: 5_000,
                frames: 10,
            },
            &mut sliced_waits,
        );

        assert!(blocking.touch_count > 0);
        assert!(sliced.touch_count > blocking.touch_count);
        assert!(sliced.touch_wait_max_us < blocking.touch_wait_max_us);
        assert!(sliced.touch_wait_p95_us < blocking.touch_wait_p95_us);
        assert!(sliced.window_restores > 0);
        assert_eq!(sliced.total_rows, 2_400);
        assert!(sliced.throughput_rows_per_sec > 0);
    }
}
