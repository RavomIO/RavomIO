//! `#![no_std]`, zero-heap chunked bounce-buffer transfer helper for external RAM that DMA cannot
//! address directly (e.g., PSRAM or external XIP regions on MCUs with internal-SRAM-only DMA).
//!
//! Opt-in and board-configured: callers declare whether a source slice resides in
//! [`MemoryKind::DmaCapable`] or [`MemoryKind::ExternalOnly`] memory and provide their own
//! internal SRAM staging slice (`bounce_buf`). Existing [`crate::St7789`] / [`crate::St7789Dma`]
//! default paths are unchanged.

use crate::AsyncSpiDma;

/// Classifies whether a source buffer is directly reachable by the board's DMA controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum MemoryKind {
    /// Source memory can be read directly by DMA (e.g., internal SRAM).
    DmaCapable,
    /// Source memory is CPU-addressable but not directly reachable by DMA (e.g., external PSRAM);
    /// transfers must be staged through a caller-supplied internal SRAM bounce buffer.
    ExternalOnly,
}

/// Validation error when a bounce buffer cannot satisfy an [`MemoryKind::ExternalOnly`] transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DmaBounceError {
    /// Caller supplied a zero-length bounce buffer for a non-empty external-only transfer.
    EmptyBounceBuffer,
    /// Bounce buffer is smaller than the required minimum atomic chunk size (e.g., alignment or
    /// pixel width).
    BounceTooSmall {
        /// Minimum chunk size (in bytes) required by the caller.
        min_required: usize,
        /// Available bounce buffer capacity (in bytes).
        available: usize,
    },
}

/// Error returned by [`transfer_with_bounce`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BounceTransferError<E> {
    /// Staging buffer validation failed before any bus traffic started.
    Bounce(DmaBounceError),
    /// Underlying DMA/SPI bus returned an error.
    Bus(E),
}

/// Transfer metrics collected by [`transfer_with_bounce`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DmaBounceStats {
    /// Total wire bytes submitted to the bus.
    pub total_bytes: usize,
    /// Total bytes copied into the internal SRAM bounce buffer (`0` for direct DMA).
    pub copied_bytes: usize,
    /// High-water mark (in bytes) of the internal SRAM bounce buffer used during this transfer.
    pub peak_bounce_bytes: usize,
    /// Number of bus transfer chunks issued.
    pub chunks: usize,
    /// Number of transfers dispatched directly without bouncing.
    pub direct_transfers: usize,
    /// Number of transfers dispatched through the bounce buffer.
    pub bounced_transfers: usize,
    /// Extra `wait_dma_idle` barriers incurred to reuse the single bounce buffer across chunks.
    pub extra_waits: usize,
}

/// Transfers `src` over `bus`, using direct DMA for [`MemoryKind::DmaCapable`] memory or chunked
/// staging through `bounce_buf` for [`MemoryKind::ExternalOnly`] memory.
///
/// - `min_chunk_bytes` specifies the minimum chunk size / alignment multiple (e.g., `2` for RGB565
///   pixel pairs, or `0`/`1` for arbitrary byte streams).
/// - When `src` is empty, returns default zero stats without touching `bus` or validating
///   `bounce_buf`.
/// - On [`MemoryKind::ExternalOnly`], never allocates or copies the entire `src` at once; at most
///   `bounce_buf.len()` bytes of internal SRAM are used.
pub fn transfer_with_bounce<B: AsyncSpiDma>(
    bus: &mut B,
    src: &[u8],
    kind: MemoryKind,
    bounce_buf: &mut [u8],
    min_chunk_bytes: usize,
) -> Result<DmaBounceStats, BounceTransferError<B::Error>> {
    if src.is_empty() {
        return Ok(DmaBounceStats::default());
    }

    match kind {
        MemoryKind::DmaCapable => {
            bus.start_dma_tx(src).map_err(BounceTransferError::Bus)?;
            bus.wait_dma_idle().map_err(BounceTransferError::Bus)?;
            Ok(DmaBounceStats {
                total_bytes: src.len(),
                copied_bytes: 0,
                peak_bounce_bytes: 0,
                chunks: 1,
                direct_transfers: 1,
                bounced_transfers: 0,
                extra_waits: 0,
            })
        }
        MemoryKind::ExternalOnly => {
            if bounce_buf.is_empty() {
                return Err(BounceTransferError::Bounce(
                    DmaBounceError::EmptyBounceBuffer,
                ));
            }
            if min_chunk_bytes > 0 && bounce_buf.len() < min_chunk_bytes {
                return Err(BounceTransferError::Bounce(DmaBounceError::BounceTooSmall {
                    min_required: min_chunk_bytes,
                    available: bounce_buf.len(),
                }));
            }

            let chunk_cap = if min_chunk_bytes > 1 {
                (bounce_buf.len() / min_chunk_bytes) * min_chunk_bytes
            } else {
                bounce_buf.len()
            };

            let mut stats = DmaBounceStats {
                bounced_transfers: 1,
                ..DmaBounceStats::default()
            };

            for (idx, chunk) in src.chunks(chunk_cap).enumerate() {
                let n = chunk.len();
                bounce_buf[..n].copy_from_slice(chunk);
                bus.start_dma_tx(&bounce_buf[..n])
                    .map_err(BounceTransferError::Bus)?;
                bus.wait_dma_idle().map_err(BounceTransferError::Bus)?;

                stats.total_bytes += n;
                stats.copied_bytes += n;
                if n > stats.peak_bounce_bytes {
                    stats.peak_bounce_bytes = n;
                }
                stats.chunks += 1;
                if idx > 0 {
                    stats.extra_waits += 1;
                }
            }

            Ok(stats)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::Infallible;

    struct MockBus {
        wire: [u8; 128],
        wire_len: usize,
        tx_calls: usize,
        wait_calls: usize,
        busy: bool,
    }

    impl Default for MockBus {
        fn default() -> Self {
            Self {
                wire: [0u8; 128],
                wire_len: 0,
                tx_calls: 0,
                wait_calls: 0,
                busy: false,
            }
        }
    }

    impl MockBus {
        fn wire_slice(&self) -> &[u8] {
            &self.wire[..self.wire_len]
        }

        fn push(&mut self, bytes: &[u8]) {
            let end = self.wire_len + bytes.len();
            self.wire[self.wire_len..end].copy_from_slice(bytes);
            self.wire_len = end;
        }
    }

    impl AsyncSpiDma for MockBus {
        type Error = Infallible;

        fn write_blocking(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
            assert!(!self.busy);
            self.push(bytes);
            Ok(())
        }

        fn start_dma_rgb565_be(&mut self, _pixels: &[ravomio_ui::Rgb565]) -> Result<(), Self::Error> {
            unreachable!("not used by byte bounce helper")
        }

        fn start_dma_tx(&mut self, bytes: &[u8]) -> Result<(), Self::Error> {
            assert!(!self.busy, "previous DMA must be idle before next chunk");
            self.busy = true;
            self.tx_calls += 1;
            self.push(bytes);
            Ok(())
        }

        fn wait_dma_idle(&mut self) -> Result<(), Self::Error> {
            self.busy = false;
            self.wait_calls += 1;
            Ok(())
        }
    }

    #[test]
    fn direct_dma_skips_bounce_copy_and_extra_waits() {
        let mut src = [0u8; 100];
        for (i, b) in src.iter_mut().enumerate() {
            *b = i as u8;
        }
        let mut bus = MockBus::default();
        let mut bounce = [0u8; 16];

        let stats = transfer_with_bounce(&mut bus, &src, MemoryKind::DmaCapable, &mut bounce, 2)
            .unwrap();

        assert_eq!(bus.wire_slice(), &src[..]);
        assert_eq!(bus.tx_calls, 1);
        assert_eq!(bus.wait_calls, 1);
        assert_eq!(stats.total_bytes, 100);
        assert_eq!(stats.copied_bytes, 0);
        assert_eq!(stats.peak_bounce_bytes, 0);
        assert_eq!(stats.chunks, 1);
        assert_eq!(stats.direct_transfers, 1);
        assert_eq!(stats.bounced_transfers, 0);
        assert_eq!(stats.extra_waits, 0);
    }

    #[test]
    fn external_only_bounces_in_aligned_chunks_with_bounded_sram() {
        let mut src = [0u8; 10];
        for (i, b) in src.iter_mut().enumerate() {
            *b = (i * 3) as u8;
        }
        let mut bus = MockBus::default();
        // 5-byte bounce buffer with 2-byte alignment -> effective chunk_cap = 4 bytes.
        let mut bounce = [0u8; 5];

        let stats =
            transfer_with_bounce(&mut bus, &src, MemoryKind::ExternalOnly, &mut bounce, 2).unwrap();

        assert_eq!(bus.wire_slice(), &src[..]);
        assert_eq!(bus.tx_calls, 3); // 4 + 4 + 2
        assert_eq!(bus.wait_calls, 3);
        assert_eq!(stats.total_bytes, 10);
        assert_eq!(stats.copied_bytes, 10);
        assert_eq!(stats.peak_bounce_bytes, 4);
        assert_eq!(stats.chunks, 3);
        assert_eq!(stats.direct_transfers, 0);
        assert_eq!(stats.bounced_transfers, 1);
        assert_eq!(stats.extra_waits, 2);
    }

    #[test]
    fn bounce_insufficient_returns_explicit_error_without_bus_traffic() {
        let src = [1u8, 2, 3, 4];
        let mut bus = MockBus::default();

        let err_empty =
            transfer_with_bounce(&mut bus, &src, MemoryKind::ExternalOnly, &mut [], 2).unwrap_err();
        assert_eq!(
            err_empty,
            BounceTransferError::Bounce(DmaBounceError::EmptyBounceBuffer)
        );

        let mut tiny = [0u8; 1];
        let err_small =
            transfer_with_bounce(&mut bus, &src, MemoryKind::ExternalOnly, &mut tiny, 2)
                .unwrap_err();
        assert_eq!(
            err_small,
            BounceTransferError::Bounce(DmaBounceError::BounceTooSmall {
                min_required: 2,
                available: 1,
            })
        );

        assert!(bus.wire_slice().is_empty());
        assert_eq!(bus.tx_calls, 0);
        assert_eq!(bus.wait_calls, 0);
    }
}
