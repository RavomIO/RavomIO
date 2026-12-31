//! Fixed-capacity, access-mode-aware read cache for file-backed image and glyph assets.
//!
//! Inspired by LVGL's configurable filesystem read cache: sequential small reads can be coalesced
//! via a fixed `[u8; CAP]` read-ahead buffer, while random seeks can bypass the cache to avoid
//! read amplification.

/// Random-access byte source for simulated or embedded asset storage.
pub trait StorageRead {
    /// Reads up to `dst.len()` bytes starting at `offset`, returning the number of bytes read.
    ///
    /// Returns `0` at or past EOF. Implementations may return fewer bytes than requested
    /// (short read) even before EOF.
    fn read_at(&mut self, offset: usize, dst: &mut [u8]) -> usize;

    /// Total byte length of the backing asset.
    fn len(&self) -> usize;

    /// Returns `true` if the backing asset has zero length.
    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Cache policy selected by the caller per read based on expected access pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    /// Always read directly from storage without populating or consulting the buffer.
    NoCache,
    /// Use the fixed-capacity sequential read-ahead buffer.
    ReadAhead,
    /// Bypass the read-ahead buffer for a random-access read.
    BypassRandom,
}

/// Cumulative logical vs. physical I/O counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadStats {
    pub logical_requests: u64,
    pub logical_bytes: u64,
    pub physical_requests: u64,
    pub physical_bytes: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub bypasses: u64,
    pub invalidations: u64,
}

impl ReadStats {
    /// Read amplification expressed as a percentage (`100` = 1.00x, `400` = 4.00x).
    ///
    /// Returns `0` when no logical bytes have been read yet.
    #[inline]
    pub const fn read_amplification_x100(&self) -> u64 {
        match self
            .physical_bytes
            .saturating_mul(100)
            .checked_div(self.logical_bytes)
        {
            Some(v) => v,
            None => 0,
        }
    }
}

/// In-memory simulated storage that records physical read counts and supports short reads
/// and resource replacement.
#[derive(Debug, Clone)]
pub struct SimStorage<'a> {
    data: &'a [u8],
    max_read_chunk: usize,
    physical_requests: u64,
    physical_bytes: u64,
}

impl<'a> SimStorage<'a> {
    /// Creates a simulated storage backed by `data` with no artificial short-read limit.
    #[inline]
    pub const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            max_read_chunk: usize::MAX,
            physical_requests: 0,
            physical_bytes: 0,
        }
    }

    /// Creates a simulated storage that caps each `read_at` call to at most `max_read_chunk`
    /// bytes to emulate short reads.
    #[inline]
    pub const fn with_max_chunk(data: &'a [u8], max_read_chunk: usize) -> Self {
        Self {
            data,
            max_read_chunk: if max_read_chunk == 0 {
                1
            } else {
                max_read_chunk
            },
            physical_requests: 0,
            physical_bytes: 0,
        }
    }

    /// Replaces the backing resource slice. Callers with a [`CachedReader`] must call
    /// [`CachedReader::invalidate`] so stale buffered bytes are discarded.
    #[inline]
    pub fn replace(&mut self, data: &'a [u8]) {
        self.data = data;
    }

    /// Number of physical `read_at` calls issued to this storage.
    #[inline]
    pub const fn physical_requests(&self) -> u64 {
        self.physical_requests
    }

    /// Total physical bytes returned by this storage.
    #[inline]
    pub const fn physical_bytes(&self) -> u64 {
        self.physical_bytes
    }

    /// Resets physical I/O counters to zero.
    #[inline]
    pub fn reset_counters(&mut self) {
        self.physical_requests = 0;
        self.physical_bytes = 0;
    }
}

impl StorageRead for SimStorage<'_> {
    fn read_at(&mut self, offset: usize, dst: &mut [u8]) -> usize {
        self.physical_requests = self.physical_requests.saturating_add(1);
        if offset >= self.data.len() || dst.is_empty() {
            return 0;
        }
        let avail = self.data.len() - offset;
        let n = dst.len().min(avail).min(self.max_read_chunk);
        dst[..n].copy_from_slice(&self.data[offset..offset + n]);
        self.physical_bytes = self.physical_bytes.saturating_add(n as u64);
        n
    }

    #[inline]
    fn len(&self) -> usize {
        self.data.len()
    }
}

/// Fixed-capacity sequential read-ahead cache (`CAP` bytes of buffer RAM).
#[derive(Debug, Clone)]
pub struct CachedReader<const CAP: usize> {
    buf: [u8; CAP],
    buf_offset: usize,
    buf_len: usize,
    stats: ReadStats,
}

impl<const CAP: usize> Default for CachedReader<CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CAP: usize> CachedReader<CAP> {
    /// Creates an empty reader with a compile-time fixed buffer of `CAP` bytes.
    #[inline]
    pub const fn new() -> Self {
        Self {
            buf: [0u8; CAP],
            buf_offset: 0,
            buf_len: 0,
            stats: ReadStats {
                logical_requests: 0,
                logical_bytes: 0,
                physical_requests: 0,
                physical_bytes: 0,
                cache_hits: 0,
                cache_misses: 0,
                bypasses: 0,
                invalidations: 0,
            },
        }
    }

    /// Upper bound in bytes of the read-ahead buffer RAM.
    #[inline]
    pub const fn ram_bytes() -> usize {
        CAP
    }

    /// Cumulative logical and physical read statistics.
    #[inline]
    pub const fn stats(&self) -> ReadStats {
        self.stats
    }

    /// Resets cumulative statistics without discarding buffered data.
    #[inline]
    pub fn reset_stats(&mut self) {
        self.stats = ReadStats::default();
    }

    /// Discards any buffered bytes. Must be called when the backing resource is replaced.
    #[inline]
    pub fn invalidate(&mut self) {
        self.buf_offset = 0;
        self.buf_len = 0;
        self.stats.invalidations = self.stats.invalidations.saturating_add(1);
    }

    /// Reads up to `dst.len()` bytes at `offset` using the caller-selected `policy`.
    pub fn read_at<S: StorageRead>(
        &mut self,
        storage: &mut S,
        offset: usize,
        dst: &mut [u8],
        policy: CachePolicy,
    ) -> usize {
        self.stats.logical_requests = self.stats.logical_requests.saturating_add(1);
        if dst.is_empty() {
            return 0;
        }

        if matches!(policy, CachePolicy::NoCache | CachePolicy::BypassRandom) || CAP == 0 {
            self.stats.bypasses = self.stats.bypasses.saturating_add(1);
            let n = storage.read_at(offset, dst);
            self.stats.physical_requests = self.stats.physical_requests.saturating_add(1);
            self.stats.physical_bytes = self.stats.physical_bytes.saturating_add(n as u64);
            self.stats.logical_bytes = self.stats.logical_bytes.saturating_add(n as u64);
            return n;
        }

        let mut written = 0usize;
        while written < dst.len() {
            let cur_off = offset.saturating_add(written);
            if let Some(hit_start) = cur_off.checked_sub(self.buf_offset)
                && hit_start < self.buf_len
            {
                let avail = self.buf_len - hit_start;
                let take = avail.min(dst.len() - written);
                dst[written..written + take].copy_from_slice(&self.buf[hit_start..hit_start + take]);
                self.stats.cache_hits = self.stats.cache_hits.saturating_add(1);
                written += take;
                continue;
            }

            self.stats.cache_misses = self.stats.cache_misses.saturating_add(1);
            let remaining = dst.len() - written;
            if remaining >= CAP {
                let n = storage.read_at(cur_off, &mut dst[written..]);
                self.stats.physical_requests = self.stats.physical_requests.saturating_add(1);
                self.stats.physical_bytes = self.stats.physical_bytes.saturating_add(n as u64);
                if n == 0 {
                    break;
                }
                written += n;
                continue;
            }

            let n = storage.read_at(cur_off, &mut self.buf);
            self.stats.physical_requests = self.stats.physical_requests.saturating_add(1);
            self.stats.physical_bytes = self.stats.physical_bytes.saturating_add(n as u64);
            if n == 0 {
                break;
            }
            self.buf_offset = cur_off;
            self.buf_len = n;
            let take = n.min(remaining);
            dst[written..written + take].copy_from_slice(&self.buf[..take]);
            written += take;
        }

        self.stats.logical_bytes = self.stats.logical_bytes.saturating_add(written as u64);
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i.wrapping_mul(37).wrapping_add(13)) as u8).collect()
    }

    #[test]
    fn sequential_glyph_reads_coalesce_with_read_ahead() {
        let data = make_pattern(1024);
        let mut s_none = SimStorage::new(&data);
        let mut s_ahead = SimStorage::new(&data);
        let mut r_none = CachedReader::<128>::new();
        let mut r_ahead = CachedReader::<128>::new();
        let mut buf_a = [0u8; 16];
        let mut buf_b = [0u8; 16];

        for off in (0..data.len()).step_by(16) {
            let n1 = r_none.read_at(&mut s_none, off, &mut buf_a, CachePolicy::NoCache);
            let n2 = r_ahead.read_at(&mut s_ahead, off, &mut buf_b, CachePolicy::ReadAhead);
            assert_eq!(n1, n2);
            assert_eq!(&buf_a[..n1], &buf_b[..n2]);
        }

        let st_none = r_none.stats();
        let st_ahead = r_ahead.stats();
        assert_eq!(st_none.physical_requests, 64);
        assert_eq!(st_ahead.physical_requests, 8);
        assert_eq!(st_none.read_amplification_x100(), 100);
        assert_eq!(st_ahead.read_amplification_x100(), 100);
        assert_eq!(CachedReader::<128>::ram_bytes(), 128);
    }

    #[test]
    fn random_small_tiles_and_repeated_seeks_favor_bypass() {
        let data = make_pattern(2048);
        let offsets = [0usize, 1024, 64, 1536, 128, 1792, 256, 1920, 32, 1600, 96, 1408];
        let mut s_ahead = SimStorage::new(&data);
        let mut s_bypass = SimStorage::new(&data);
        let mut r_ahead = CachedReader::<128>::new();
        let mut r_bypass = CachedReader::<128>::new();
        let mut out_a = [0u8; 16];
        let mut out_b = [0u8; 16];

        for &off in &offsets {
            let n1 = r_ahead.read_at(&mut s_ahead, off, &mut out_a, CachePolicy::ReadAhead);
            let n2 = r_bypass.read_at(&mut s_bypass, off, &mut out_b, CachePolicy::BypassRandom);
            assert_eq!(n1, n2);
            assert_eq!(&out_a[..n1], &out_b[..n2]);
        }

        let st_ahead = r_ahead.stats();
        let st_bypass = r_bypass.stats();
        assert_eq!(st_ahead.read_amplification_x100(), 800);
        assert_eq!(st_bypass.read_amplification_x100(), 100);
        assert_eq!(st_bypass.bypasses, offsets.len() as u64);
    }

    #[test]
    fn handles_eof_short_reads_and_resource_replacement() {
        let data_v1 = make_pattern(100);
        let data_v2: Vec<u8> = data_v1.iter().map(|b| b ^ 0xFF).collect();
        let mut storage = SimStorage::with_max_chunk(&data_v1, 10);
        let mut reader = CachedReader::<32>::new();
        let mut buf = [0u8; 24];

        // Short read across multiple backing chunks
        let n = reader.read_at(&mut storage, 0, &mut buf, CachePolicy::ReadAhead);
        assert_eq!(n, 24);
        assert_eq!(&buf[..24], &data_v1[..24]);

        // Straddling EOF
        let n_eof = reader.read_at(&mut storage, 92, &mut buf, CachePolicy::ReadAhead);
        assert_eq!(n_eof, 8);
        assert_eq!(&buf[..8], &data_v1[92..100]);

        // Past EOF
        let n_past = reader.read_at(&mut storage, 100, &mut buf, CachePolicy::ReadAhead);
        assert_eq!(n_past, 0);

        // Resource replacement requires invalidate()
        storage.replace(&data_v2);
        reader.invalidate();
        assert_eq!(reader.stats().invalidations, 1);

        let n_v2 = reader.read_at(&mut storage, 0, &mut buf, CachePolicy::ReadAhead);
        assert_eq!(n_v2, 24);
        assert_eq!(&buf[..24], &data_v2[..24]);
    }
}
