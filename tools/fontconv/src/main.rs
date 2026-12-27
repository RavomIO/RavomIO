//! `ravomio-fontconv`: Offline TTF/OTF/TTC to `#![no_std]` `1 / 2 / 4 / 8 bpp` anti-aliased
//! proportional & CJK subset font converter and 8×8 SSAA vector icon mask baker for `ravomio-ui`
//! (Rust equivalent of LVGL's `lv_font_conv`).
//!
//! Font conversion example:
//!   cargo run -p ravomio-fontconv -- \
//!     --font /path/to/HarmonyOS_Sans_SC_Bold.ttf \
//!     --size 16 --bpp 4 --hint --gamma 0.80 --name FONT_CJK_16_4BPP --ascii \
//!     --chars "嵌入式系统状态设置动画帧率确认取消" \
//!     --out my_font.rs --bin-out .
//!
//! Pixel-perfect small CJK on 1-bit OLEDs: `--bitmap-strike` copies the font's hand-hinted
//! embedded `EBDT` 1-bit strikes (e.g. Fusion Pixel Font's `*.ms.bitmap.ttf`) instead of rasterizing
//! outlines, which lose strokes at 12 px. `--size` is then the strike's pixels-per-em:
//!   cargo run -p ravomio-fontconv -- --font fusion-pixel-12px-proportional-zh_hans.ms.bitmap.ttf \
//!     --size 12 --bpp 1 --bitmap-strike --name FONT_CJK_12_1BPP --ascii --chars-file chars.txt
//! Glyphs the strike lacks come from `--fallback-font` outlines; `--face-index` selects a TTC face.
//!
//! Small-size outline clarity & resource splitting:
//! - `--hint` / `--no-hint`: enable/disable TrueType/CFF hinting via `swash` (default: `--no-hint`).
//! - `--gamma <F32>`: apply a monotone alpha LUT `round(255 * (a/255)^gamma)` before packing
//!   (default: `1.0` for fonts, `0.85` for `--bake-icons`; e.g. `0.80` darkens thin stems on light
//!   backgrounds across 1/2/4/8 bpp).
//! - `--bin-out <DIR>`: write packed glyph bytes to `<DIR>/<CONST_NAME>.bin` and emit
//!   `data: include_bytes!("...")` in the generated `.rs` instead of an inline byte array.
//!
//! Offline 8×8 SSAA vector icon mask baking (`<Name><Size>.mask`):
//!   cargo run -p ravomio-fontconv -- \
//!     --bake-icons --out assets/native --ss 8 --gamma 0.85 \
//!     Bluetooth:18 ChevronUp:16 Undo:16

use std::collections::BTreeSet;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use ravomio_ui::{IconName, rasterize_icon_ssaa};
use swash::scale::{Render as SwashRender, ScaleContext, Source as SwashSource};
use swash::zeno::Format as SwashFormat;

#[derive(Debug, Clone)]
struct Spec {
    font_path: PathBuf,
    face_index: u32,
    px_size: f32,
    bpp: u8,
    const_name: String,
    include_ascii: bool,
    extra_chars: String,
    threshold: f32,
    bitmap_strike: bool,
    fallback_font: Option<PathBuf>,
    hint: bool,
    gamma: f32,
    bin_out_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct IconBakeSpec {
    out_dir: PathBuf,
    supersample: u8,
    gamma: f32,
    items: Vec<(IconName, i32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GlyphEntry {
    ch: char,
    advance_x: u8,
    offset_x: i8,
    offset_y: i8,
    width: u8,
    height: u8,
    data_offset: u32,
}

#[derive(Debug, Clone)]
struct RasterizedGlyph {
    offset_x: i8,
    offset_y: i8,
    width: u8,
    height: u8,
    alphas: Vec<u8>,
}

#[derive(Debug, Clone)]
struct ConvertedFont {
    rust_src: String,
    packed_data: Vec<u8>,
    #[cfg(test)]
    line_height: u8,
    #[cfg(test)]
    ascent: u8,
    #[cfg(test)]
    bpp: u8,
    #[cfg(test)]
    glyphs: Vec<GlyphEntry>,
    #[cfg(test)]
    strike_hits: usize,
}

/// Builds a 256-entry alpha gamma lookup table: `a_out = round(255 * (a / 255)^gamma)`.
///
/// Guarantees exact endpoints (`0 -> 0`, `255 -> 255`) and monotonic non-decreasing values.
/// Values `< 1.0` (e.g. `0.80`) boost midtone coverage for dark-on-light stem darkening;
/// `1.0` produces the exact identity mapping.
fn build_gamma_lut(gamma: f32) -> [u8; 256] {
    assert!(
        gamma.is_finite() && gamma > 0.0,
        "gamma must be finite and > 0"
    );
    let mut lut = [0u8; 256];
    lut[0] = 0;
    lut[255] = 255;
    let g = f64::from(gamma);
    for (i, slot) in lut.iter_mut().enumerate().take(255).skip(1) {
        let norm = (i as f64) / 255.0;
        *slot = (norm.powf(g) * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    lut
}

fn apply_gamma_lut(alphas: &mut [u8], lut: &[u8; 256]) {
    for a in alphas {
        *a = lut[*a as usize];
    }
}

fn pack_samples(alphas: &[u8], bpp: u8, out: &mut Vec<u8>) {
    match bpp {
        8 => out.extend_from_slice(alphas),
        4 => {
            for chunk in alphas.chunks(2) {
                let a0 = (u16::from(chunk[0]) * 15 + 127) / 255;
                let a1 = if chunk.len() > 1 {
                    (u16::from(chunk[1]) * 15 + 127) / 255
                } else {
                    0
                };
                out.push(((a0 as u8) << 4) | (a1 as u8));
            }
        }
        2 => {
            for chunk in alphas.chunks(4) {
                let mut byte = 0u8;
                for (i, &a) in chunk.iter().enumerate() {
                    let q = ((u16::from(a) * 3 + 127) / 255) as u8;
                    byte |= q << (6 - i * 2);
                }
                out.push(byte);
            }
        }
        1 => {
            for chunk in alphas.chunks(8) {
                let mut byte = 0u8;
                for (i, &a) in chunk.iter().enumerate() {
                    if a >= 128 {
                        byte |= 1 << (7 - i);
                    }
                }
                out.push(byte);
            }
        }
        _ => panic!("unsupported bpp {bpp} (must be 1, 2, 4, or 8)"),
    }
}

/// Decodes an embedded 1-bit `EBDT` bitmap into 0/255 alpha samples (`width * height`).
fn decode_mono_strike(img: &ttf_parser::RasterGlyphImage<'_>) -> Option<Vec<u8>> {
    let (w, h) = (img.width as usize, img.height as usize);
    let row_bits = match img.format {
        ttf_parser::RasterImageFormat::BitmapMono => w.div_ceil(8) * 8,
        ttf_parser::RasterImageFormat::BitmapMonoPacked => w,
        _ => return None,
    };
    let mut alphas = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let bit = y * row_bits + x;
            let byte = *img.data.get(bit / 8)?;
            if (byte >> (7 - bit % 8)) & 1 != 0 {
                alphas[y * w + x] = 255;
            }
        }
    }
    Some(alphas)
}

fn rasterize_ab_glyph(
    font: &FontVec,
    scale: PxScale,
    gid: ab_glyph::GlyphId,
    ascent: i32,
) -> Option<RasterizedGlyph> {
    let glyph = gid.with_scale_and_position(scale, ab_glyph::point(0.0, ascent as f32));
    let outlined = font.outline_glyph(glyph)?;
    let bb = outlined.px_bounds();
    let gw = (bb.max.x - bb.min.x).round().max(0.0) as usize;
    let gh = (bb.max.y - bb.min.y).round().max(0.0) as usize;
    if gw == 0 || gh == 0 || gw > 255 || gh > 255 {
        return None;
    }
    let mut alphas = vec![0u8; gw * gh];
    outlined.draw(|x, y, cov| {
        let ix = x as usize;
        let iy = y as usize;
        if ix < gw && iy < gh {
            alphas[iy * gw + ix] = (cov.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        }
    });
    let ox = (bb.min.x.round() as i32).clamp(-128, 127) as i8;
    let oy = (bb.min.y.round() as i32).clamp(-128, 127) as i8;
    Some(RasterizedGlyph {
        offset_x: ox,
        offset_y: oy,
        width: gw as u8,
        height: gh as u8,
        alphas,
    })
}

fn rasterize_swash_hinted(
    scale_ctx: &mut ScaleContext,
    font: swash::FontRef<'_>,
    ppem: f32,
    gid: u16,
    ascent: i32,
) -> Option<RasterizedGlyph> {
    let mut scaler = scale_ctx.builder(font).size(ppem).hint(true).build();
    let img = SwashRender::new(&[SwashSource::Outline])
        .format(SwashFormat::Alpha)
        .render(&mut scaler, gid)?;
    let gw = img.placement.width as usize;
    let gh = img.placement.height as usize;
    if gw == 0 || gh == 0 || gw > 255 || gh > 255 || img.data.len() != gw * gh {
        return None;
    }
    let ox = img.placement.left.clamp(-128, 127) as i8;
    // `swash` renders outlines with `Origin::BottomLeft`, so `placement.top` is the top edge
    // above the baseline (y-up). Convert to pixels down from top of the line box.
    let oy = (ascent - img.placement.top).clamp(-128, 127) as i8;
    Some(RasterizedGlyph {
        offset_x: ox,
        offset_y: oy,
        width: gw as u8,
        height: gh as u8,
        alphas: img.data,
    })
}

/// Lexically normalizes a path (resolving `.` and `..`) without requiring it to exist on disk.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Computes the `include_bytes!("...")` path relative to the generated `.rs` file's parent dir.
fn relative_include_path(out_rs: Option<&Path>, bin_dir: &Path, bin_filename: &str) -> String {
    let Some(out_rs) = out_rs else {
        return bin_filename.to_string();
    };
    let out_parent = out_rs
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let abs_out = normalize_path(&if out_parent.is_absolute() {
        out_parent.to_path_buf()
    } else {
        cwd.join(out_parent)
    });
    let abs_bin = normalize_path(&if bin_dir.is_absolute() {
        bin_dir.to_path_buf()
    } else {
        cwd.join(bin_dir)
    });

    let out_comps: Vec<Component<'_>> = abs_out.components().collect();
    let bin_comps: Vec<Component<'_>> = abs_bin.components().collect();

    if out_comps.first() != bin_comps.first() {
        return bin_dir
            .join(bin_filename)
            .to_string_lossy()
            .replace('\\', "/");
    }

    let common = out_comps
        .iter()
        .zip(bin_comps.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let mut parts: Vec<String> = Vec::new();
    for _ in common..out_comps.len() {
        parts.push("..".to_string());
    }
    for comp in &bin_comps[common..] {
        parts.push(comp.as_os_str().to_string_lossy().into_owned());
    }
    parts.push(bin_filename.to_string());
    parts.join("/")
}

struct FallbackData {
    raw: Vec<u8>,
    font: FontVec,
    scale: PxScale,
    swash_ppem: f32,
}

fn convert_font(
    spec: &Spec,
    emit_header: bool,
    out_rs_path: Option<&Path>,
) -> Result<ConvertedFont, String> {
    if !matches!(spec.bpp, 1 | 2 | 4 | 8) {
        return Err(format!(
            "unsupported --bpp {} (must be 1, 2, 4, or 8)",
            spec.bpp
        ));
    }
    if !spec.px_size.is_finite() || spec.px_size <= 0.0 {
        return Err(format!("bad --size {}: must be finite and > 0", spec.px_size));
    }
    if !spec.gamma.is_finite() || spec.gamma <= 0.0 {
        return Err(format!("bad --gamma {}: must be finite and > 0", spec.gamma));
    }
    if spec.bitmap_strike && spec.bpp != 1 {
        return Err("--bitmap-strike requires --bpp 1".into());
    }

    let raw = fs::read(&spec.font_path)
        .map_err(|e| format!("failed to read {}: {e}", spec.font_path.display()))?;
    let face = ttf_parser::Face::parse(&raw, spec.face_index)
        .map_err(|e| format!("failed to parse face {}: {e}", spec.face_index))?;
    let font = FontVec::try_from_vec_and_index(raw.clone(), spec.face_index)
        .map_err(|e| format!("failed to parse TTF/OTF {}: {e}", spec.font_path.display()))?;
    let swash_primary = if spec.hint {
        Some(swash::FontRef::from_index(&raw, spec.face_index as usize).ok_or_else(|| {
            format!(
                "failed to load {} face {} into swash",
                spec.font_path.display(),
                spec.face_index
            )
        })?)
    } else {
        None
    };

    let ppem = spec.px_size.round() as u16;
    let fallback_data = match &spec.fallback_font {
        Some(p) => {
            let fb_raw = fs::read(p).map_err(|e| format!("failed to read {}: {e}", p.display()))?;
            let fb_font = FontVec::try_from_vec(fb_raw.clone())
                .map_err(|e| format!("failed to parse fallback {}: {e}", p.display()))?;
            let fb_upem = fb_font.units_per_em().unwrap_or(1000.0);
            let fb_height = fb_font.height_unscaled().max(1.0);
            let (fb_scale, fb_swash_ppem) = if spec.bitmap_strike {
                (PxScale::from(spec.px_size * fb_height / fb_upem), spec.px_size)
            } else {
                (PxScale::from(spec.px_size), spec.px_size * fb_upem / fb_height)
            };
            Some(FallbackData {
                raw: fb_raw,
                font: fb_font,
                scale: fb_scale,
                swash_ppem: fb_swash_ppem,
            })
        }
        None => None,
    };
    let swash_fallback = match (&fallback_data, spec.hint) {
        (Some(fb), true) => Some(swash::FontRef::from_index(&fb.raw, 0).ok_or_else(|| {
            format!(
                "failed to load fallback font {} into swash",
                spec.fallback_font
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            )
        })?),
        _ => None,
    };

    // Collect deduplicated sorted Unicode scalar values (`BTreeSet<char>` guarantees ascending order!)
    let mut charset = BTreeSet::new();
    if spec.include_ascii {
        for c in ' '..='~' {
            charset.insert(c);
        }
    }
    for c in spec.extra_chars.chars() {
        if !c.is_control() {
            charset.insert(c);
        }
    }

    // Outline mode: `--size` is the line height (`ab_glyph::PxScale`). Strike mode: `--size` is
    // the strike's pixels-per-em, so scale outlines (advances / fallback glyphs) to the same em.
    let upem = font.units_per_em().unwrap_or(1000.0);
    let height_unscaled = font.height_unscaled().max(1.0);
    let (scale, swash_ppem) = if spec.bitmap_strike {
        (PxScale::from(spec.px_size * height_unscaled / upem), spec.px_size)
    } else {
        (PxScale::from(spec.px_size), spec.px_size * upem / height_unscaled)
    };
    let scaled = font.as_scaled(scale);
    let mut ascent = scaled.ascent().ceil().max(1.0) as i32;
    let mut descent = scaled.descent().floor().min(0.0) as i32;
    if spec.bitmap_strike {
        // Pixel fonts often declare generous vertical metrics (blank rows above the ink); size the
        // line to the strike bitmaps' real ink extents so 12px text fits 12-13px OLED rows.
        let extents = charset.iter().filter_map(|&ch| {
            let gid = ttf_parser::GlyphId(scaled.glyph_id(ch).0);
            let img = face.glyph_raster_image(gid, ppem)?;
            (img.pixels_per_em == ppem && img.height > 0)
                .then(|| (i32::from(img.y) + i32::from(img.height), i32::from(img.y)))
        });
        let (top, bottom) = extents.fold((i32::MIN, i32::MAX), |(t, b), (gt, gb)| {
            (t.max(gt), b.min(gb))
        });
        if top > bottom {
            ascent = top.max(1);
            descent = bottom.min(0);
        }
    }
    let min_line = if spec.bitmap_strike {
        1
    } else {
        spec.px_size.ceil() as i32
    };
    let line_height = (ascent - descent).max(min_line).clamp(1, 255) as u8;
    let ascent_u8 = ascent.clamp(1, 255) as u8;

    let gamma_lut = build_gamma_lut(spec.gamma);
    let mut scale_ctx = ScaleContext::new();

    let mut glyph_entries = Vec::with_capacity(charset.len());
    let mut packed_data: Vec<u8> = Vec::new();
    let mut strike_hits = 0usize;

    for ch in charset {
        let gid = scaled.glyph_id(ch);
        let fb_gid = fallback_data.as_ref().map(|fb| fb.font.glyph_id(ch));
        let has_primary = gid.0 != 0 || ch == ' ';
        let has_fallback = fb_gid.is_some_and(|g| g.0 != 0);

        if !has_primary && !has_fallback {
            continue;
        }

        let primary_adv = scaled.h_advance(gid).round().clamp(1.0, 255.0) as u8;
        let data_offset = packed_data.len() as u32;

        if spec.bitmap_strike
            && has_primary
            && let Some(img) = face.glyph_raster_image(ttf_parser::GlyphId(gid.0), ppem)
            && img.pixels_per_em == ppem
        {
            if img.width == 0 || img.height == 0 {
                glyph_entries.push(GlyphEntry {
                    ch,
                    advance_x: primary_adv,
                    offset_x: 0,
                    offset_y: 0,
                    width: 0,
                    height: 0,
                    data_offset,
                });
                strike_hits += 1;
                continue;
            }
            if let Some(alphas) = decode_mono_strike(&img) {
                pack_samples(&alphas, 1, &mut packed_data);
                // `img.y` is the bitmap's bottom edge above the baseline (y-up).
                let top = ascent - (i32::from(img.y) + i32::from(img.height));
                glyph_entries.push(GlyphEntry {
                    ch,
                    advance_x: primary_adv,
                    offset_x: i32::from(img.x).clamp(-128, 127) as i8,
                    offset_y: top.clamp(-128, 127) as i8,
                    width: img.width.min(255) as u8,
                    height: img.height.min(255) as u8,
                    data_offset,
                });
                strike_hits += 1;
                continue;
            }
        }

        // Choose fallback outline when:
        // - bitmap-strike mode lacked a strike for `ch` and fallback provides `ch`, OR
        // - primary font lacks `ch` and fallback provides `ch` (both hinted and unhinted modes).
        let use_fallback = has_fallback && (spec.bitmap_strike || !has_primary);

        let (adv, raster) = if use_fallback {
            let fb = fallback_data.as_ref().expect("fallback checked above");
            let fgid = fb_gid.expect("fallback gid checked above");
            let fadv = fb
                .font
                .as_scaled(fb.scale)
                .h_advance(fgid)
                .round()
                .clamp(1.0, 255.0) as u8;
            let raster = if let Some(sfb) = swash_fallback {
                rasterize_swash_hinted(&mut scale_ctx, sfb, fb.swash_ppem, fgid.0, ascent)
            } else {
                rasterize_ab_glyph(&fb.font, fb.scale, fgid, ascent)
            };
            (fadv, raster)
        } else {
            let raster = if let Some(sp) = swash_primary {
                rasterize_swash_hinted(&mut scale_ctx, sp, swash_ppem, gid.0, ascent)
            } else {
                rasterize_ab_glyph(&font, scale, gid, ascent)
            };
            (primary_adv, raster)
        };

        if let Some(mut raster) = raster {
            apply_gamma_lut(&mut raster.alphas, &gamma_lut);
            if spec.bpp == 1 {
                for a in &mut raster.alphas {
                    *a = if (f32::from(*a) / 255.0) >= spec.threshold {
                        255
                    } else {
                        0
                    };
                }
            }
            pack_samples(&raster.alphas, spec.bpp, &mut packed_data);
            glyph_entries.push(GlyphEntry {
                ch,
                advance_x: adv,
                offset_x: raster.offset_x,
                offset_y: raster.offset_y,
                width: raster.width,
                height: raster.height,
                data_offset,
            });
            continue;
        }

        glyph_entries.push(GlyphEntry {
            ch,
            advance_x: adv,
            offset_x: 0,
            offset_y: 0,
            width: 0,
            height: 0,
            data_offset,
        });
    }

    let mut code = String::new();
    if emit_header {
        let _ = writeln!(
            code,
            "// @generated by `ravomio-fontconv` — `#![no_std]` zero-heap PackedFont data.\n\
             use crate::font::{{PackedFont, PackedGlyph}};\n"
        );
    }

    let name = &spec.const_name;
    let bin_filename = format!("{name}.bin");
    let include_expr = spec.bin_out_dir.as_deref().map(|bin_dir| {
        let rel = relative_include_path(out_rs_path, bin_dir, &bin_filename);
        format!("include_bytes!(\"{rel}\")")
    });

    let _ = writeln!(
        code,
        "/// `{px}px` `{bpp}-bpp` subset font ({count} glyphs, {bytes} bytes bitmap data).",
        px = spec.px_size as u32,
        bpp = spec.bpp,
        count = glyph_entries.len(),
        bytes = packed_data.len()
    );
    let _ = writeln!(code, "pub static {name}: PackedFont = PackedFont {{");
    let _ = writeln!(code, "    line_height: {line_height},");
    let _ = writeln!(code, "    ascent: {ascent_u8},");
    let _ = writeln!(code, "    bpp: {},", spec.bpp);
    let _ = writeln!(code, "    glyphs: &{name}_GLYPHS,");
    if let Some(expr) = &include_expr {
        let _ = writeln!(code, "    data: {expr},");
    } else {
        let _ = writeln!(code, "    data: &{name}_DATA,");
    }
    let _ = writeln!(code, "}};\n");

    let _ = writeln!(
        code,
        "static {name}_GLYPHS: [PackedGlyph; {}] = [",
        glyph_entries.len()
    );
    for g in &glyph_entries {
        let _ = writeln!(
            code,
            "    PackedGlyph {{ ch: '\\u{{{:04X}}}', advance_x: {}, offset_x: {}, offset_y: {}, width: {}, height: {}, data_offset: {} }},",
            g.ch as u32, g.advance_x, g.offset_x, g.offset_y, g.width, g.height, g.data_offset
        );
    }
    let _ = writeln!(code, "];");

    if include_expr.is_none() {
        code.push('\n');
        let _ = writeln!(code, "#[rustfmt::skip]");
        let _ = writeln!(code, "static {name}_DATA: [u8; {}] = [", packed_data.len());
        for chunk in packed_data.chunks(16) {
            code.push_str("    ");
            for (idx, &b) in chunk.iter().enumerate() {
                if idx > 0 {
                    code.push(' ');
                }
                let _ = write!(code, "0x{b:02X},");
            }
            code.push('\n');
        }
        let _ = writeln!(code, "];");
    }

    eprintln!(
        "[ravomio-fontconv] Generated {name}: {}px {}-bpp (hint={}, gamma={:.2}), {} glyphs ({} from embedded bitmap strike), {} bytes bitmap (.rodata)",
        spec.px_size,
        spec.bpp,
        spec.hint,
        spec.gamma,
        glyph_entries.len(),
        strike_hits,
        packed_data.len()
    );

    Ok(ConvertedFont {
        rust_src: code,
        packed_data,
        #[cfg(test)]
        line_height,
        #[cfg(test)]
        ascent: ascent_u8,
        #[cfg(test)]
        bpp: spec.bpp,
        #[cfg(test)]
        glyphs: glyph_entries,
        #[cfg(test)]
        strike_hits,
    })
}

fn parse_icon_name(raw: &str) -> Option<IconName> {
    IconName::ALL
        .iter()
        .copied()
        .find(|icon| icon.name() == raw)
        .or_else(|| {
            IconName::ALL
                .iter()
                .copied()
                .find(|icon| icon.name().eq_ignore_ascii_case(raw))
        })
}

fn parse_icon_item(token: &str) -> Result<(IconName, i32), String> {
    let (name_str, size_str) = token.split_once(':').ok_or_else(|| {
        format!("invalid icon spec `{token}` (expected `<Name>:<Size>`, e.g. `Bluetooth:18`)")
    })?;
    let icon = parse_icon_name(name_str)
        .ok_or_else(|| format!("unknown icon name `{name_str}` in `{token}`"))?;
    let size: i32 = size_str
        .parse()
        .map_err(|e| format!("bad icon size in `{token}`: {e}"))?;
    if size <= 0 || size > 512 {
        return Err(format!(
            "icon size `{size}` out of range 1..=512 in `{token}`"
        ));
    }
    Ok((icon, size))
}

fn bake_icons(spec: &IconBakeSpec) -> Result<Vec<PathBuf>, String> {
    if spec.items.is_empty() {
        return Err(
            "--bake-icons requires at least one `<Name>:<Size>` spec (e.g. `Bluetooth:18 ChevronUp:16`)"
                .into(),
        );
    }
    if !spec.gamma.is_finite() || spec.gamma <= 0.0 {
        return Err(format!(
            "bad --gamma {}: must be finite and > 0",
            spec.gamma
        ));
    }
    fs::create_dir_all(&spec.out_dir).map_err(|e| {
        format!(
            "failed to create icon output directory {}: {e}",
            spec.out_dir.display()
        )
    })?;

    let ss = spec.supersample.clamp(1, 8);
    let gamma_x100 = (spec.gamma * 100.0).round().clamp(1.0, f32::from(u16::MAX)) as u16;
    let mut written = Vec::with_capacity(spec.items.len());

    for &(icon, size) in &spec.items {
        let len = (size as usize) * (size as usize);
        let mut mask = vec![0u8; len];
        let count = rasterize_icon_ssaa(icon, size, ss, gamma_x100, &mut mask).ok_or_else(|| {
            format!(
                "failed to rasterize icon {}:{} (ss={ss}, gamma_x100={gamma_x100})",
                icon.name(),
                size
            )
        })?;
        debug_assert_eq!(count, len);
        let file_path = spec.out_dir.join(format!("{}{}.mask", icon.name(), size));
        fs::write(&file_path, &mask)
            .map_err(|e| format!("failed to write {}: {e}", file_path.display()))?;
        written.push(file_path);
    }

    eprintln!(
        "[ravomio-fontconv] Baked {} icon mask(s) ({ss}x{ss} SSAA, gamma={:.2}) into {}",
        written.len(),
        f32::from(gamma_x100) / 100.0,
        spec.out_dir.display()
    );
    Ok(written)
}

enum CliCommand {
    Font {
        spec: Spec,
        out_path: Option<PathBuf>,
        append: bool,
    },
    BakeIcons(IconBakeSpec),
}

fn parse_args(args: &[String]) -> Result<CliCommand, String> {
    let mut font_path: Option<PathBuf> = None;
    let mut px_size = 16.0f32;
    let mut bpp = 4u8;
    let mut const_name = String::from("CUSTOM_FONT");
    let mut include_ascii = false;
    let mut extra_chars = String::new();
    let mut threshold = 0.42f32;
    let mut out_path: Option<PathBuf> = None;
    let mut append = false;
    let mut face_index = 0u32;
    let mut bitmap_strike = false;
    let mut fallback_font: Option<PathBuf> = None;
    let mut hint = false;
    let mut gamma: Option<f32> = None;
    let mut bin_out_dir: Option<PathBuf> = None;
    let mut bake_icons_mode = false;
    let mut supersample = 8u8;
    let mut icon_tokens: Vec<String> = Vec::new();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--bake-icons" => {
                bake_icons_mode = true;
                i += 1;
            }
            "--ss" if i + 1 < args.len() => {
                supersample = args[i + 1]
                    .parse()
                    .map_err(|e| format!("bad --ss: {e}"))?;
                i += 2;
            }
            "--font" if i + 1 < args.len() => {
                font_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--size" if i + 1 < args.len() => {
                px_size = args[i + 1]
                    .parse()
                    .map_err(|e| format!("bad --size: {e}"))?;
                i += 2;
            }
            "--bpp" if i + 1 < args.len() => {
                bpp = args[i + 1].parse().map_err(|e| format!("bad --bpp: {e}"))?;
                i += 2;
            }
            "--name" if i + 1 < args.len() => {
                const_name = args[i + 1].clone();
                i += 2;
            }
            "--ascii" => {
                include_ascii = true;
                i += 1;
            }
            "--chars" if i + 1 < args.len() => {
                extra_chars.push_str(&args[i + 1]);
                i += 2;
            }
            "--chars-file" if i + 1 < args.len() => {
                let txt = fs::read_to_string(&args[i + 1]).map_err(|e| e.to_string())?;
                extra_chars.push_str(&txt);
                i += 2;
            }
            "--threshold" if i + 1 < args.len() => {
                threshold = args[i + 1]
                    .parse()
                    .map_err(|e| format!("bad --threshold: {e}"))?;
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--append" => {
                append = true;
                i += 1;
            }
            "--bitmap-strike" => {
                bitmap_strike = true;
                i += 1;
            }
            "--fallback-font" if i + 1 < args.len() => {
                fallback_font = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--face-index" if i + 1 < args.len() => {
                face_index = args[i + 1]
                    .parse()
                    .map_err(|e| format!("bad --face-index: {e}"))?;
                i += 2;
            }
            "--hint" => {
                hint = true;
                i += 1;
            }
            "--no-hint" => {
                hint = false;
                i += 1;
            }
            "--gamma" if i + 1 < args.len() => {
                let g: f32 = args[i + 1]
                    .parse()
                    .map_err(|e| format!("bad --gamma: {e}"))?;
                if !g.is_finite() || g <= 0.0 {
                    return Err(format!("bad --gamma {g}: must be finite and > 0"));
                }
                gamma = Some(g);
                i += 2;
            }
            "--bin-out" if i + 1 < args.len() => {
                bin_out_dir = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other if bake_icons_mode && !other.starts_with('-') => {
                icon_tokens.push(other.to_string());
                i += 1;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }

    if bake_icons_mode {
        let out_dir = out_path.ok_or_else(|| {
            "usage: fontconv --bake-icons --out <DIR> [--ss <1..=8>] [--gamma <F32>] <Name>:<Size> ..."
                .to_string()
        })?;
        let mut items = Vec::with_capacity(icon_tokens.len());
        for token in &icon_tokens {
            items.push(parse_icon_item(token)?);
        }
        return Ok(CliCommand::BakeIcons(IconBakeSpec {
            out_dir,
            supersample,
            gamma: gamma.unwrap_or(0.85),
            items,
        }));
    }

    let font_path = font_path.ok_or_else(|| {
        "usage: fontconv --font <TTF/OTF> --size <PX> --bpp <1|2|4|8> --name <CONST> \
         [--ascii] [--chars <STR>] [--chars-file <FILE>] [--hint|--no-hint] [--gamma <F32>] \
         [--bitmap-strike] [--fallback-font <TTF/OTF>] [--face-index <N>] \
         [--out <FILE.rs>] [--append] [--bin-out <DIR>]\n\
         or:    fontconv --bake-icons --out <DIR> [--ss <1..=8>] [--gamma <F32>] <Name>:<Size> ..."
            .to_string()
    })?;

    Ok(CliCommand::Font {
        spec: Spec {
            font_path,
            face_index,
            px_size,
            bpp,
            const_name,
            include_ascii,
            extra_chars,
            threshold,
            bitmap_strike,
            fallback_font,
            hint,
            gamma: gamma.unwrap_or(1.0),
            bin_out_dir,
        },
        out_path,
        append,
    })
}

fn run_font_cli(
    spec: &Spec,
    out_path: Option<&Path>,
    append: bool,
) -> Result<ConvertedFont, String> {
    let emit_header = if append {
        match out_path {
            Some(path) => !path.exists(),
            None => false,
        }
    } else {
        true
    };

    let converted = convert_font(spec, emit_header, out_path)?;

    if let Some(bin_dir) = &spec.bin_out_dir {
        fs::create_dir_all(bin_dir)
            .map_err(|e| format!("failed to create {}: {e}", bin_dir.display()))?;
        let bin_path = bin_dir.join(format!("{}.bin", spec.const_name));
        fs::write(&bin_path, &converted.packed_data)
            .map_err(|e| format!("failed to write {}: {e}", bin_path.display()))?;
    }

    if let Some(path) = out_path {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        if append && path.exists() {
            let mut existing = fs::read_to_string(path).map_err(|e| e.to_string())?;
            existing.push_str(&converted.rust_src);
            fs::write(path, existing).map_err(|e| e.to_string())?;
        } else {
            fs::write(path, &converted.rust_src).map_err(|e| e.to_string())?;
        }
    } else {
        print!("{}", converted.rust_src);
    }

    Ok(converted)
}

fn run_with_args(args: &[String]) -> Result<(), String> {
    match parse_args(args)? {
        CliCommand::Font {
            spec,
            out_path,
            append,
        } => {
            run_font_cli(&spec, out_path.as_deref(), append)?;
            Ok(())
        }
        CliCommand::BakeIcons(spec) => {
            bake_icons(&spec)?;
            Ok(())
        }
    }
}

fn main() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    run_with_args(&args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "ravomio-fontconv-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn find_sample_ttf() -> Option<PathBuf> {
        let candidates = [
            "/home/waya/Projects/Arcraven/CATCAT/assets/fonts/ResourceHanRoundedCN-Bold.ttf",
            "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/adwaita-sans-fonts/AdwaitaSans-Regular.ttf",
        ];
        candidates.iter().map(PathBuf::from).find(|p| p.is_file())
    }

    fn unpack_samples(packed: &[u8], count: usize, bpp: u8) -> Vec<u8> {
        let mask = ((1u16 << bpp) - 1) as u8;
        let pixels_per_byte = 8 / usize::from(bpp);
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            let byte = packed[idx / pixels_per_byte];
            let shift = 8 - usize::from(bpp) * ((idx % pixels_per_byte) + 1);
            out.push((byte >> shift) & mask);
        }
        out
    }

    fn verify_packed_font_integrity(font: &ConvertedFont) {
        assert!(font.line_height > 0);
        assert!(font.ascent > 0);
        assert!(matches!(font.bpp, 1 | 2 | 4 | 8));

        for pair in font.glyphs.windows(2) {
            assert!(
                pair[0].ch < pair[1].ch,
                "glyphs not sorted: {:?} >= {:?}",
                pair[0].ch,
                pair[1].ch
            );
        }

        let mut cursor = 0usize;
        for g in &font.glyphs {
            assert_eq!(g.data_offset as usize, cursor);
            let bits = usize::from(g.width) * usize::from(g.height) * usize::from(font.bpp);
            let byte_len = bits.div_ceil(8);
            assert!(cursor + byte_len <= font.packed_data.len());
            cursor += byte_len;
        }
        assert_eq!(cursor, font.packed_data.len());
    }

    #[test]
    fn pack_samples_all_bpps_exact() {
        let samples_8 = [0u8, 1, 64, 127, 128, 200, 255];
        let mut out = Vec::new();
        pack_samples(&samples_8, 8, &mut out);
        assert_eq!(out, samples_8);

        let samples_4 = [0u8, 85, 170, 255, 128];
        out.clear();
        pack_samples(&samples_4, 4, &mut out);
        assert_eq!(out, [0x05, 0xAF, 0x80]);
        assert_eq!(unpack_samples(&out, samples_4.len(), 4), [0, 5, 10, 15, 8]);

        let samples_2 = [0u8, 85, 170, 255, 200];
        out.clear();
        pack_samples(&samples_2, 2, &mut out);
        assert_eq!(out, [0x1B, 0x80]);
        assert_eq!(unpack_samples(&out, samples_2.len(), 2), [0, 1, 2, 3, 2]);

        let samples_1 = [0u8, 127, 128, 255, 0, 255, 0, 128, 255];
        out.clear();
        pack_samples(&samples_1, 1, &mut out);
        assert_eq!(out, [0x35, 0x80]);
        assert_eq!(
            unpack_samples(&out, samples_1.len(), 1),
            [0, 0, 1, 1, 0, 1, 0, 1, 1]
        );
    }

    #[test]
    fn gamma_lut_identity_and_darkening_monotone() {
        let id = build_gamma_lut(1.0);
        for (i, &v) in id.iter().enumerate() {
            assert_eq!(v, i as u8, "gamma=1.0 must be identity at {i}");
        }

        let dark = build_gamma_lut(0.80);
        assert_eq!(dark[0], 0);
        assert_eq!(dark[255], 255);
        for i in 0..255 {
            assert!(dark[i] <= dark[i + 1]);
        }
        for (i, &v) in dark.iter().enumerate() {
            assert!(v >= i as u8);
        }
        assert_eq!(dark[128], 147);
        assert!(dark[64] > 64);
        assert!(dark[192] > 192);

        let light = build_gamma_lut(1.5);
        assert_eq!(light[0], 0);
        assert_eq!(light[255], 255);
        for i in 0..255 {
            assert!(light[i] <= light[i + 1]);
            assert!(light[i] <= i as u8);
        }
    }

    #[test]
    fn gamma_boosts_packed_samples_across_all_bpps() {
        let raw = [0u8, 40, 80, 110, 128, 160, 210, 255];
        let lut = build_gamma_lut(0.80);
        let mut boosted = raw;
        apply_gamma_lut(&mut boosted, &lut);

        for bpp in [1u8, 2, 4, 8] {
            let mut packed_linear = Vec::new();
            let mut packed_boosted = Vec::new();
            pack_samples(&raw, bpp, &mut packed_linear);
            pack_samples(&boosted, bpp, &mut packed_boosted);

            let u_lin = unpack_samples(&packed_linear, raw.len(), bpp);
            let u_boo = unpack_samples(&packed_boosted, raw.len(), bpp);
            for (l, b) in u_lin.iter().zip(u_boo.iter()) {
                assert!(b >= l, "bpp={bpp}: boosted {b} < linear {l}");
            }
            assert!(
                u_boo.iter().map(|&v| u32::from(v)).sum::<u32>()
                    > u_lin.iter().map(|&v| u32::from(v)).sum::<u32>()
            );
        }
    }

    #[test]
    fn hinted_font_gamma_and_bin_out_single_sub_and_sibling() {
        let Some(font) = find_sample_ttf() else {
            return;
        };
        let dir = temp_dir("hint-bin");

        let base_spec = |hint: bool, gamma: f32| Spec {
            font_path: font.clone(),
            face_index: 0,
            px_size: 14.0,
            bpp: 4,
            const_name: "SAMPLE_14".into(),
            include_ascii: true,
            extra_chars: String::new(),
            threshold: 0.42,
            bitmap_strike: false,
            fallback_font: None,
            hint,
            gamma,
            bin_out_dir: None,
        };

        let unhinted = convert_font(&base_spec(false, 1.0), true, None).unwrap();
        let hinted = convert_font(&base_spec(true, 1.0), true, None).unwrap();
        let hinted_dark = convert_font(&base_spec(true, 0.80), true, None).unwrap();

        verify_packed_font_integrity(&unhinted);
        verify_packed_font_integrity(&hinted);
        verify_packed_font_integrity(&hinted_dark);
        assert_eq!(unhinted.glyphs.len(), hinted.glyphs.len());
        assert_ne!(unhinted.packed_data, hinted.packed_data);

        let sum_4bpp = |f: &ConvertedFont| -> u64 {
            f.glyphs
                .iter()
                .map(|g| {
                    let count = usize::from(g.width) * usize::from(g.height);
                    let byte_len = (count * 4).div_ceil(8);
                    let slice =
                        &f.packed_data[g.data_offset as usize..g.data_offset as usize + byte_len];
                    unpack_samples(slice, count, 4)
                        .into_iter()
                        .map(u64::from)
                        .sum::<u64>()
                })
                .sum()
        };
        assert!(sum_4bpp(&hinted_dark) > sum_4bpp(&hinted));

        // Same directory + multi-font --append + sibling dir relative include_bytes!
        let multi_rs = dir.join("fonts.rs");
        let bins_dir = dir.join("bins");
        run_with_args(&[
            "fontconv".into(),
            "--font".into(),
            font.display().to_string(),
            "--size".into(),
            "12".into(),
            "--bpp".into(),
            "4".into(),
            "--hint".into(),
            "--gamma".into(),
            "0.80".into(),
            "--name".into(),
            "F12".into(),
            "--chars".into(),
            "0123456789".into(),
            "--out".into(),
            multi_rs.display().to_string(),
            "--bin-out".into(),
            bins_dir.display().to_string(),
        ])
        .unwrap();

        run_with_args(&[
            "fontconv".into(),
            "--font".into(),
            font.display().to_string(),
            "--size".into(),
            "16".into(),
            "--bpp".into(),
            "8".into(),
            "--hint".into(),
            "--gamma".into(),
            "0.80".into(),
            "--name".into(),
            "F16".into(),
            "--chars".into(),
            "ABCDEF".into(),
            "--out".into(),
            multi_rs.display().to_string(),
            "--append".into(),
            "--bin-out".into(),
            bins_dir.display().to_string(),
        ])
        .unwrap();

        let text = fs::read_to_string(&multi_rs).unwrap();
        assert_eq!(
            text.matches("use crate::font::{PackedFont, PackedGlyph};")
                .count(),
            1
        );
        assert!(text.contains("data: include_bytes!(\"bins/F12.bin\"),"));
        assert!(text.contains("data: include_bytes!(\"bins/F16.bin\"),"));
        assert!(!text.contains("_DATA"));
        assert!(!fs::read(bins_dir.join("F12.bin")).unwrap().is_empty());
        assert!(!fs::read(bins_dir.join("F16.bin")).unwrap().is_empty());

        let sib_rs = dir.join("src").join("sib.rs");
        let assets_dir = dir.join("assets");
        run_with_args(&[
            "fontconv".into(),
            "--font".into(),
            font.display().to_string(),
            "--size".into(),
            "14".into(),
            "--bpp".into(),
            "4".into(),
            "--name".into(),
            "FSIB".into(),
            "--chars".into(),
            "XYZ".into(),
            "--out".into(),
            sib_rs.display().to_string(),
            "--bin-out".into(),
            assets_dir.display().to_string(),
        ])
        .unwrap();
        let sib_text = fs::read_to_string(&sib_rs).unwrap();
        assert!(sib_text.contains("data: include_bytes!(\"../assets/FSIB.bin\"),"));
        assert!(sib_rs.parent().unwrap().join("../assets/FSIB.bin").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bitmap_strike_validation_and_1bpp_gamma_darkening() {
        let Some(font) = find_sample_ttf() else {
            return;
        };

        // --bitmap-strike with bpp != 1 must error cleanly
        let err = convert_font(
            &Spec {
                font_path: font.clone(),
                face_index: 0,
                px_size: 12.0,
                bpp: 4,
                const_name: "BAD_STRIKE".into(),
                include_ascii: false,
                extra_chars: "A".into(),
                threshold: 0.42,
                bitmap_strike: true,
                fallback_font: None,
                hint: false,
                gamma: 1.0,
                bin_out_dir: None,
            },
            true,
            None,
        );
        assert!(err.is_err());

        // --bitmap-strike --bpp 1 with outline fallback on non-bitmap TTF
        let strike_fb = convert_font(
            &Spec {
                font_path: font.clone(),
                face_index: 0,
                px_size: 12.0,
                bpp: 1,
                const_name: "STRIKE_FB".into(),
                include_ascii: false,
                extra_chars: "ABC".into(),
                threshold: 0.42,
                bitmap_strike: true,
                fallback_font: Some(font.clone()),
                hint: true,
                gamma: 1.0,
                bin_out_dir: None,
            },
            true,
            None,
        )
        .expect("bitmap-strike fallback");
        verify_packed_font_integrity(&strike_fb);
        assert_eq!(strike_fb.strike_hits, 0);
        assert_eq!(strike_fb.glyphs.len(), 3);

        // 1-bpp outline mode also benefits from --gamma 0.80 stem darkening
        let linear_1bpp = convert_font(
            &Spec {
                font_path: font.clone(),
                face_index: 0,
                px_size: 14.0,
                bpp: 1,
                const_name: "MONO_LIN".into(),
                include_ascii: true,
                extra_chars: String::new(),
                threshold: 0.42,
                bitmap_strike: false,
                fallback_font: None,
                hint: true,
                gamma: 1.0,
                bin_out_dir: None,
            },
            true,
            None,
        )
        .expect("1bpp linear");
        let dark_1bpp = convert_font(
            &Spec {
                font_path: font,
                face_index: 0,
                px_size: 14.0,
                bpp: 1,
                const_name: "MONO_DARK".into(),
                include_ascii: true,
                extra_chars: String::new(),
                threshold: 0.42,
                bitmap_strike: false,
                fallback_font: None,
                hint: true,
                gamma: 0.80,
                bin_out_dir: None,
            },
            true,
            None,
        )
        .expect("1bpp dark");
        verify_packed_font_integrity(&linear_1bpp);
        verify_packed_font_integrity(&dark_1bpp);
        let bits_lin: u32 = linear_1bpp.packed_data.iter().map(|b| b.count_ones()).sum();
        let bits_dark: u32 = dark_1bpp.packed_data.iter().map(|b| b.count_ones()).sum();
        assert!(
            bits_dark >= bits_lin,
            "1-bpp gamma=0.80 must not lose inked pixels ({bits_dark} vs {bits_lin})"
        );
    }

    #[test]
    fn bake_icons_writes_exact_mask_files_with_multilevel_aa() {
        let dir = temp_dir("bake-icons");
        let args: Vec<String> = vec![
            "fontconv",
            "--bake-icons",
            "--out",
            dir.to_str().unwrap(),
            "--ss",
            "8",
            "--gamma",
            "0.85",
            "Bluetooth:18",
            "ChevronUp:16",
            "Undo:16",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        run_with_args(&args).unwrap();

        for (file, side) in [
            ("Bluetooth18.mask", 18usize),
            ("ChevronUp16.mask", 16usize),
            ("Undo16.mask", 16usize),
        ] {
            let bytes = fs::read(dir.join(file)).unwrap();
            assert_eq!(bytes.len(), side * side, "{file} size mismatch");
            let mid_aa = bytes.iter().filter(|&&a| a > 0 && a < 255).count();
            let max_alpha = bytes.iter().copied().max().unwrap_or(0);
            assert!(mid_aa > 0, "{file} must contain intermediate AA alpha values");
            assert!(
                max_alpha >= 180,
                "{file} must contain strong stroke pixels (got max={max_alpha})"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_flag_parsing_and_validation() {
        let base = vec!["fontconv".into(), "--font".into(), "dummy.ttf".into()];

        let CliCommand::Font { spec, .. } = parse_args(&base).expect("defaults") else {
            panic!("expected Font command");
        };
        assert!(!spec.hint);
        assert_eq!(spec.gamma, 1.0);
        assert!(spec.bin_out_dir.is_none());

        let mut a1 = base.clone();
        a1.extend(["--hint".into(), "--no-hint".into()]);
        let CliCommand::Font { spec, .. } = parse_args(&a1).unwrap() else {
            panic!("expected Font command");
        };
        assert!(!spec.hint);

        let mut a2 = base.clone();
        a2.extend(["--no-hint".into(), "--hint".into()]);
        let CliCommand::Font { spec, .. } = parse_args(&a2).unwrap() else {
            panic!("expected Font command");
        };
        assert!(spec.hint);

        for bad in ["0", "-0.8", "NaN", "inf"] {
            let mut a = base.clone();
            a.extend(["--gamma".into(), bad.into()]);
            assert!(parse_args(&a).is_err(), "expected error for --gamma {bad}");
        }

        // --bake-icons defaults and validation
        let bake_args: Vec<String> = vec![
            "fontconv",
            "--bake-icons",
            "--out",
            "/tmp/icons",
            "Bluetooth:18",
            "chevronup:16",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let CliCommand::BakeIcons(bs) = parse_args(&bake_args).unwrap() else {
            panic!("expected BakeIcons command");
        };
        assert_eq!(bs.supersample, 8);
        assert_eq!(bs.gamma, 0.85);
        assert_eq!(
            bs.items,
            vec![(IconName::Bluetooth, 18), (IconName::ChevronUp, 16)]
        );

        let bad_icon: Vec<String> = vec![
            "fontconv",
            "--bake-icons",
            "--out",
            "/tmp/icons",
            "NotAnIcon:16",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(parse_args(&bad_icon).is_err());
    }
}
