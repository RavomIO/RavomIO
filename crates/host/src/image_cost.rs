//! Offline image encoding cost comparison tool (`Raw` vs `RLE` vs `PredecodedCache`).
//!
//! Compares storage bytes, runtime RAM workspace, first-draw latency, and repeat-draw latency
//! across candidate encodings for a given source pixel buffer and [`AssetBudget`].
//!
//! - Uses a simple, lossless run-length encoding: each run is `[count: u8 (1..=255), pixel_bytes...]`.
//! - Explicitly excludes unsupported candidates (e.g., exceeding RAM workspace or first-frame budget).
//! - Manual encoding override always takes priority when supported.
//! - Verifies that decoded pixels match the selected source format bit-for-bit.

/// Supported source pixel formats for image cost analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    /// 1-bit monochrome (1 byte per 8 horizontal pixels, or 1 byte per cell for simple reporting).
    Mono1,
    /// 16-bit RGB565 (2 bytes per pixel, little-endian).
    Rgb565,
    /// 32-bit XRGB8888 (4 bytes per pixel, little-endian).
    Xrgb8888,
}

impl SourceFormat {
    /// Bytes per pixel element used by the encoder/decoder.
    #[inline]
    pub const fn bytes_per_element(self) -> usize {
        match self {
            Self::Mono1 => 1,
            Self::Rgb565 => 2,
            Self::Xrgb8888 => 4,
        }
    }
}

/// Candidate image encoding strategies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageEncoding {
    /// Store uncompressed pixels directly in flash/ROM; blit straight to display.
    Raw,
    /// Store run-length encoded pixels in flash/ROM; decode on the fly per draw.
    Rle,
    /// Store run-length encoded pixels in flash/ROM; decode once into a RAM cache for fast repeats.
    PredecodedCache,
}

/// Resource constraints and hints used to evaluate candidate encodings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetBudget {
    /// Expected draw count across a typical screen session (affects repeated-draw weighting).
    pub draw_frequency: u32,
    /// Maximum runtime RAM workspace (bytes) allowed for decoding or caching.
    pub ram_workspace_limit: usize,
    /// Maximum allowed first-frame draw latency (microseconds).
    pub first_frame_budget_us: u32,
    /// Optional manual encoding selection; takes priority over automatic recommendation.
    pub manual_override: Option<ImageEncoding>,
}

impl Default for AssetBudget {
    fn default() -> Self {
        Self {
            draw_frequency: 1,
            ram_workspace_limit: 64 * 1024,
            first_frame_budget_us: 16_000,
            manual_override: None,
        }
    }
}

/// Cost and eligibility report for a single encoding candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateReport {
    pub encoding: ImageEncoding,
    pub supported: bool,
    pub exclusion_reason: Option<&'static str>,
    pub storage_bytes: usize,
    pub workspace_ram_bytes: usize,
    pub first_draw_cost_us: u32,
    pub repeat_draw_cost_us: u32,
    pub pixel_verified: bool,
}

/// Full offline comparison report for one image asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageCostReport {
    pub name: String,
    pub format: SourceFormat,
    pub raw_bytes: usize,
    pub rle_bytes: usize,
    pub candidates: Vec<CandidateReport>,
    pub recommended: Option<ImageEncoding>,
    pub manual_override_applied: bool,
}

/// Encodes `src` using lossless run-length encoding `[count: u8 (1..=255), element_bytes...]`.
///
/// Returns `None` if `src.len()` is not a multiple of `elem_size` or `elem_size == 0`.
pub fn encode_rle(src: &[u8], elem_size: usize) -> Option<Vec<u8>> {
    if elem_size == 0 || !src.len().is_multiple_of(elem_size) {
        return None;
    }
    let mut out = Vec::new();
    let mut chunks = src.chunks_exact(elem_size);
    let Some(mut current) = chunks.next() else {
        return Some(out);
    };
    let mut count: u8 = 1;
    for chunk in chunks {
        if chunk == current && count < u8::MAX {
            count += 1;
        } else {
            out.push(count);
            out.extend_from_slice(current);
            current = chunk;
            count = 1;
        }
    }
    out.push(count);
    out.extend_from_slice(current);
    Some(out)
}

/// Decodes a buffer produced by [`encode_rle`].
///
/// Returns `None` if the encoded stream is truncated or `elem_size == 0`.
pub fn decode_rle(encoded: &[u8], elem_size: usize) -> Option<Vec<u8>> {
    if elem_size == 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < encoded.len() {
        let count = encoded[i] as usize;
        i += 1;
        if count == 0 || i + elem_size > encoded.len() {
            return None;
        }
        let elem = &encoded[i..i + elem_size];
        i += elem_size;
        for _ in 0..count {
            out.extend_from_slice(elem);
        }
    }
    Some(out)
}

/// Estimates cost and produces a full [`ImageCostReport`] for `src`.
///
/// Cost model (deterministic offline proxy in microseconds):
/// - Raw blit: `max(1, raw_bytes / 64)` us per draw, `0` RAM workspace.
/// - RLE stream decode + blit: `max(1, rle_bytes / 32 + raw_bytes / 96)` us per draw, `elem_size` RAM workspace.
/// - Predecoded cache: first draw decodes RLE into RAM (`rle_bytes / 32 + raw_bytes / 48`),
///   repeat draws blit straight from RAM (`max(1, raw_bytes / 80)`), `raw_bytes` RAM workspace.
pub fn analyze_image(
    name: impl Into<String>,
    format: SourceFormat,
    src: &[u8],
    budget: &AssetBudget,
) -> ImageCostReport {
    let elem = format.bytes_per_element();
    let raw_bytes = src.len();
    let rle_encoded = encode_rle(src, elem);
    let (rle_bytes, rle_roundtrip_ok) = match rle_encoded {
        Some(ref buf) => {
            let decoded_ok = decode_rle(buf, elem).is_some_and(|d| d == src);
            (buf.len(), decoded_ok)
        }
        None => (raw_bytes, false),
    };

    let raw_draw_us = (raw_bytes / 64).max(1) as u32;
    let rle_decode_us = (rle_bytes / 32 + raw_bytes / 96).max(1) as u32;
    let cache_first_us = (rle_bytes / 32 + raw_bytes / 48).max(1) as u32;
    let cache_repeat_us = (raw_bytes / 80).max(1) as u32;

    // 1. Raw candidate
    let raw_supported = raw_draw_us <= budget.first_frame_budget_us && elem <= raw_bytes.max(elem);
    let raw_reason = if raw_draw_us > budget.first_frame_budget_us {
        Some("first-frame budget exceeded")
    } else if !raw_bytes.is_multiple_of(elem) {
        Some("source length not aligned to pixel format")
    } else {
        None
    };
    let raw_candidate = CandidateReport {
        encoding: ImageEncoding::Raw,
        supported: raw_supported && raw_reason.is_none(),
        exclusion_reason: raw_reason,
        storage_bytes: raw_bytes,
        workspace_ram_bytes: 0,
        first_draw_cost_us: raw_draw_us,
        repeat_draw_cost_us: raw_draw_us,
        pixel_verified: raw_bytes.is_multiple_of(elem),
    };

    // 2. RLE candidate
    let rle_workspace = elem;
    let rle_reason = if !rle_roundtrip_ok {
        Some("RLE encode/decode verification failed")
    } else if rle_workspace > budget.ram_workspace_limit {
        Some("RAM workspace budget exceeded")
    } else if rle_decode_us > budget.first_frame_budget_us {
        Some("first-frame budget exceeded")
    } else {
        None
    };
    let rle_candidate = CandidateReport {
        encoding: ImageEncoding::Rle,
        supported: rle_reason.is_none(),
        exclusion_reason: rle_reason,
        storage_bytes: rle_bytes,
        workspace_ram_bytes: rle_workspace,
        first_draw_cost_us: rle_decode_us,
        repeat_draw_cost_us: rle_decode_us,
        pixel_verified: rle_roundtrip_ok,
    };

    // 3. Predecoded cache candidate
    let cache_reason = if !rle_roundtrip_ok {
        Some("RLE source verification failed")
    } else if raw_bytes > budget.ram_workspace_limit {
        Some("RAM workspace budget exceeded for predecoded cache")
    } else if cache_first_us > budget.first_frame_budget_us {
        Some("first-frame budget exceeded")
    } else {
        None
    };
    let cache_candidate = CandidateReport {
        encoding: ImageEncoding::PredecodedCache,
        supported: cache_reason.is_none(),
        exclusion_reason: cache_reason,
        storage_bytes: rle_bytes,
        workspace_ram_bytes: raw_bytes,
        first_draw_cost_us: cache_first_us,
        repeat_draw_cost_us: cache_repeat_us,
        pixel_verified: rle_roundtrip_ok,
    };

    let candidates = vec![raw_candidate, rle_candidate, cache_candidate];

    let (recommended, manual_override_applied) = if let Some(manual) = budget.manual_override {
        let supported = candidates
            .iter()
            .any(|c| c.encoding == manual && c.supported);
        if supported {
            (Some(manual), true)
        } else {
            (pick_best(&candidates, budget.draw_frequency), false)
        }
    } else {
        (pick_best(&candidates, budget.draw_frequency), false)
    };

    ImageCostReport {
        name: name.into(),
        format,
        raw_bytes,
        rle_bytes,
        candidates,
        recommended,
        manual_override_applied,
    }
}

fn pick_best(candidates: &[CandidateReport], draw_frequency: u32) -> Option<ImageEncoding> {
    let freq = draw_frequency.max(1);
    candidates
        .iter()
        .filter(|c| c.supported)
        .min_by_key(|c| {
            let total_draw = c.first_draw_cost_us as u64
                + (freq - 1) as u64 * c.repeat_draw_cost_us as u64;
            // Combined offline score balancing flash storage, RAM footprint, and draw cost.
            (c.storage_bytes as u64) + (c.workspace_ram_bytes as u64 * 2) + (total_draw * 4)
        })
        .map(|c| c.encoding)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_photo_rgb565(pixels: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(pixels * 2);
        let mut x: u32 = 0x1234_5678;
        for _ in 0..pixels {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let px = (x >> 16) as u16;
            out.extend_from_slice(&px.to_le_bytes());
        }
        out
    }

    fn make_solid_blocks_rgb565(block_len: usize, blocks: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(block_len * blocks * 2);
        for b in 0..blocks {
            let color: u16 = (b as u16).wrapping_mul(0x1863);
            for _ in 0..block_len {
                out.extend_from_slice(&color.to_le_bytes());
            }
        }
        out
    }

    fn make_icon_rgb565() -> Vec<u8> {
        // 16x16 icon with transparent background (0x0000) and solid foreground (0xFFFF).
        let mut out = Vec::with_capacity(16 * 16 * 2);
        for y in 0..16 {
            for x in 0..16 {
                let px: u16 = if (4..12).contains(&x) && (4..12).contains(&y) {
                    0xFFFF
                } else {
                    0x0000
                };
                out.extend_from_slice(&px.to_le_bytes());
            }
        }
        out
    }

    #[test]
    fn compares_photo_blocks_and_icon_costs() {
        let budget = AssetBudget {
            draw_frequency: 4,
            ram_workspace_limit: 8 * 1024,
            first_frame_budget_us: 16_000,
            manual_override: None,
        };

        let photo = make_photo_rgb565(512);
        let photo_report = analyze_image("photo", SourceFormat::Rgb565, &photo, &budget);
        assert!(photo_report.rle_bytes > photo_report.raw_bytes);
        assert!(photo_report.candidates.iter().all(|c| c.pixel_verified));
        assert_eq!(photo_report.recommended, Some(ImageEncoding::Raw));

        let blocks = make_solid_blocks_rgb565(64, 8);
        let blocks_report = analyze_image("blocks", SourceFormat::Rgb565, &blocks, &budget);
        assert!(blocks_report.rle_bytes < blocks_report.raw_bytes / 10);
        assert!(blocks_report.candidates.iter().all(|c| c.pixel_verified));
        assert_eq!(blocks_report.recommended, Some(ImageEncoding::Rle));

        let icon = make_icon_rgb565();
        let icon_report = analyze_image("icon", SourceFormat::Rgb565, &icon, &budget);
        assert!(icon_report.rle_bytes < icon_report.raw_bytes);
        assert!(icon_report.candidates.iter().all(|c| c.pixel_verified));
        assert!(icon_report.recommended.is_some());
    }

    #[test]
    fn excludes_unsupported_candidates_with_reason() {
        let icon = make_icon_rgb565(); // 512 bytes raw
        let tight_ram = AssetBudget {
            draw_frequency: 10,
            ram_workspace_limit: 16,
            first_frame_budget_us: 16_000,
            manual_override: None,
        };
        let report = analyze_image("icon", SourceFormat::Rgb565, &icon, &tight_ram);
        let cache = report
            .candidates
            .iter()
            .find(|c| c.encoding == ImageEncoding::PredecodedCache)
            .unwrap();
        assert!(!cache.supported);
        assert!(cache.exclusion_reason.is_some());
    }

    #[test]
    fn manual_override_takes_priority_when_supported() {
        let blocks = make_solid_blocks_rgb565(64, 8);
        let budget = AssetBudget {
            draw_frequency: 2,
            ram_workspace_limit: 8 * 1024,
            first_frame_budget_us: 16_000,
            manual_override: Some(ImageEncoding::PredecodedCache),
        };
        let report = analyze_image("blocks", SourceFormat::Rgb565, &blocks, &budget);
        assert!(report.manual_override_applied);
        assert_eq!(report.recommended, Some(ImageEncoding::PredecodedCache));
    }

    #[test]
    fn rle_roundtrip_all_formats() {
        for (fmt, data) in [
            (SourceFormat::Mono1, vec![0x00, 0x00, 0xFF, 0xAA, 0xAA, 0xAA]),
            (SourceFormat::Rgb565, vec![0x12, 0x34, 0x12, 0x34, 0x56, 0x78]),
            (
                SourceFormat::Xrgb8888,
                vec![0, 1, 2, 3, 0, 1, 2, 3, 9, 8, 7, 6],
            ),
        ] {
            let elem = fmt.bytes_per_element();
            let enc = encode_rle(&data, elem).unwrap();
            let dec = decode_rle(&enc, elem).unwrap();
            assert_eq!(dec, data);
        }
    }
}
