//! Reusable linker map parsing and memory-region layout view.
//!
//! Unlike total-budget checks, this module inspects actual address intervals
//! across internal SRAM, external RAM, and executable regions to surface
//! overlaps, alignment holes, and unmapped sections.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{fmt::Write as _, path::Path};

/// High-level memory region category used in linker map reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryRegionKind {
    /// On-chip internal SRAM (data/bss/stack/heap).
    InternalSram,
    /// Off-chip external RAM (e.g. PSRAM/SDRAM).
    ExternalRam,
    /// Executable code/rodata region (e.g. flash/ROM/IRAM).
    Executable,
}

impl MemoryRegionKind {
    /// Human-readable label for CLI/report output.
    pub const fn label(self) -> &'static str {
        match self {
            Self::InternalSram => "Internal SRAM",
            Self::ExternalRam => "External RAM",
            Self::Executable => "Executable",
        }
    }
}

/// Declared target memory region bounds.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct MemoryRegion {
    pub name: String,
    pub kind: MemoryRegionKind,
    pub origin: u64,
    pub length: u64,
}

impl MemoryRegion {
    pub const fn end(&self) -> u64 {
        self.origin.saturating_add(self.length)
    }

    pub const fn contains_start(&self, addr: u64) -> bool {
        addr >= self.origin && addr < self.end()
    }
}

/// A single output section entry parsed from a linker map.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct MapSection {
    pub name: String,
    pub address: u64,
    pub size: u64,
}

impl MapSection {
    pub const fn end(&self) -> u64 {
        self.address.saturating_add(self.size)
    }
}

/// An unoccupied address hole before or between mapped sections.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RegionGap {
    pub start: u64,
    pub end: u64,
}

impl RegionGap {
    pub const fn size(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
}

/// An overlapping address interval between two sections in the same region.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SectionOverlap {
    pub region: String,
    pub first: String,
    pub second: String,
    pub start: u64,
    pub end: u64,
}

impl SectionOverlap {
    pub const fn size(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
}

/// Computed interval layout for one declared memory region.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RegionLayout {
    pub region: MemoryRegion,
    pub sections: Vec<MapSection>,
    pub gaps: Vec<RegionGap>,
    pub overlaps: Vec<SectionOverlap>,
    pub used_bytes: u64,
    pub tail_free_bytes: u64,
}

/// Full linker map analysis grouped by memory region.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LinkMapReport {
    pub regions: Vec<RegionLayout>,
    pub unmapped_sections: Vec<MapSection>,
}

impl LinkMapReport {
    /// Returns `true` if any two sections overlap in any region.
    pub fn has_overlaps(&self) -> bool {
        self.regions.iter().any(|r| !r.overlaps.is_empty())
    }

    /// Formats a concise human-readable address layout summary.
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        for layout in &self.regions {
            let r = &layout.region;
            let _ = writeln!(
                out,
                "[{}] {} (0x{:08x}..0x{:08x}, len={} B, used={} B, tail_free={} B)",
                r.kind.label(),
                r.name,
                r.origin,
                r.end(),
                r.length,
                layout.used_bytes,
                layout.tail_free_bytes
            );
            for sec in &layout.sections {
                let _ = writeln!(
                    out,
                    "  sec  {:<20} 0x{:08x}..0x{:08x} ({} B)",
                    sec.name,
                    sec.address,
                    sec.end(),
                    sec.size
                );
            }
            for gap in &layout.gaps {
                let _ = writeln!(
                    out,
                    "  gap  {:<20} 0x{:08x}..0x{:08x} ({} B)",
                    "<alignment/hole>",
                    gap.start,
                    gap.end,
                    gap.size()
                );
            }
            for ov in &layout.overlaps {
                let _ = writeln!(
                    out,
                    "  OVLP {} <-> {} 0x{:08x}..0x{:08x} ({} B)",
                    ov.first,
                    ov.second,
                    ov.start,
                    ov.end,
                    ov.size()
                );
            }
        }
        if !self.unmapped_sections.is_empty() {
            let _ = writeln!(out, "[Unmapped]");
            for sec in &self.unmapped_sections {
                let _ = writeln!(
                    out,
                    "  sec  {:<20} 0x{:08x}..0x{:08x} ({} B)",
                    sec.name,
                    sec.address,
                    sec.end(),
                    sec.size
                );
            }
        }
        out
    }
}

/// Returns linker flag arguments to emit a map file if `linker` is supported.
///
/// Returns `None` for unsupported linkers so callers can keep normal builds
/// and report the missing capability.
pub fn linker_map_args_for_linker(linker: &str, map_path: &Path) -> Option<Vec<String>> {
    let name = Path::new(linker)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(linker)
        .to_ascii_lowercase();

    let supported = name == "ld"
        || name == "lld"
        || name == "rust-lld"
        || name.ends_with("-ld")
        || name.ends_with("-lld")
        || name == "ld.lld";
    if !supported {
        return None;
    }

    Some(vec![format!("-Map={}", map_path.display())])
}

/// Default memory regions for the supported ESP32-C3 target board.
pub fn default_esp32c3_regions() -> Vec<MemoryRegion> {
    vec![
        MemoryRegion {
            name: "FLASH".into(),
            kind: MemoryRegionKind::Executable,
            origin: 0x4200_0000,
            length: 4 * 1024 * 1024,
        },
        MemoryRegion {
            name: "SRAM".into(),
            kind: MemoryRegionKind::InternalSram,
            origin: 0x3fc8_0000,
            length: 400 * 1024,
        },
    ]
}

fn parse_hex_u64(token: &str) -> Option<u64> {
    let hex = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))?;
    u64::from_str_radix(hex, 16).ok()
}

/// Parses GNU `ld` / `lld` output section records from linker map text.
///
/// Supports both single-line (`.text 0x42000020 0x100`) and wrapped two-line
/// (`.rodata` followed by `0x42001000 0x200`) entries. Zero-sized sections
/// are ignored.
pub fn parse_linker_map(input: &str) -> Result<Vec<MapSection>> {
    let mut sections = Vec::new();
    let mut pending_name: Option<&str> = None;

    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            pending_name = None;
            continue;
        }
        // Only top-level output sections start at column 0 with '.'
        let starts_at_col0 = !line.starts_with(char::is_whitespace);
        let mut parts = trimmed.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };

        if let Some(name) = pending_name.take()
            && let Some(size_s) = parts.next()
            && let (Some(address), Some(size)) = (parse_hex_u64(first), parse_hex_u64(size_s))
        {
            if size > 0 {
                sections.push(MapSection {
                    name: name.to_string(),
                    address,
                    size,
                });
            }
            continue;
        }

        if starts_at_col0 && first.starts_with('.') {
            match (parts.next(), parts.next()) {
                (Some(addr_s), Some(size_s)) => {
                    if let (Some(address), Some(size)) =
                        (parse_hex_u64(addr_s), parse_hex_u64(size_s))
                        && size > 0
                    {
                        sections.push(MapSection {
                            name: first.to_string(),
                            address,
                            size,
                        });
                    }
                }
                (None, None) => {
                    pending_name = Some(first);
                }
                _ => {}
            }
        }
    }

    Ok(sections)
}

/// Maps parsed sections into declared memory regions and finds gaps/overlaps.
pub fn analyze_link_map(regions: &[MemoryRegion], sections: &[MapSection]) -> LinkMapReport {
    let mut buckets: Vec<Vec<MapSection>> = vec![Vec::new(); regions.len()];
    let mut unmapped_sections = Vec::new();

    for sec in sections {
        if sec.size == 0 {
            continue;
        }
        if let Some(idx) = regions.iter().position(|r| r.contains_start(sec.address)) {
            buckets[idx].push(sec.clone());
        } else {
            unmapped_sections.push(sec.clone());
        }
    }

    unmapped_sections.sort_by_key(|s| (s.address, s.end()));

    let layouts = regions
        .iter()
        .zip(buckets)
        .map(|(region, mut secs)| {
            secs.sort_by_key(|s| (s.address, s.end()));
            let mut gaps = Vec::new();
            let mut overlaps = Vec::new();
            let mut used_bytes = 0u64;
            let mut cursor = region.origin;
            let mut prev_name: Option<String> = None;

            for sec in &secs {
                used_bytes = used_bytes.saturating_add(sec.size);
                if sec.address > cursor {
                    gaps.push(RegionGap {
                        start: cursor,
                        end: sec.address,
                    });
                } else if sec.address < cursor
                    && let Some(ref first) = prev_name
                {
                    overlaps.push(SectionOverlap {
                        region: region.name.clone(),
                        first: first.clone(),
                        second: sec.name.clone(),
                        start: sec.address,
                        end: cursor.min(sec.end()),
                    });
                }
                if sec.end() >= cursor {
                    cursor = sec.end();
                    prev_name = Some(sec.name.clone());
                }
            }

            let tail_free_bytes = region.end().saturating_sub(cursor);
            RegionLayout {
                region: region.clone(),
                sections: secs,
                gaps,
                overlaps,
                used_bytes,
                tail_free_bytes,
            }
        })
        .collect();

    LinkMapReport {
        regions: layouts,
        unmapped_sections,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_and_wrapped_sections_and_skips_zero_size() {
        let map = "\
.text           0x42000020      0x100
 .text.main     0x42000020       0x40 target/main.o
.rodata
                0x42000200       0x80
.empty          0x42000300        0x0
.data           0x3fc80000       0x40
";
        let secs = parse_linker_map(map).expect("parse map");
        assert_eq!(secs.len(), 3);
        assert_eq!(secs[0].name, ".text");
        assert_eq!(secs[0].address, 0x4200_0020);
        assert_eq!(secs[0].size, 0x100);
        assert_eq!(secs[1].name, ".rodata");
        assert_eq!(secs[1].address, 0x4200_0200);
        assert_eq!(secs[1].size, 0x80);
        assert_eq!(secs[2].name, ".data");
        assert_eq!(secs[2].address, 0x3fc8_0000);
        assert_eq!(secs[2].size, 0x40);
    }

    #[test]
    fn detects_gaps_overlaps_and_unmapped_sections() {
        let regions = vec![
            MemoryRegion {
                name: "SRAM".into(),
                kind: MemoryRegionKind::InternalSram,
                origin: 0x3fc8_0000,
                length: 0x1000,
            },
            MemoryRegion {
                name: "PSRAM".into(),
                kind: MemoryRegionKind::ExternalRam,
                origin: 0x3c00_0000,
                length: 0x2000,
            },
            MemoryRegion {
                name: "FLASH".into(),
                kind: MemoryRegionKind::Executable,
                origin: 0x4200_0000,
                length: 0x1000,
            },
        ];

        let map = "\
.data           0x3fc80010       0x40
.bss            0x3fc80040       0x20
.psram_buf      0x3c000000      0x100
.text           0x42000000      0x200
.orphan         0x50000000       0x10
";
        let secs = parse_linker_map(map).expect("parse map");
        let report = analyze_link_map(&regions, &secs);

        let sram = &report.regions[0];
        assert_eq!(sram.gaps.len(), 1);
        assert_eq!(sram.gaps[0].start, 0x3fc8_0000);
        assert_eq!(sram.gaps[0].end, 0x3fc8_0010);
        assert_eq!(sram.overlaps.len(), 1);
        assert_eq!(sram.overlaps[0].first, ".data");
        assert_eq!(sram.overlaps[0].second, ".bss");
        assert_eq!(sram.overlaps[0].start, 0x3fc8_0040);
        assert_eq!(sram.overlaps[0].end, 0x3fc8_0050);
        assert!(report.has_overlaps());

        assert_eq!(report.regions[1].used_bytes, 0x100);
        assert_eq!(report.regions[2].used_bytes, 0x200);
        assert_eq!(report.unmapped_sections.len(), 1);
        assert_eq!(report.unmapped_sections[0].name, ".orphan");

        let rendered = report.format_text();
        assert!(rendered.contains("Internal SRAM"));
        assert!(rendered.contains("External RAM"));
        assert!(rendered.contains("Executable"));
        assert!(rendered.contains("OVLP .data <-> .bss"));
        assert!(rendered.contains("[Unmapped]"));
    }

    #[test]
    fn linker_map_args_handles_supported_and_unsupported_linkers() {
        let p = Path::new("target/fw.map");
        assert_eq!(
            linker_map_args_for_linker("rust-lld", p),
            Some(vec!["-Map=target/fw.map".into()])
        );
        assert_eq!(
            linker_map_args_for_linker("riscv32-esp-elf-ld", p),
            Some(vec!["-Map=target/fw.map".into()])
        );
        assert_eq!(linker_map_args_for_linker("unknown-linker", p), None);
    }
}
