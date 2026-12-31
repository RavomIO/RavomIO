//! Fixed-size caller-backed block pool (Zephyr Memory Slab style) for image decode scratchpads.
//!
//! All storage is provided by the caller in a fixed `[[u8; B]; N]` array with no heap allocation.
//! Decoders borrow a [`SlabLease`] and return it via [`SlabPool::release`] or [`SlabPool::with_block`].

/// Priority of a decode scratchpad request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodePriority {
    /// Foreground / required decode that may consume reserved blocks.
    Required,
    /// Speculative prefetch that is deferred when free blocks fall at or below the reserve threshold.
    Prefetch,
}

/// Errors returned when acquiring a block from [`SlabPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlabError {
    /// All blocks in the pool are currently leased.
    PoolExhausted,
    /// The requested scratchpad size exceeds the fixed block size `B`.
    RequestTooLarge { requested: usize, block_size: usize },
    /// A [`DecodePriority::Prefetch`] request was deferred due to memory pressure.
    PrefetchDeferred,
}

/// Error returned by [`SlabPool::with_block`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError<E> {
    /// Failed to acquire a scratchpad block.
    Slab(SlabError),
    /// The decoder callback failed (e.g. cancelled or malformed input).
    Decode(E),
}

/// Telemetry counters recorded by [`SlabPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SlabStats {
    /// Total number of blocks in the pool (`N`).
    pub capacity: usize,
    /// Fixed byte size of each block (`B`).
    pub block_size: usize,
    /// Number of blocks currently leased.
    pub in_use: usize,
    /// High-water mark of simultaneously leased blocks.
    pub peak_in_use: usize,
    /// Total successful block acquisitions.
    pub total_allocs: u64,
    /// Total block releases.
    pub total_frees: u64,
    /// Cumulative internal fragmentation (`block_size - requested_len`) across acquisitions.
    pub total_wasted_bytes: usize,
    /// Total requests that could not be satisfied immediately (exhausted or deferred).
    pub wait_count: u64,
    /// Total prefetch requests deferred to preserve reserve blocks.
    pub deferred_prefetch_count: u64,
}

/// Linear handle to a leased block inside a [`SlabPool`].
#[derive(Debug, PartialEq, Eq)]
pub struct SlabLease {
    index: usize,
    used_len: usize,
}

impl SlabLease {
    /// Returns the slot index inside the pool.
    #[inline]
    pub const fn index(&self) -> usize {
        self.index
    }

    /// Returns the requested logical length within the fixed block.
    #[inline]
    pub const fn used_len(&self) -> usize {
        self.used_len
    }
}

/// Caller-backed fixed-size block pool with zero heap allocation.
pub struct SlabPool<const B: usize, const N: usize> {
    blocks: [[u8; B]; N],
    free: [bool; N],
    stats: SlabStats,
}

impl<const B: usize, const N: usize> Default for SlabPool<B, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const B: usize, const N: usize> SlabPool<B, N> {
    /// Creates an empty pool with `N` blocks of `B` bytes each.
    #[inline]
    pub const fn new() -> Self {
        Self {
            blocks: [[0u8; B]; N],
            free: [true; N],
            stats: SlabStats {
                capacity: N,
                block_size: B,
                in_use: 0,
                peak_in_use: 0,
                total_allocs: 0,
                total_frees: 0,
                total_wasted_bytes: 0,
                wait_count: 0,
                deferred_prefetch_count: 0,
            },
        }
    }

    /// Attempts to borrow a block for `requested_len` bytes.
    ///
    /// When `priority` is [`DecodePriority::Prefetch`] and the remaining free blocks are less than
    /// or equal to `reserve_for_required`, the request is deferred with
    /// [`SlabError::PrefetchDeferred`].
    pub fn try_acquire(
        &mut self,
        requested_len: usize,
        priority: DecodePriority,
        reserve_for_required: usize,
    ) -> Result<SlabLease, SlabError> {
        if requested_len > B {
            return Err(SlabError::RequestTooLarge {
                requested: requested_len,
                block_size: B,
            });
        }

        let free_count = N - self.stats.in_use;
        if priority == DecodePriority::Prefetch && free_count <= reserve_for_required {
            self.stats.deferred_prefetch_count =
                self.stats.deferred_prefetch_count.saturating_add(1);
            self.stats.wait_count = self.stats.wait_count.saturating_add(1);
            return Err(SlabError::PrefetchDeferred);
        }

        let Some(index) = self.free.iter().position(|&is_free| is_free) else {
            self.stats.wait_count = self.stats.wait_count.saturating_add(1);
            return Err(SlabError::PoolExhausted);
        };

        self.free[index] = false;
        self.stats.in_use += 1;
        if self.stats.in_use > self.stats.peak_in_use {
            self.stats.peak_in_use = self.stats.in_use;
        }
        self.stats.total_allocs = self.stats.total_allocs.saturating_add(1);
        self.stats.total_wasted_bytes = self
            .stats
            .total_wasted_bytes
            .saturating_add(B - requested_len);

        Ok(SlabLease {
            index,
            used_len: requested_len,
        })
    }

    /// Returns an immutable slice to the leased block's active range.
    #[inline]
    pub fn block(&self, lease: &SlabLease) -> &[u8] {
        &self.blocks[lease.index][..lease.used_len]
    }

    /// Returns a mutable slice to the leased block's active range.
    #[inline]
    pub fn block_mut(&mut self, lease: &SlabLease) -> &mut [u8] {
        &mut self.blocks[lease.index][..lease.used_len]
    }

    /// Returns a leased block to the pool.
    pub fn release(&mut self, lease: SlabLease) {
        debug_assert!(!self.free[lease.index], "double release on SlabPool block");
        if !self.free[lease.index] {
            self.free[lease.index] = true;
            self.stats.in_use -= 1;
            self.stats.total_frees = self.stats.total_frees.saturating_add(1);
        }
    }

    /// Borrows a block, runs `f` on its mutable slice, and always returns the block afterwards.
    pub fn with_block<T, E>(
        &mut self,
        requested_len: usize,
        priority: DecodePriority,
        reserve_for_required: usize,
        f: impl FnOnce(&mut [u8]) -> Result<T, E>,
    ) -> Result<T, DecodeError<E>> {
        let lease = self
            .try_acquire(requested_len, priority, reserve_for_required)
            .map_err(DecodeError::Slab)?;
        let res = f(self.block_mut(&lease));
        self.release(lease);
        res.map_err(DecodeError::Decode)
    }

    /// Number of blocks currently leased.
    #[inline]
    pub const fn in_use(&self) -> usize {
        self.stats.in_use
    }

    /// Number of free blocks available.
    #[inline]
    pub const fn available(&self) -> usize {
        N - self.stats.in_use
    }

    /// Returns `true` when every block has been returned to the pool.
    #[inline]
    pub const fn is_all_free(&self) -> bool {
        self.stats.in_use == 0
    }

    /// Returns a snapshot of the pool's telemetry counters.
    #[inline]
    pub const fn stats(&self) -> SlabStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_start_and_release_all_blocks() {
        let mut pool = SlabPool::<64, 4>::new();
        let a = pool.try_acquire(64, DecodePriority::Required, 1).unwrap();
        let b = pool.try_acquire(48, DecodePriority::Required, 1).unwrap();
        let c = pool.try_acquire(32, DecodePriority::Prefetch, 1).unwrap();

        assert_eq!(pool.in_use(), 3);
        assert_eq!(pool.available(), 1);
        // Only 1 block left, equal to reserve threshold -> prefetch deferred
        assert_eq!(
            pool.try_acquire(16, DecodePriority::Prefetch, 1),
            Err(SlabError::PrefetchDeferred)
        );
        // Required decode may consume the reserved block
        let d = pool.try_acquire(60, DecodePriority::Required, 1).unwrap();
        assert_eq!(pool.in_use(), 4);
        assert_eq!(
            pool.try_acquire(8, DecodePriority::Required, 0),
            Err(SlabError::PoolExhausted)
        );

        pool.block_mut(&a)[0] = 0xAA;
        assert_eq!(pool.block(&a)[0], 0xAA);

        pool.release(b);
        pool.release(d);
        pool.release(a);
        pool.release(c);

        assert!(pool.is_all_free());
        let stats = pool.stats();
        assert_eq!(stats.capacity, 4);
        assert_eq!(stats.block_size, 64);
        assert_eq!(stats.peak_in_use, 4);
        assert_eq!(stats.total_allocs, 4);
        assert_eq!(stats.total_frees, 4);
        // (64-64) + (64-48) + (64-32) + (64-60) = 0 + 16 + 32 + 4 = 52
        assert_eq!(stats.total_wasted_bytes, 52);
        assert_eq!(stats.wait_count, 2);
        assert_eq!(stats.deferred_prefetch_count, 1);
    }

    #[test]
    fn early_cancel_and_format_error_reclaim_block() {
        let mut pool = SlabPool::<32, 2>::new();

        let cancel: Result<(), DecodeError<&str>> =
            pool.with_block(20, DecodePriority::Required, 0, |_buf| Err("cancelled"));
        assert_eq!(cancel, Err(DecodeError::Decode("cancelled")));
        assert!(pool.is_all_free());

        let bad_fmt: Result<(), DecodeError<&str>> =
            pool.with_block(32, DecodePriority::Required, 0, |buf| {
                buf[0] = 0xFF;
                Err("bad format")
            });
        assert_eq!(bad_fmt, Err(DecodeError::Decode("bad format")));
        assert!(pool.is_all_free());

        let stats = pool.stats();
        assert_eq!(stats.peak_in_use, 1);
        assert_eq!(stats.total_allocs, 2);
        assert_eq!(stats.total_frees, 2);
        assert_eq!(stats.total_wasted_bytes, 12);
    }

    #[test]
    fn rejects_request_larger_than_block() {
        let mut pool = SlabPool::<16, 2>::new();
        assert_eq!(
            pool.try_acquire(17, DecodePriority::Required, 0),
            Err(SlabError::RequestTooLarge {
                requested: 17,
                block_size: 16,
            })
        );
        assert!(pool.is_all_free());
        assert_eq!(pool.stats().total_allocs, 0);
    }
}
