//! Frame atlas export for deterministic virtual-time animation inspection.
//!
//! Exports a sequence of PNG images (optionally cropped to a sub-rectangle and upscaled)
//! together with a `manifest.json` containing real virtual timestamps, durations, and
//! deduplication metadata. Recording only takes `&OsFramebuffer`, so exporting never
//! mutates runtime state.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;

use ravomio_ui::IRect;

use crate::{OsFramebuffer, write_png_xrgb};

/// Configuration for [`FrameAtlasRecorder`].
#[derive(Debug, Clone)]
pub struct FrameAtlasConfig {
    /// Directory where PNG frames and `manifest.json` are written.
    pub output_dir: PathBuf,
    /// Optional sub-rectangle to export (clipped to framebuffer bounds).
    pub crop: Option<IRect>,
    /// Integer nearest-neighbor upscale factor (clamped to `>= 1`).
    pub scale: u32,
    /// When `true`, consecutive identical frames are merged and their durations summed.
    pub dedup_frames: bool,
    /// Filename prefix for exported PNG frames (e.g. `"frame"` -> `frame_0000.png`).
    pub file_prefix: String,
}

impl FrameAtlasConfig {
    /// Creates a default config writing uncropped 1x frames into `output_dir`.
    pub fn new(output_dir: impl Into<PathBuf>) -> Self {
        Self {
            output_dir: output_dir.into(),
            crop: None,
            scale: 1,
            dedup_frames: true,
            file_prefix: String::from("frame"),
        }
    }
}

/// Metadata for a single exported PNG frame in [`FrameAtlasManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameAtlasEntry {
    pub index: usize,
    pub file: String,
    pub start_ms: u32,
    pub duration_ms: u32,
    pub sample_count: usize,
    pub hash: u64,
}

/// Complete manifest describing an exported frame atlas sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameAtlasManifest {
    pub width: u32,
    pub height: u32,
    pub scale: u32,
    pub crop: Option<[i32; 4]>,
    pub total_duration_ms: u32,
    pub total_samples: usize,
    pub dedup_frames: bool,
    pub frames: Vec<FrameAtlasEntry>,
}

impl FrameAtlasManifest {
    /// Serializes the manifest as deterministic, human-readable JSON.
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\n");
        out.push_str(&format!("  \"width\": {},\n", self.width));
        out.push_str(&format!("  \"height\": {},\n", self.height));
        out.push_str(&format!("  \"scale\": {},\n", self.scale));
        match self.crop {
            Some([x, y, w, h]) => {
                out.push_str(&format!("  \"crop\": [{x}, {y}, {w}, {h}],\n"));
            }
            None => out.push_str("  \"crop\": null,\n"),
        }
        out.push_str(&format!(
            "  \"total_duration_ms\": {},\n",
            self.total_duration_ms
        ));
        out.push_str(&format!("  \"total_samples\": {},\n", self.total_samples));
        out.push_str(&format!("  \"dedup_frames\": {},\n", self.dedup_frames));
        out.push_str("  \"frames\": [\n");
        for (i, entry) in self.frames.iter().enumerate() {
            let comma = if i + 1 < self.frames.len() { "," } else { "" };
            out.push_str(&format!(
                "    {{\"index\": {}, \"file\": \"{}\", \"start_ms\": {}, \"duration_ms\": {}, \"sample_count\": {}, \"hash\": \"{:016x}\"}}{}\n",
                entry.index,
                escape_json(&entry.file),
                entry.start_ms,
                entry.duration_ms,
                entry.sample_count,
                entry.hash,
                comma
            ));
        }
        out.push_str("  ]\n}\n");
        out
    }
}

/// Records frames from an [`OsFramebuffer`] into a PNG sequence and `manifest.json`.
pub struct FrameAtlasRecorder {
    config: FrameAtlasConfig,
    manifest: FrameAtlasManifest,
    prev_pixels: Option<Vec<u32>>,
    dir_created: bool,
}

impl FrameAtlasRecorder {
    /// Creates a new recorder with the given configuration.
    pub fn new(config: FrameAtlasConfig) -> Self {
        let scale = config.scale.max(1);
        let dedup_frames = config.dedup_frames;
        Self {
            config,
            manifest: FrameAtlasManifest {
                width: 0,
                height: 0,
                scale,
                crop: None,
                total_duration_ms: 0,
                total_samples: 0,
                dedup_frames,
                frames: Vec::new(),
            },
            prev_pixels: None,
            dir_created: false,
        }
    }

    /// Captures a single frame snapshot at `start_ms` lasting `duration_ms`.
    ///
    /// Does not mutate `fb`. When `crop` extends outside `fb.bounds()`, it is clipped.
    /// Returns an error if the clipped rectangle is empty.
    pub fn record_frame(
        &mut self,
        fb: &OsFramebuffer,
        start_ms: u32,
        duration_ms: u32,
    ) -> io::Result<()> {
        let (rect, pixels) = crop_pixels(fb, self.config.crop)?;
        let w = rect.width() as u32;
        let h = rect.height() as u32;
        if self.manifest.total_samples == 0 {
            self.manifest.width = w;
            self.manifest.height = h;
            self.manifest.crop = self
                .config
                .crop
                .map(|_| [rect.x0, rect.y0, rect.width(), rect.height()]);
        } else if self.manifest.width != w || self.manifest.height != h {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "framebuffer crop dimensions changed mid-recording",
            ));
        }

        let hash = fnv1a_u32(&pixels);
        self.manifest.total_duration_ms =
            self.manifest.total_duration_ms.saturating_add(duration_ms);
        self.manifest.total_samples += 1;

        if self.config.dedup_frames
            && let (Some(prev), Some(last)) =
                (self.prev_pixels.as_ref(), self.manifest.frames.last_mut())
            && last.hash == hash
            && *prev == pixels
        {
            last.duration_ms = last.duration_ms.saturating_add(duration_ms);
            last.sample_count += 1;
            return Ok(());
        }

        if !self.dir_created {
            fs::create_dir_all(&self.config.output_dir)?;
            self.dir_created = true;
        }

        let index = self.manifest.frames.len();
        let file = format!("{}_{:04}.png", self.config.file_prefix, index);
        let path = self.config.output_dir.join(&file);
        let scale = self.manifest.scale;
        if scale == 1 {
            write_png_xrgb(&path, w, h, &pixels)?;
        } else {
            let scaled = scale_pixels(&pixels, w, h, scale);
            write_png_xrgb(&path, w * scale, h * scale, &scaled)?;
        }

        self.manifest.frames.push(FrameAtlasEntry {
            index,
            file,
            start_ms,
            duration_ms,
            sample_count: 1,
            hash,
        });
        self.prev_pixels = Some(pixels);
        Ok(())
    }

    /// Returns the manifest accumulated so far.
    pub fn manifest(&self) -> &FrameAtlasManifest {
        &self.manifest
    }

    /// Writes `manifest.json` to `output_dir` and returns the finalized [`FrameAtlasManifest`].
    pub fn finish(mut self) -> io::Result<FrameAtlasManifest> {
        if !self.dir_created {
            fs::create_dir_all(&self.config.output_dir)?;
            self.dir_created = true;
        }
        let manifest_path = self.config.output_dir.join("manifest.json");
        let mut f = File::create(manifest_path)?;
        f.write_all(self.manifest.to_json().as_bytes())?;
        Ok(self.manifest)
    }
}

fn crop_pixels(fb: &OsFramebuffer, crop: Option<IRect>) -> io::Result<(IRect, Vec<u32>)> {
    let bounds = fb.bounds();
    let rect = match crop {
        Some(r) => r.intersect(bounds),
        None => bounds,
    };
    if rect.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "crop rectangle is outside framebuffer bounds",
        ));
    }
    let fb_w = fb.width() as usize;
    let src = fb.pixels();
    let copy_w = rect.width() as usize;
    let copy_h = rect.height() as usize;
    let mut out = Vec::with_capacity(copy_w * copy_h);
    for y in rect.y0..rect.y1 {
        let row_start = (y as usize) * fb_w + (rect.x0 as usize);
        out.extend_from_slice(&src[row_start..row_start + copy_w]);
    }
    Ok((rect, out))
}

fn scale_pixels(src: &[u32], src_w: u32, src_h: u32, scale: u32) -> Vec<u32> {
    let s = scale.max(1) as usize;
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = sw * s;
    let mut dst = vec![0u32; dw * sh * s];
    for y in 0..sh {
        let src_row = y * sw;
        for sy in 0..s {
            let dst_row = (y * s + sy) * dw;
            for x in 0..sw {
                let color = src[src_row + x];
                let dx0 = dst_row + x * s;
                dst[dx0..dx0 + s].fill(color);
            }
        }
    }
    dst
}

fn fnv1a_u32(pixels: &[u32]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &px in pixels {
        for b in px.to_le_bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravomio_ui::pixel::Xrgb8888;
    use ravomio_ui::render::DisplaySink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("ravomio_atlas_{name}_{nanos}"))
    }

    fn fill_fb(fb: &mut OsFramebuffer, color: u32) {
        let r = fb.bounds();
        let pixels = vec![Xrgb8888(color); (r.width() * r.height()) as usize];
        fb.flush(r, &pixels).unwrap();
    }

    #[test]
    fn dedup_preserves_total_duration_and_non_uniform_steps() {
        let dir = temp_dir("dedup");
        let mut cfg = FrameAtlasConfig::new(&dir);
        cfg.dedup_frames = true;
        let mut rec = FrameAtlasRecorder::new(cfg);
        let mut fb = OsFramebuffer::new(8, 6);

        fill_fb(&mut fb, 0x0011_2233);
        rec.record_frame(&fb, 0, 16).unwrap();
        // Duplicate with non-uniform step duration
        rec.record_frame(&fb, 16, 33).unwrap();
        // Change frame
        fill_fb(&mut fb, 0x00AA_BBCC);
        rec.record_frame(&fb, 49, 20).unwrap();
        // Last frame duplicated
        rec.record_frame(&fb, 69, 41).unwrap();

        let manifest = rec.finish().unwrap();
        assert_eq!(manifest.total_samples, 4);
        assert_eq!(manifest.total_duration_ms, 16 + 33 + 20 + 41);
        assert_eq!(manifest.frames.len(), 2);
        assert_eq!(manifest.frames[0].start_ms, 0);
        assert_eq!(manifest.frames[0].duration_ms, 49);
        assert_eq!(manifest.frames[0].sample_count, 2);
        assert_eq!(manifest.frames[1].start_ms, 49);
        assert_eq!(manifest.frames[1].duration_ms, 61);
        assert_eq!(manifest.frames[1].sample_count, 2);
        assert!(dir.join("frame_0000.png").exists());
        assert!(dir.join("frame_0001.png").exists());
        assert!(!dir.join("frame_0002.png").exists());
        let json = fs::read_to_string(dir.join("manifest.json")).unwrap();
        assert!(json.contains("\"total_duration_ms\": 110"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crop_clips_out_of_bounds_and_does_not_mutate_fb() {
        let dir = temp_dir("crop");
        let mut cfg = FrameAtlasConfig::new(&dir);
        cfg.crop = Some(IRect::new(-2, -1, 6, 5)); // clips to (0, 0, 4, 4)
        cfg.scale = 2;
        let mut rec = FrameAtlasRecorder::new(cfg);
        let mut fb = OsFramebuffer::new(8, 8);
        fill_fb(&mut fb, 0x0044_5566);
        let before_pixels = fb.pixels().to_vec();
        let before_dirty = fb.flushed_rects().to_vec();

        rec.record_frame(&fb, 100, 16).unwrap();
        let manifest = rec.finish().unwrap();

        assert_eq!(manifest.width, 4);
        assert_eq!(manifest.height, 4);
        assert_eq!(manifest.scale, 2);
        assert_eq!(manifest.crop, Some([0, 0, 4, 4]));
        assert_eq!(fb.pixels(), before_pixels.as_slice());
        assert_eq!(fb.flushed_rects(), before_dirty.as_slice());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn completely_out_of_bounds_crop_returns_error() {
        let dir = temp_dir("oob");
        let mut cfg = FrameAtlasConfig::new(&dir);
        cfg.crop = Some(IRect::new(100, 100, 10, 10));
        let mut rec = FrameAtlasRecorder::new(cfg);
        let fb = OsFramebuffer::new(8, 8);

        let err = rec.record_frame(&fb, 0, 16).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let _ = fs::remove_dir_all(&dir);
    }
}
