#!/usr/bin/env python3
"""Verify hot-path rendering, typography, icon, and motion sync contract between RavomIO and Mio.

Compares the seven shared core hot-path modules:
  - surface.rs       (Canvas::blend_alpha_mask_clipped, ClippedCanvas fast path, StripBuffer::blit_2x)
  - pixel.rs         (Rgb565::blend_mask, Color::lerp_q16, Color::blend_over)
  - font.rs          (DynCanvasWrap::blend_alpha_mask_clipped, PackedFont, draw_text_line, draw_text_wrapped)
  - icon.rs          (draw_icon, draw_icon_aa, draw_icon_rotated_aa, draw_shapes_rotated_aa, rasterize_icon_ssaa)
  - accel.rs         (AcceleratedStripBuffer::blend_alpha_mask_clipped)
  - motion/fixed.rs  (FixedEasing::CubicOut Q16, FixedTransition)
  - motion/raster.rs (RasterFade, DiffCrossfade, CircularReveal::ring_banded,
                      CircularTransition, DirectionalWipe / CurtainTransition,
                      apply_soft_leading_edge)

Exits 0 only when:
  1. All required shared symbols, capabilities, and re-exports exist in both repos.
  2. Production code (outside #[cfg(test)]) is 100% identical (allowing only the in-crate
     `crate::icons` vs external `cpui_icons` module path in `icon.rs`).
  3. Test suites match with zero drift (allowing only the single Mio-only
     `#[cfg(feature = "std")]` guard on test diagnostics).
"""

from __future__ import annotations

import argparse
import difflib
import re
import sys
from pathlib import Path

SYNC_FILES: tuple[str, ...] = (
    "surface.rs",
    "pixel.rs",
    "font.rs",
    "icon.rs",
    "accel.rs",
    "motion/fixed.rs",
    "motion/raster.rs",
)

REQUIRED_SYMBOLS: dict[str, tuple[str, ...]] = {
    "surface.rs": (
        "pub trait Canvas",
        "fn blend_alpha_mask(",
        "fn blend_alpha_mask_clipped(",
        "pub struct StripBuffer",
        "pub fn blit_2x(",
        "pub struct ClippedCanvas",
        "pub fn unpack_alpha_sample(",
        "fn clipped_canvas_partial_clip_uses_fast_path_including_nested(",
        "fn blit_2x_matches_scalar_across_origins_clipping_and_parity(",
    ),
    "pixel.rs": (
        "pub struct Color",
        "pub fn lerp_q16(",
        "pub const fn blend_over(",
        "pub struct Rgb565",
        "pub trait Pixel",
        "fn blend_mask(",
    ),
    "font.rs": (
        "struct DynCanvasWrap",
        "fn blend_alpha_mask_clipped(",
        "pub struct PackedFont",
        "pub fn draw_text_line<",
        "pub fn draw_text_wrapped<",
        "fn draw_text_line_and_dyn_canvas_wrap_hit_clipped_mask_fast_path(",
    ),
    "icon.rs": (
        "pub fn draw_icon<",
        "pub fn draw_icon_rotated<",
        "pub fn draw_shapes_rotated<",
        "pub fn rasterize_icon_ssaa(",
        "pub fn draw_icon_aa<",
        "pub fn draw_icon_rotated_aa<",
        "pub fn draw_shapes_rotated_aa<",
        "fn ssaa_produces_multi_level_aa_on_diagonal_and_curved_icons(",
        "fn draw_icon_aa_and_rotated_aa_produce_smooth_coverage_and_clip_cleanly(",
    ),
    "accel.rs": (
        "pub struct AcceleratedStripBuffer",
        "fn blend_alpha_mask_clipped(",
        "fn accelerated_strip_buffer_forwards_clipped_alpha_mask(",
    ),
    "motion/fixed.rs": (
        "pub enum FixedEasing",
        "CubicOut,",
        "pub const fn at(",
        "pub struct FixedTransition",
        "fn cubic_out_matches_float_within_one_unit(",
    ),
    "motion/raster.rs": (
        "pub fn mix_rgb565(",
        "pub struct RasterFade",
        "pub fn with_easing(",
        "pub fn set_easing(",
        "pub fn with_zero_initial_lag(",
        "pub fn set_zero_initial_lag(",
        "pub fn begin_with_duration(",
        "pub fn can_defer_flush(",
        "pub fn phase(",
        "pub fn duration(",
        "pub struct DiffCrossfade",
        "pub fn dirty_bounds(",
        "pub fn retarget(",
        "pub fn blend_row(",
        "pub struct CircularReveal",
        "pub fn ring_banded(",
        "pub struct CircularTransition",
        "pub const fn with_cubic_out(",
        "pub const fn with_band_height(",
        "pub enum WipeDirection",
        "pub struct WipeStep",
        "pub type CurtainTransition = DirectionalWipe;",
        "pub struct DirectionalWipe",
        "pub const fn with_leading_edge(",
        "pub fn step_with_edge(",
        "pub fn apply_soft_leading_edge(",
        "fn raster_fade_asymmetric_cubic_out_and_zero_initial_lag(",
        "fn diff_crossfade_tight_bounds_noop_retarget_and_zero_duration(",
        "fn circular_transition_banded_coverage_and_284x240_command_reduction(",
        "fn directional_wipe_pause_resume_reverse_cancel_restart_and_soft_leading_edge(",
    ),
}

REQUIRED_MOTION_REEXPORTS: tuple[str, ...] = (
    "CircularReveal",
    "CircularTransition",
    "CurtainTransition",
    "DiffCrossfade",
    "DirectionalWipe",
    "FixedEasing",
    "FixedTransition",
    "RasterFade",
    "WipeDirection",
    "WipeStep",
    "apply_soft_leading_edge",
)

REQUIRED_LIB_EXTRA_REEXPORTS: tuple[str, ...] = (
    "PackedFont",
    "draw_text_line",
    "draw_icon",
    "draw_icon_aa",
    "draw_icon_rotated_aa",
    "draw_shapes_rotated_aa",
    "rasterize_icon_ssaa",
)

CFG_TEST_RE = re.compile(r"^#\[cfg\(test\)\]", re.MULTILINE)
STD_TEST_CFG_RE = re.compile(r'^[ \t]*#\[cfg\(feature = "std"\)\]\r?\n', re.MULTILINE)


def split_prod_and_test(source: str) -> tuple[str, str]:
    match = CFG_TEST_RE.search(source)
    if match is None:
        return source, ""
    return source[: match.start()], source[match.start() :]


def normalize_prod_section(rel: str, prod_src: str) -> str:
    # Normalize crate name in rustdoc examples (`mio_embedded` vs `ravomio_ui`).
    normalized = prod_src.replace("/// use mio_embedded::", "/// use ravomio_ui::")
    if rel == "icon.rs":
        # Mio imports `cpui_icons` as a workspace crate; RavomIO embeds it as `crate::icons`.
        return (
            normalized.replace("`cpui_icons::IconName`", "`crate::icons::IconName`")
            .replace("use cpui_icons::{", "use crate::icons::{")
        )
    return normalized


def normalize_test_section(test_src: str) -> str:
    # mio-embedded uses `#![cfg_attr(not(feature = "std"), no_std)]` while ravomio-ui
    # uses `#![cfg_attr(not(test), no_std)]` without a `std` Cargo feature.
    return STD_TEST_CFG_RE.sub("", test_src)


def format_diff(a: str, b: str, fromfile: str, tofile: str, max_lines: int = 80) -> str:
    lines = list(
        difflib.unified_diff(
            a.splitlines(keepends=True),
            b.splitlines(keepends=True),
            fromfile=fromfile,
            tofile=tofile,
        )
    )
    if len(lines) > max_lines:
        return "".join(lines[:max_lines]) + f"... ({len(lines) - max_lines} more diff lines)\n"
    return "".join(lines)


def check_reexports(src_dir: Path, label: str, errors: list[str]) -> None:
    checks: tuple[tuple[str, tuple[str, ...]], ...] = (
        ("motion.rs", REQUIRED_MOTION_REEXPORTS),
        ("lib.rs", REQUIRED_MOTION_REEXPORTS + REQUIRED_LIB_EXTRA_REEXPORTS),
    )
    for rel, required in checks:
        path = src_dir / rel
        if not path.is_file():
            errors.append(f"[{label}] missing file: {path}")
            continue
        text = path.read_text(encoding="utf-8")
        missing = [sym for sym in required if sym not in text]
        if missing:
            errors.append(
                f"[{label}] {rel} missing required re-exports: {', '.join(missing)}"
            )


def main() -> int:
    default_ravomio = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(
        description="Check RavomIO <-> Mio core rendering, font, icon & motion hot-path sync contract."
    )
    parser.add_argument(
        "--ravomio-root",
        type=Path,
        default=default_ravomio,
        help=f"Path to RavomIO repository root (default: {default_ravomio})",
    )
    parser.add_argument(
        "--mio-root",
        type=Path,
        default=None,
        help="Path to Mio repository root (default: <ravomio-root>/../Mio)",
    )
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="Print full unified diffs on drift.",
    )
    args = parser.parse_args()

    ravomio_root = args.ravomio_root.resolve()
    mio_root = (args.mio_root if args.mio_root is not None else ravomio_root.parent / "Mio").resolve()

    rav_src = ravomio_root / "crates" / "ui" / "src"
    mio_src = mio_root / "crates" / "mio-embedded" / "src"

    if not rav_src.is_dir():
        print(f"ERROR: RavomIO ui src directory not found: {rav_src}", file=sys.stderr)
        return 2
    if not mio_src.is_dir():
        print(f"ERROR: Mio mio-embedded src directory not found: {mio_src}", file=sys.stderr)
        return 2

    errors: list[str] = []
    max_diff_lines = 10_000 if args.verbose else 60

    print("Checking RavomIO <-> Mio hot-path sync contract:")
    print(f"  RavomIO: {rav_src}")
    print(f"  Mio:     {mio_src}")

    for rel in SYNC_FILES:
        rav_file = rav_src / rel
        mio_file = mio_src / rel
        if not rav_file.is_file():
            errors.append(f"missing RavomIO file: {rav_file}")
            continue
        if not mio_file.is_file():
            errors.append(f"missing Mio file: {mio_file}")
            continue

        rav_text = rav_file.read_text(encoding="utf-8")
        mio_text = mio_file.read_text(encoding="utf-8")

        missing_rav = [s for s in REQUIRED_SYMBOLS[rel] if s not in rav_text]
        missing_mio = [s for s in REQUIRED_SYMBOLS[rel] if s not in mio_text]
        if missing_rav:
            errors.append(f"[RavomIO] {rel} missing symbols: {', '.join(missing_rav)}")
        if missing_mio:
            errors.append(f"[Mio] {rel} missing symbols: {', '.join(missing_mio)}")

        rav_prod, rav_test = split_prod_and_test(rav_text)
        mio_prod, mio_test = split_prod_and_test(mio_text)

        rav_prod_norm = normalize_prod_section(rel, rav_prod)
        mio_prod_norm = normalize_prod_section(rel, mio_prod)

        prod_ok = rav_prod_norm == mio_prod_norm
        test_ok = normalize_test_section(rav_test) == normalize_test_section(mio_test)

        if not prod_ok:
            diff = format_diff(
                mio_prod_norm,
                rav_prod_norm,
                f"mio/{rel} (prod)",
                f"ravomio/{rel} (prod)",
                max_lines=max_diff_lines,
            )
            errors.append(f"[DRIFT] {rel} production code diverges:\n{diff}")
        if not test_ok:
            diff = format_diff(
                normalize_test_section(mio_test),
                normalize_test_section(rav_test),
                f"mio/{rel} (test)",
                f"ravomio/{rel} (test)",
                max_lines=max_diff_lines,
            )
            errors.append(f"[DRIFT] {rel} test suite diverges:\n{diff}")

        if prod_ok and test_ok and not missing_rav and not missing_mio:
            print(
                f"  [OK] {rel:<18} prod=exact test=exact symbols={len(REQUIRED_SYMBOLS[rel])}/{len(REQUIRED_SYMBOLS[rel])}"
            )
        else:
            print(f"  [FAIL] {rel}")

    check_reexports(rav_src, "RavomIO", errors)
    check_reexports(mio_src, "Mio", errors)

    if errors:
        print("\nSync contract verification FAILED:", file=sys.stderr)
        for err in errors:
            print(f"- {err}", file=sys.stderr)
        return 1

    total_reexports = len(REQUIRED_MOTION_REEXPORTS) + len(REQUIRED_LIB_EXTRA_REEXPORTS)
    print(
        f"  [OK] {'re-exports':<18} motion.rs + lib.rs ({total_reexports}/{total_reexports} shared symbols)"
    )
    print(
        f"Sync contract verification PASSED: 0 drift across all {len(SYNC_FILES)} hot-path modules."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
