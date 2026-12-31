//! Fixed-registry image decoder probing, selection, and failure semantics.
//!
//! Models a Qt Quick Ultralite-style decoder registry for `#![no_std]` targets:
//! decoders are probed in registration order against a bounded prefix buffer so
//! that format identification never consumes bytes needed by subsequent decoding,
//! and unsupported inputs never touch the caller's workspace buffer.

/// Maximum prefix length buffered for decoder probing.
pub const MAX_PROBE_PREFIX: usize = 32;

/// Maximum number of decoders held by a [`DecoderRegistry`].
pub const MAX_DECODERS: usize = 8;

/// Error returned by a [`ByteStream`] on an underlying read failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamError;

/// Forward-only byte stream representing a potentially non-seekable input.
pub trait ByteStream {
    /// Reads up to `buf.len()` bytes into `buf`, returning the number of bytes read.
    /// Returns `Ok(0)` at EOF and `Err(StreamError)` on an underlying read failure.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, StreamError>;
}

/// Outcome of probing a bounded prefix with a single [`ImageDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The prefix unambiguously matches this decoder's format.
    Matched,
    /// The prefix does not match this decoder's format.
    NotMatched,
    /// The prefix is consistent so far, but more bytes are needed to decide.
    NeedMoreData,
}

/// Deterministic failure categories for probing and decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// No registered decoder matched the input prefix.
    Unsupported,
    /// A decoder recognized the format, but the data is truncated or corrupt.
    Corrupt,
    /// A decoder recognized the format, but the provided workspace is too small.
    InsufficientWorkspace { required: usize, available: usize },
    /// The underlying byte stream returned a read error.
    Io,
}

/// Metadata returned when a decoder succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    pub format: &'static str,
    pub required_workspace: usize,
}

/// Pluggable image decoder registered in a [`DecoderRegistry`].
pub trait ImageDecoder {
    /// Human-readable decoder identifier.
    fn name(&self) -> &'static str;

    /// Inspects a bounded prefix without consuming the stream.
    /// `eof` is `true` when the underlying stream ended before filling the probe window.
    fn probe(&self, prefix: &[u8], eof: bool) -> ProbeOutcome;

    /// Decodes the full image stream using `workspace` as scratch/output memory.
    fn decode(
        &self,
        input: &mut dyn ByteStream,
        workspace: &mut [u8],
    ) -> Result<ImageInfo, DecodeError>;
}

/// Wraps a non-seekable [`ByteStream`] to replay bytes already read during probing.
pub struct ReplayStream<'a, S> {
    prefix: [u8; MAX_PROBE_PREFIX],
    prefix_len: usize,
    prefix_pos: usize,
    inner: &'a mut S,
}

impl<'a, S: ByteStream> ReplayStream<'a, S> {
    fn new(prefix: [u8; MAX_PROBE_PREFIX], prefix_len: usize, inner: &'a mut S) -> Self {
        Self {
            prefix,
            prefix_len,
            prefix_pos: 0,
            inner,
        }
    }

    /// Returns the buffered prefix slice that has not yet been consumed.
    pub fn remaining_prefix(&self) -> &[u8] {
        &self.prefix[self.prefix_pos..self.prefix_len]
    }
}

impl<S: ByteStream> ByteStream for ReplayStream<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, StreamError> {
        if self.prefix_pos < self.prefix_len {
            let avail = self.prefix_len - self.prefix_pos;
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.prefix_pos..self.prefix_pos + n]);
            self.prefix_pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

/// Fixed-capacity decoder registry that probes in registration order.
pub struct DecoderRegistry<'a> {
    decoders: [Option<&'a dyn ImageDecoder>; MAX_DECODERS],
    len: usize,
}

impl<'a> Default for DecoderRegistry<'a> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> DecoderRegistry<'a> {
    /// Creates an empty registry.
    pub const fn new() -> Self {
        Self {
            decoders: [None; MAX_DECODERS],
            len: 0,
        }
    }

    /// Appends a decoder to the registry. Returns `false` if already at capacity.
    pub fn register(&mut self, decoder: &'a dyn ImageDecoder) -> bool {
        if self.len >= MAX_DECODERS {
            return false;
        }
        self.decoders[self.len] = Some(decoder);
        self.len += 1;
        true
    }

    /// Number of registered decoders.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no decoders are registered.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Reads up to `prefix_len.min(MAX_PROBE_PREFIX)` bytes and selects the first
    /// matching decoder in registration order.
    ///
    /// On success, the returned [`ReplayStream`] replays the probed prefix before
    /// reading further from `stream`.
    pub fn probe_and_select<'s, S: ByteStream>(
        &self,
        stream: &'s mut S,
        prefix_len: usize,
    ) -> Result<(&'a dyn ImageDecoder, ReplayStream<'s, S>), DecodeError> {
        let cap = prefix_len.min(MAX_PROBE_PREFIX);
        let mut prefix = [0u8; MAX_PROBE_PREFIX];
        let mut filled = 0;
        let mut eof = false;

        while filled < cap {
            match stream.read(&mut prefix[filled..cap]) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => filled += n,
                Err(StreamError) => return Err(DecodeError::Io),
            }
        }

        let view = &prefix[..filled];
        let mut saw_need_more = false;

        for decoder in self.decoders[..self.len].iter().flatten() {
            match decoder.probe(view, eof) {
                ProbeOutcome::Matched => {
                    return Ok((*decoder, ReplayStream::new(prefix, filled, stream)));
                }
                ProbeOutcome::NeedMoreData => {
                    saw_need_more = true;
                }
                ProbeOutcome::NotMatched => {}
            }
        }

        if saw_need_more && eof {
            Err(DecodeError::Corrupt)
        } else {
            Err(DecodeError::Unsupported)
        }
    }

    /// Probes the stream, selects a decoder in registration order, and decodes into
    /// `workspace`. If no decoder matches or the prefix is truncated, `workspace` is
    /// not touched.
    pub fn decode<S: ByteStream>(
        &self,
        stream: &mut S,
        prefix_len: usize,
        workspace: &mut [u8],
    ) -> Result<ImageInfo, DecodeError> {
        let (decoder, mut replay) = self.probe_and_select(stream, prefix_len)?;
        decoder.decode(&mut replay, workspace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Non-seekable slice-backed stream that counts total reads and rejects seeks (none exist).
    struct OneShotStream<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl<'a> OneShotStream<'a> {
        fn new(data: &'a [u8]) -> Self {
            Self { data, pos: 0 }
        }
    }

    impl ByteStream for OneShotStream<'_> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, StreamError> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = (self.data.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    /// Fake decoder sharing the `b"RV"` prefix with [`FakeBetaDecoder`].
    /// Format: `b"RV" + b"A" + [w, h, payload...]` (6 bytes min, requires 16-byte workspace).
    struct FakeAlphaDecoder;

    impl ImageDecoder for FakeAlphaDecoder {
        fn name(&self) -> &'static str {
            "fake-alpha"
        }

        fn probe(&self, prefix: &[u8], _eof: bool) -> ProbeOutcome {
            if prefix.len() < 3 {
                if prefix.starts_with(&b"RV"[..prefix.len()]) {
                    return ProbeOutcome::NeedMoreData;
                }
                return ProbeOutcome::NotMatched;
            }
            if &prefix[..3] == b"RVA" {
                ProbeOutcome::Matched
            } else {
                ProbeOutcome::NotMatched
            }
        }

        fn decode(
            &self,
            input: &mut dyn ByteStream,
            workspace: &mut [u8],
        ) -> Result<ImageInfo, DecodeError> {
            const REQUIRED: usize = 16;
            if workspace.len() < REQUIRED {
                return Err(DecodeError::InsufficientWorkspace {
                    required: REQUIRED,
                    available: workspace.len(),
                });
            }
            let mut hdr = [0u8; 6];
            let mut got = 0;
            while got < hdr.len() {
                match input.read(&mut hdr[got..]) {
                    Ok(0) => return Err(DecodeError::Corrupt),
                    Ok(n) => got += n,
                    Err(StreamError) => return Err(DecodeError::Io),
                }
            }
            if &hdr[..3] != b"RVA" {
                return Err(DecodeError::Corrupt);
            }
            workspace[..6].copy_from_slice(&hdr);
            Ok(ImageInfo {
                width: u32::from(hdr[3]),
                height: u32::from(hdr[4]),
                format: self.name(),
                required_workspace: REQUIRED,
            })
        }
    }

    /// Fake decoder sharing the `b"RV"` prefix with [`FakeAlphaDecoder`].
    /// Format: `b"RV" + b"B" + [w, h]` (5 bytes min, requires 8-byte workspace).
    struct FakeBetaDecoder;

    impl ImageDecoder for FakeBetaDecoder {
        fn name(&self) -> &'static str {
            "fake-beta"
        }

        fn probe(&self, prefix: &[u8], _eof: bool) -> ProbeOutcome {
            if prefix.len() < 3 {
                if prefix.starts_with(&b"RV"[..prefix.len()]) {
                    return ProbeOutcome::NeedMoreData;
                }
                return ProbeOutcome::NotMatched;
            }
            if &prefix[..3] == b"RVB" {
                ProbeOutcome::Matched
            } else {
                ProbeOutcome::NotMatched
            }
        }

        fn decode(
            &self,
            input: &mut dyn ByteStream,
            workspace: &mut [u8],
        ) -> Result<ImageInfo, DecodeError> {
            const REQUIRED: usize = 8;
            if workspace.len() < REQUIRED {
                return Err(DecodeError::InsufficientWorkspace {
                    required: REQUIRED,
                    available: workspace.len(),
                });
            }
            let mut hdr = [0u8; 5];
            let mut got = 0;
            while got < hdr.len() {
                match input.read(&mut hdr[got..]) {
                    Ok(0) => return Err(DecodeError::Corrupt),
                    Ok(n) => got += n,
                    Err(StreamError) => return Err(DecodeError::Io),
                }
            }
            if &hdr[..3] != b"RVB" {
                return Err(DecodeError::Corrupt);
            }
            workspace[..5].copy_from_slice(&hdr);
            Ok(ImageInfo {
                width: u32::from(hdr[3]),
                height: u32::from(hdr[4]),
                format: self.name(),
                required_workspace: REQUIRED,
            })
        }
    }

    /// Catch-all decoder that also claims `b"RVA"` to verify registration-order priority.
    struct FakeAlphaAltDecoder;

    impl ImageDecoder for FakeAlphaAltDecoder {
        fn name(&self) -> &'static str {
            "fake-alpha-alt"
        }

        fn probe(&self, prefix: &[u8], _eof: bool) -> ProbeOutcome {
            if prefix.len() >= 3 && &prefix[..3] == b"RVA" {
                ProbeOutcome::Matched
            } else {
                ProbeOutcome::NotMatched
            }
        }

        fn decode(
            &self,
            _input: &mut dyn ByteStream,
            _workspace: &mut [u8],
        ) -> Result<ImageInfo, DecodeError> {
            Ok(ImageInfo {
                width: 99,
                height: 99,
                format: self.name(),
                required_workspace: 0,
            })
        }
    }

    #[test]
    fn shared_prefix_selects_distinct_formats() {
        let alpha = FakeAlphaDecoder;
        let beta = FakeBetaDecoder;
        let mut reg = DecoderRegistry::new();
        assert!(reg.register(&alpha));
        assert!(reg.register(&beta));

        let mut ws = [0xAAu8; 32];
        let mut s_alpha = OneShotStream::new(b"RVA\x10\x20\x01");
        let info_a = reg.decode(&mut s_alpha, 8, &mut ws).unwrap();
        assert_eq!(info_a.format, "fake-alpha");
        assert_eq!((info_a.width, info_a.height), (16, 32));
        // Replay preserved the probed prefix bytes.
        assert_eq!(&ws[..6], b"RVA\x10\x20\x01");

        let mut s_beta = OneShotStream::new(b"RVB\x08\x04");
        let info_b = reg.decode(&mut s_beta, 8, &mut ws).unwrap();
        assert_eq!(info_b.format, "fake-beta");
        assert_eq!((info_b.width, info_b.height), (8, 4));
        assert_eq!(&ws[..5], b"RVB\x08\x04");
    }

    #[test]
    fn conflict_priority_follows_registration_order() {
        let alpha = FakeAlphaDecoder;
        let alt = FakeAlphaAltDecoder;

        let mut reg_first = DecoderRegistry::new();
        reg_first.register(&alpha);
        reg_first.register(&alt);
        let mut ws = [0u8; 16];
        let info = reg_first
            .decode(&mut OneShotStream::new(b"RVA\x01\x02\x03"), 8, &mut ws)
            .unwrap();
        assert_eq!(info.format, "fake-alpha");

        let mut reg_second = DecoderRegistry::new();
        reg_second.register(&alt);
        reg_second.register(&alpha);
        let info = reg_second
            .decode(&mut OneShotStream::new(b"RVA\x01\x02\x03"), 8, &mut ws)
            .unwrap();
        assert_eq!(info.format, "fake-alpha-alt");
    }

    #[test]
    fn unsupported_format_does_not_touch_workspace() {
        let alpha = FakeAlphaDecoder;
        let beta = FakeBetaDecoder;
        let mut reg = DecoderRegistry::new();
        reg.register(&alpha);
        reg.register(&beta);

        let mut ws = [0x5Au8; 16];
        let mut stream = OneShotStream::new(b"PNG\x89\x0d\x0a\x1a\x0a");
        assert_eq!(
            reg.decode(&mut stream, 8, &mut ws),
            Err(DecodeError::Unsupported)
        );
        assert!(ws.iter().all(|&b| b == 0x5A));
    }

    #[test]
    fn truncated_prefix_and_body_report_corrupt() {
        let alpha = FakeAlphaDecoder;
        let mut reg = DecoderRegistry::new();
        reg.register(&alpha);

        let mut ws = [0x33u8; 16];
        // Truncated inside shared prefix -> Corrupt, workspace untouched.
        assert_eq!(
            reg.decode(&mut OneShotStream::new(b"RV"), 8, &mut ws),
            Err(DecodeError::Corrupt)
        );
        assert!(ws.iter().all(|&b| b == 0x33));

        // Matched prefix, truncated header body -> Corrupt.
        assert_eq!(
            reg.decode(&mut OneShotStream::new(b"RVA\x01"), 8, &mut ws),
            Err(DecodeError::Corrupt)
        );
    }

    #[test]
    fn insufficient_workspace_is_reported_explicitly() {
        let alpha = FakeAlphaDecoder;
        let mut reg = DecoderRegistry::new();
        reg.register(&alpha);

        let mut tiny_ws = [0u8; 4];
        assert_eq!(
            reg.decode(
                &mut OneShotStream::new(b"RVA\x02\x02\x00"),
                8,
                &mut tiny_ws
            ),
            Err(DecodeError::InsufficientWorkspace {
                required: 16,
                available: 4,
            })
        );
    }

    #[test]
    fn probe_replays_full_prefix_for_non_seekable_stream() {
        let alpha = FakeAlphaDecoder;
        let mut reg = DecoderRegistry::new();
        reg.register(&alpha);

        let mut stream = OneShotStream::new(b"RVA\x03\x04\x05\x06");
        let (decoder, mut replay) = reg.probe_and_select(&mut stream, 4).unwrap();
        assert_eq!(decoder.name(), "fake-alpha");
        assert_eq!(replay.remaining_prefix(), b"RVA\x03");

        let mut out = [0u8; 7];
        let mut pos = 0;
        while pos < out.len() {
            let n = replay.read(&mut out[pos..]).unwrap();
            if n == 0 {
                break;
            }
            pos += n;
        }
        assert_eq!(pos, 7);
        assert_eq!(&out, b"RVA\x03\x04\x05\x06");
    }
}
