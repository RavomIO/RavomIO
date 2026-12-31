//! Staged host asset preview pipeline.
//!
//! Splits asset loading into three independently keyed and cached stages:
//! 1. **Bytes read** ([`BytesKey`] / [`BytesLoader`])
//! 2. **Image decode** ([`DecodeKey`] / [`ImageDecoder`])
//! 3. **Backend upload** ([`UploadKey`] / [`TextureUploader`])
//!
//! Each stage preserves [`StageState::Pending`], [`StageState::Failed`], and
//! [`StageState::Ready`], so retries never redo valid upstream work, backend
//! switches only re-upload, and file invalidation clears all downstream stages.

use std::collections::HashMap;

/// Lifecycle state for an asset pipeline stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageState<T> {
    /// Stage work is still in progress.
    Pending,
    /// Stage failed with a human-readable diagnostic.
    Failed(String),
    /// Stage completed with a reusable value.
    Ready(T),
}

impl<T> StageState<T> {
    /// Returns `true` when the stage completed successfully.
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    /// Returns `true` when the stage is still waiting.
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }

    /// Returns `true` when the stage failed.
    pub fn is_failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

/// Cache key for the byte-reading stage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BytesKey {
    /// Logical asset URI or path.
    pub uri: String,
    /// Monotonic revision bumped whenever the file is replaced.
    pub revision: u64,
}

/// Cache key for the image-decoding stage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DecodeKey {
    /// Upstream byte-stage key.
    pub bytes: BytesKey,
    /// Identifier of the decoder implementation.
    pub decoder: String,
}

/// Cache key for the backend texture-upload stage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UploadKey {
    /// Upstream decode-stage key.
    pub decode: DecodeKey,
    /// Identifier of the upload backend.
    pub backend: String,
}

/// Decoded RGBA image payload produced by [`ImageDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Raw pixel buffer (e.g. RGBA8).
    pub pixels: Vec<u8>,
}

/// Opaque backend texture handle returned by [`TextureUploader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextureHandle(pub u64);

/// Stage 1: read raw asset bytes for a URI.
pub trait BytesLoader {
    /// Reads bytes for `uri`, returning [`StageState::Pending`] while in flight.
    fn load(&mut self, uri: &str) -> StageState<Vec<u8>>;
}

/// Stage 2: decode raw bytes into a [`DecodedImage`].
pub trait ImageDecoder {
    /// Stable decoder identifier used in [`DecodeKey`].
    fn id(&self) -> &str;
    /// Decodes `bytes` into an image.
    fn decode(&mut self, bytes: &[u8]) -> StageState<DecodedImage>;
}

/// Stage 3: upload a [`DecodedImage`] to a rendering backend.
pub trait TextureUploader {
    /// Stable backend identifier used in [`UploadKey`].
    fn backend_id(&self) -> &str;
    /// Uploads `image` and returns a backend-specific [`TextureHandle`].
    fn upload(&mut self, image: &DecodedImage) -> StageState<TextureHandle>;
}

/// Shared host cache coordinating byte reading, image decoding, and backend upload.
#[derive(Debug, Default)]
pub struct AssetPipeline {
    revisions: HashMap<String, u64>,
    bytes_cache: HashMap<BytesKey, StageState<Vec<u8>>>,
    decode_cache: HashMap<DecodeKey, StageState<DecodedImage>>,
    upload_cache: HashMap<UploadKey, StageState<TextureHandle>>,
}

impl AssetPipeline {
    /// Creates an empty asset pipeline cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current revision for `uri` (defaults to `0`).
    pub fn current_revision(&self, uri: &str) -> u64 {
        self.revisions.get(uri).copied().unwrap_or(0)
    }

    /// Marks `uri` as replaced, bumping its revision and clearing all cached stages for it.
    pub fn invalidate_file(&mut self, uri: &str) -> u64 {
        let rev = self.revisions.entry(uri.to_owned()).or_insert(0);
        *rev += 1;
        let next = *rev;
        self.bytes_cache.retain(|k, _| k.uri != uri);
        self.decode_cache.retain(|k, _| k.bytes.uri != uri);
        self.upload_cache.retain(|k, _| k.decode.bytes.uri != uri);
        next
    }

    /// Returns the cached byte-stage state for the current revision of `uri`.
    pub fn bytes_state(&self, uri: &str) -> Option<&StageState<Vec<u8>>> {
        let key = BytesKey {
            uri: uri.to_owned(),
            revision: self.current_revision(uri),
        };
        self.bytes_cache.get(&key)
    }

    /// Returns the cached decode-stage state for the current revision of `uri` and `decoder`.
    pub fn decode_state(&self, uri: &str, decoder: &str) -> Option<&StageState<DecodedImage>> {
        let key = DecodeKey {
            bytes: BytesKey {
                uri: uri.to_owned(),
                revision: self.current_revision(uri),
            },
            decoder: decoder.to_owned(),
        };
        self.decode_cache.get(&key)
    }

    /// Returns the cached upload-stage state for the current revision of `uri`, `decoder`, and `backend`.
    pub fn upload_state(
        &self,
        uri: &str,
        decoder: &str,
        backend: &str,
    ) -> Option<&StageState<TextureHandle>> {
        let key = UploadKey {
            decode: DecodeKey {
                bytes: BytesKey {
                    uri: uri.to_owned(),
                    revision: self.current_revision(uri),
                },
                decoder: decoder.to_owned(),
            },
            backend: backend.to_owned(),
        };
        self.upload_cache.get(&key)
    }

    /// Resolves `uri` through all three stages, reusing any already-`Ready` upstream results.
    pub fn resolve(
        &mut self,
        uri: &str,
        bytes_loader: &mut impl BytesLoader,
        decoder: &mut impl ImageDecoder,
        uploader: &mut impl TextureUploader,
    ) -> StageState<TextureHandle> {
        let bytes_key = BytesKey {
            uri: uri.to_owned(),
            revision: self.current_revision(uri),
        };

        let bytes = match self.bytes_cache.get(&bytes_key) {
            Some(StageState::Ready(data)) => data.clone(),
            _ => {
                let state = bytes_loader.load(uri);
                let result = state.clone();
                self.bytes_cache.insert(bytes_key.clone(), state);
                match result {
                    StageState::Ready(data) => data,
                    StageState::Pending => return StageState::Pending,
                    StageState::Failed(err) => return StageState::Failed(err),
                }
            }
        };

        let decode_key = DecodeKey {
            bytes: bytes_key,
            decoder: decoder.id().to_owned(),
        };

        let image = match self.decode_cache.get(&decode_key) {
            Some(StageState::Ready(img)) => img.clone(),
            _ => {
                let state = decoder.decode(&bytes);
                let result = state.clone();
                self.decode_cache.insert(decode_key.clone(), state);
                match result {
                    StageState::Ready(img) => img,
                    StageState::Pending => return StageState::Pending,
                    StageState::Failed(err) => return StageState::Failed(err),
                }
            }
        };

        let upload_key = UploadKey {
            decode: decode_key,
            backend: uploader.backend_id().to_owned(),
        };

        if let Some(StageState::Ready(handle)) = self.upload_cache.get(&upload_key) {
            return StageState::Ready(*handle);
        }

        let state = uploader.upload(&image);
        self.upload_cache.insert(upload_key, state.clone());
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBytesLoader {
        calls: usize,
        next: StageState<Vec<u8>>,
    }

    impl BytesLoader for MockBytesLoader {
        fn load(&mut self, _uri: &str) -> StageState<Vec<u8>> {
            self.calls += 1;
            self.next.clone()
        }
    }

    struct MockDecoder {
        id: String,
        calls: usize,
        next: StageState<DecodedImage>,
    }

    impl ImageDecoder for MockDecoder {
        fn id(&self) -> &str {
            &self.id
        }

        fn decode(&mut self, _bytes: &[u8]) -> StageState<DecodedImage> {
            self.calls += 1;
            self.next.clone()
        }
    }

    struct MockUploader {
        backend: String,
        calls: usize,
        next: StageState<TextureHandle>,
    }

    impl TextureUploader for MockUploader {
        fn backend_id(&self) -> &str {
            &self.backend
        }

        fn upload(&mut self, _image: &DecodedImage) -> StageState<TextureHandle> {
            self.calls += 1;
            self.next.clone()
        }
    }

    fn sample_image(tag: u8) -> DecodedImage {
        DecodedImage {
            width: 1,
            height: 1,
            pixels: vec![tag, tag, tag, 255],
        }
    }

    #[test]
    fn two_windows_reuse_read_and_decode() {
        let mut pipeline = AssetPipeline::new();
        let mut loader = MockBytesLoader {
            calls: 0,
            next: StageState::Ready(vec![1, 2, 3]),
        };
        let mut decoder = MockDecoder {
            id: "png".into(),
            calls: 0,
            next: StageState::Ready(sample_image(10)),
        };
        let mut window_a = MockUploader {
            backend: "softbuffer".into(),
            calls: 0,
            next: StageState::Ready(TextureHandle(1)),
        };
        let mut window_b = MockUploader {
            backend: "softbuffer".into(),
            calls: 0,
            next: StageState::Ready(TextureHandle(2)),
        };

        assert_eq!(
            pipeline.resolve("logo.png", &mut loader, &mut decoder, &mut window_a),
            StageState::Ready(TextureHandle(1))
        );
        assert_eq!(
            pipeline.resolve("logo.png", &mut loader, &mut decoder, &mut window_b),
            StageState::Ready(TextureHandle(1))
        );

        assert_eq!(loader.calls, 1);
        assert_eq!(decoder.calls, 1);
        assert_eq!(window_a.calls, 1);
        assert_eq!(window_b.calls, 0);
    }

    #[test]
    fn backend_switch_only_reuploads() {
        let mut pipeline = AssetPipeline::new();
        let mut loader = MockBytesLoader {
            calls: 0,
            next: StageState::Ready(vec![1, 2, 3]),
        };
        let mut decoder = MockDecoder {
            id: "png".into(),
            calls: 0,
            next: StageState::Ready(sample_image(20)),
        };
        let mut soft = MockUploader {
            backend: "softbuffer".into(),
            calls: 0,
            next: StageState::Ready(TextureHandle(1)),
        };
        let mut gpu = MockUploader {
            backend: "wgpu".into(),
            calls: 0,
            next: StageState::Ready(TextureHandle(99)),
        };

        assert_eq!(
            pipeline.resolve("icon.png", &mut loader, &mut decoder, &mut soft),
            StageState::Ready(TextureHandle(1))
        );
        assert_eq!(
            pipeline.resolve("icon.png", &mut loader, &mut decoder, &mut gpu),
            StageState::Ready(TextureHandle(99))
        );

        assert_eq!(loader.calls, 1);
        assert_eq!(decoder.calls, 1);
        assert_eq!(soft.calls, 1);
        assert_eq!(gpu.calls, 1);
    }

    #[test]
    fn file_invalidation_clears_downstream_stages() {
        let mut pipeline = AssetPipeline::new();
        let mut loader = MockBytesLoader {
            calls: 0,
            next: StageState::Ready(vec![1]),
        };
        let mut decoder = MockDecoder {
            id: "png".into(),
            calls: 0,
            next: StageState::Ready(sample_image(1)),
        };
        let mut uploader = MockUploader {
            backend: "softbuffer".into(),
            calls: 0,
            next: StageState::Ready(TextureHandle(1)),
        };

        assert!(
            pipeline
                .resolve("bg.png", &mut loader, &mut decoder, &mut uploader)
                .is_ready()
        );
        assert_eq!(pipeline.invalidate_file("bg.png"), 1);
        assert!(pipeline.bytes_state("bg.png").is_none());
        assert!(pipeline.decode_state("bg.png", "png").is_none());
        assert!(
            pipeline
                .upload_state("bg.png", "png", "softbuffer")
                .is_none()
        );

        loader.next = StageState::Ready(vec![2]);
        decoder.next = StageState::Ready(sample_image(2));
        uploader.next = StageState::Ready(TextureHandle(2));

        assert_eq!(
            pipeline.resolve("bg.png", &mut loader, &mut decoder, &mut uploader),
            StageState::Ready(TextureHandle(2))
        );
        assert_eq!(loader.calls, 2);
        assert_eq!(decoder.calls, 2);
        assert_eq!(uploader.calls, 2);
    }

    #[test]
    fn retry_after_failure_skips_valid_upstream_work() {
        let mut pipeline = AssetPipeline::new();
        let mut loader = MockBytesLoader {
            calls: 0,
            next: StageState::Ready(vec![7, 8, 9]),
        };
        let mut decoder = MockDecoder {
            id: "png".into(),
            calls: 0,
            next: StageState::Failed("bad header".into()),
        };
        let mut uploader = MockUploader {
            backend: "softbuffer".into(),
            calls: 0,
            next: StageState::Failed("oom".into()),
        };

        // Decode fails: bytes cached as Ready, upload not called.
        assert_eq!(
            pipeline.resolve("sprite.png", &mut loader, &mut decoder, &mut uploader),
            StageState::Failed("bad header".into())
        );
        assert_eq!(loader.calls, 1);
        assert_eq!(decoder.calls, 1);
        assert_eq!(uploader.calls, 0);

        // Retry with fixed decoder: bytes reused, upload fails.
        decoder.next = StageState::Ready(sample_image(5));
        assert_eq!(
            pipeline.resolve("sprite.png", &mut loader, &mut decoder, &mut uploader),
            StageState::Failed("oom".into())
        );
        assert_eq!(loader.calls, 1);
        assert_eq!(decoder.calls, 2);
        assert_eq!(uploader.calls, 1);

        // Retry with fixed uploader: bytes and decode reused, only upload runs.
        uploader.next = StageState::Ready(TextureHandle(42));
        assert_eq!(
            pipeline.resolve("sprite.png", &mut loader, &mut decoder, &mut uploader),
            StageState::Ready(TextureHandle(42))
        );
        assert_eq!(loader.calls, 1);
        assert_eq!(decoder.calls, 2);
        assert_eq!(uploader.calls, 2);
    }

    #[test]
    fn pending_stage_stops_downstream_work() {
        let mut pipeline = AssetPipeline::new();
        let mut loader = MockBytesLoader {
            calls: 0,
            next: StageState::Pending,
        };
        let mut decoder = MockDecoder {
            id: "png".into(),
            calls: 0,
            next: StageState::Ready(sample_image(1)),
        };
        let mut uploader = MockUploader {
            backend: "softbuffer".into(),
            calls: 0,
            next: StageState::Ready(TextureHandle(1)),
        };

        assert_eq!(
            pipeline.resolve("wait.png", &mut loader, &mut decoder, &mut uploader),
            StageState::Pending
        );
        assert_eq!(loader.calls, 1);
        assert_eq!(decoder.calls, 0);
        assert_eq!(uploader.calls, 0);
    }
}
