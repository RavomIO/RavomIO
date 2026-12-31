//! Firmware Flash size delta attribution between two ELF snapshots (#38).
//!
//! Compares two builds sharing the same target, optimization level, and lockfile,
//! separating loadable (Flash) sections from debug sections and attributing
//! symbol size changes to feature categories (fonts, icons, transitions,
//! acceleration) with unattributed deltas listed explicitly.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Build configuration that must match for a valid Flash diff comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildConfig {
    pub target: String,
    pub opt_level: String,
    pub lockfile_hash: String,
}

impl BuildConfig {
    /// Ensures both snapshots were built with identical target, opt level, and lockfile.
    pub fn ensure_comparable(&self, other: &Self) -> Result<()> {
        ensure!(
            self.target == other.target,
            "target mismatch: `{}` vs `{}`",
            self.target,
            other.target
        );
        ensure!(
            self.opt_level == other.opt_level,
            "opt_level mismatch: `{}` vs `{}`",
            self.opt_level,
            other.opt_level
        );
        ensure!(
            self.lockfile_hash == other.lockfile_hash,
            "lockfile_hash mismatch: `{}` vs `{}`",
            self.lockfile_hash,
            other.lockfile_hash
        );
        Ok(())
    }
}

/// Whether the ELF measurement comes from host simulation or board hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MeasurementDomain {
    HostSim,
    BoardHardware,
}

impl MeasurementDomain {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostSim => "host-sim",
            Self::BoardHardware => "board-hardware",
        }
    }
}

/// Classification of an ELF section for Flash accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SectionKind {
    Loadable,
    Debug,
    Other,
}

/// Classifies an ELF section name into loadable (Flash), debug, or other.
pub fn classify_section(name: &str) -> SectionKind {
    if name.starts_with(".debug")
        || matches!(name, ".comment" | ".symtab" | ".strtab" | ".shstrtab")
    {
        SectionKind::Debug
    } else if matches!(name, ".text" | ".rodata" | ".data" | ".vectors" | ".trap")
        || name.starts_with(".text.")
        || name.starts_with(".rodata.")
        || name.starts_with(".data.")
    {
        SectionKind::Loadable
    } else {
        SectionKind::Other
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionEntry {
    pub name: String,
    pub size_bytes: u64,
    pub kind: SectionKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolEntry {
    pub name: String,
    pub size_bytes: u64,
    pub section: String,
}

/// Feature bucket used to attribute Flash size deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FeatureCategory {
    Font,
    Icon,
    Transition,
    Acceleration,
    Unattributed,
}

impl FeatureCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Font => "font",
            Self::Icon => "icon",
            Self::Transition => "transition",
            Self::Acceleration => "acceleration",
            Self::Unattributed => "unattributed",
        }
    }
}

/// Deterministically classifies a symbol name into a feature category.
pub fn classify_symbol(name: &str) -> FeatureCategory {
    let lower = name.to_ascii_lowercase();
    if lower.contains("font") || lower.contains("glyph") || lower.contains("atlas") {
        FeatureCategory::Font
    } else if lower.contains("icon") || lower.contains("bitmap") || lower.contains("image") {
        FeatureCategory::Icon
    } else if lower.contains("transition") || lower.contains("anim") || lower.contains("ease") {
        FeatureCategory::Transition
    } else if lower.contains("accel") || lower.contains("dma") || lower.contains("blitter") {
        FeatureCategory::Acceleration
    } else {
        FeatureCategory::Unattributed
    }
}

/// Snapshot of ELF section and symbol sizes for a single build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElfSnapshot {
    pub label: String,
    pub config: BuildConfig,
    pub domain: MeasurementDomain,
    pub sections: Vec<SectionEntry>,
    pub symbols: Vec<SymbolEntry>,
}

impl ElfSnapshot {
    pub fn flash_bytes(&self) -> u64 {
        self.sections
            .iter()
            .filter(|s| s.kind == SectionKind::Loadable)
            .map(|s| s.size_bytes)
            .sum()
    }

    pub fn debug_bytes(&self) -> u64 {
        self.sections
            .iter()
            .filter(|s| s.kind == SectionKind::Debug)
            .map(|s| s.size_bytes)
            .sum()
    }

    pub fn other_bytes(&self) -> u64 {
        self.sections
            .iter()
            .filter(|s| s.kind == SectionKind::Other)
            .map(|s| s.size_bytes)
            .sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionDelta {
    pub name: String,
    pub kind: SectionKind,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub delta_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolDelta {
    pub name: String,
    pub category: FeatureCategory,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub delta_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryDelta {
    pub category: FeatureCategory,
    pub delta_bytes: i64,
    pub symbol_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashDiffReport {
    pub baseline_label: String,
    pub candidate_label: String,
    pub domain: MeasurementDomain,
    pub flash_before: u64,
    pub flash_after: u64,
    pub flash_delta: i64,
    pub debug_before: u64,
    pub debug_after: u64,
    pub debug_delta: i64,
    pub section_deltas: Vec<SectionDelta>,
    pub symbol_deltas: Vec<SymbolDelta>,
    pub category_deltas: Vec<CategoryDelta>,
    pub unattributed_delta: i64,
}

/// Computes a Flash size attribution report between `baseline` and `candidate`.
pub fn diff_elf_snapshots(
    baseline: &ElfSnapshot,
    candidate: &ElfSnapshot,
) -> Result<FlashDiffReport> {
    baseline.config.ensure_comparable(&candidate.config)?;
    ensure!(
        baseline.domain == candidate.domain,
        "measurement domain mismatch: `{}` vs `{}`",
        baseline.domain.as_str(),
        candidate.domain.as_str()
    );

    let mut before_sections: BTreeMap<&str, (u64, SectionKind)> = BTreeMap::new();
    for s in &baseline.sections {
        let entry = before_sections.entry(&s.name).or_insert((0, s.kind));
        entry.0 += s.size_bytes;
    }
    let mut after_sections: BTreeMap<&str, (u64, SectionKind)> = BTreeMap::new();
    for s in &candidate.sections {
        let entry = after_sections.entry(&s.name).or_insert((0, s.kind));
        entry.0 += s.size_bytes;
    }

    let mut section_names: BTreeMap<&str, SectionKind> = BTreeMap::new();
    for (&name, &(_, kind)) in &before_sections {
        section_names.insert(name, kind);
    }
    for (&name, &(_, kind)) in &after_sections {
        section_names.entry(name).or_insert(kind);
    }

    let mut section_deltas = Vec::new();
    for (name, kind) in section_names {
        let before_bytes = before_sections.get(name).map_or(0, |v| v.0);
        let after_bytes = after_sections.get(name).map_or(0, |v| v.0);
        let delta_bytes = after_bytes as i64 - before_bytes as i64;
        if delta_bytes != 0 {
            section_deltas.push(SectionDelta {
                name: name.to_string(),
                kind,
                before_bytes,
                after_bytes,
                delta_bytes,
            });
        }
    }

    let mut before_symbols: BTreeMap<&str, u64> = BTreeMap::new();
    for sym in &baseline.symbols {
        *before_symbols.entry(&sym.name).or_insert(0) += sym.size_bytes;
    }
    let mut after_symbols: BTreeMap<&str, u64> = BTreeMap::new();
    for sym in &candidate.symbols {
        *after_symbols.entry(&sym.name).or_insert(0) += sym.size_bytes;
    }

    let mut all_symbol_names: BTreeMap<&str, ()> = BTreeMap::new();
    for &name in before_symbols.keys() {
        all_symbol_names.insert(name, ());
    }
    for &name in after_symbols.keys() {
        all_symbol_names.insert(name, ());
    }

    let mut symbol_deltas = Vec::new();
    let mut category_totals: BTreeMap<FeatureCategory, (i64, usize)> = BTreeMap::new();

    for name in all_symbol_names.into_keys() {
        let before_bytes = before_symbols.get(name).copied().unwrap_or(0);
        let after_bytes = after_symbols.get(name).copied().unwrap_or(0);
        let delta_bytes = after_bytes as i64 - before_bytes as i64;
        if delta_bytes != 0 {
            let category = classify_symbol(name);
            let entry = category_totals.entry(category).or_insert((0, 0));
            entry.0 += delta_bytes;
            entry.1 += 1;
            symbol_deltas.push(SymbolDelta {
                name: name.to_string(),
                category,
                before_bytes,
                after_bytes,
                delta_bytes,
            });
        }
    }

    let category_deltas: Vec<CategoryDelta> = category_totals
        .into_iter()
        .map(|(category, (delta_bytes, symbol_count))| CategoryDelta {
            category,
            delta_bytes,
            symbol_count,
        })
        .collect();

    let unattributed_delta = category_deltas
        .iter()
        .find(|c| c.category == FeatureCategory::Unattributed)
        .map_or(0, |c| c.delta_bytes);

    let flash_before = baseline.flash_bytes();
    let flash_after = candidate.flash_bytes();
    let debug_before = baseline.debug_bytes();
    let debug_after = candidate.debug_bytes();

    Ok(FlashDiffReport {
        baseline_label: baseline.label.clone(),
        candidate_label: candidate.label.clone(),
        domain: baseline.domain,
        flash_before,
        flash_after,
        flash_delta: flash_after as i64 - flash_before as i64,
        debug_before,
        debug_after,
        debug_delta: debug_after as i64 - debug_before as i64,
        section_deltas,
        symbol_deltas,
        category_deltas,
        unattributed_delta,
    })
}

/// Formats a `FlashDiffReport` as a concise human-readable text report.
pub fn format_report(report: &FlashDiffReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Flash Diff [{}]: {} -> {}\n",
        report.domain.as_str(),
        report.baseline_label,
        report.candidate_label
    ));
    out.push_str(&format!(
        "  flash (loadable): {} -> {} bytes ({:+})\n",
        report.flash_before, report.flash_after, report.flash_delta
    ));
    out.push_str(&format!(
        "  debug (non-flash): {} -> {} bytes ({:+})\n",
        report.debug_before, report.debug_after, report.debug_delta
    ));
    out.push_str("  by category:\n");
    for cat in &report.category_deltas {
        out.push_str(&format!(
            "    {}: {:+} bytes ({} symbols)\n",
            cat.category.as_str(),
            cat.delta_bytes,
            cat.symbol_count
        ));
    }
    out.push_str(&format!(
        "  unattributed: {:+} bytes\n",
        report.unattributed_delta
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_config() -> BuildConfig {
        BuildConfig {
            target: "riscv32imc-unknown-none-elf".into(),
            opt_level: "z".into(),
            lockfile_hash: "sha256:abc123".into(),
        }
    }

    fn section(name: &str, size_bytes: u64) -> SectionEntry {
        SectionEntry {
            name: name.into(),
            size_bytes,
            kind: classify_section(name),
        }
    }

    fn symbol(name: &str, size_bytes: u64, section: &str) -> SymbolEntry {
        SymbolEntry {
            name: name.into(),
            size_bytes,
            section: section.into(),
        }
    }

    #[test]
    fn rejects_mismatched_build_config() {
        let a = ElfSnapshot {
            label: "base".into(),
            config: base_config(),
            domain: MeasurementDomain::HostSim,
            sections: vec![section(".text", 1000)],
            symbols: vec![],
        };
        let mut b = a.clone();
        b.config.opt_level = "3".into();
        let err = diff_elf_snapshots(&a, &b).unwrap_err();
        assert!(err.to_string().contains("opt_level mismatch"));
    }

    #[test]
    fn separates_flash_and_debug_and_attributes_categories() {
        let single_glyph = ElfSnapshot {
            label: "single-glyph".into(),
            config: base_config(),
            domain: MeasurementDomain::BoardHardware,
            sections: vec![
                section(".text", 4096),
                section(".rodata", 256),
                section(".debug_info", 2048),
            ],
            symbols: vec![
                symbol("ravomio_font_glyph_A", 64, ".rodata"),
                symbol("core_init", 512, ".text"),
            ],
        };
        let full_font_and_unused = ElfSnapshot {
            label: "full-font+unused".into(),
            config: base_config(),
            domain: MeasurementDomain::BoardHardware,
            sections: vec![
                section(".text", 4224),
                section(".rodata", 2304),
                section(".debug_info", 8192),
            ],
            symbols: vec![
                symbol("ravomio_font_glyph_A", 2048, ".rodata"),
                symbol("ravomio_icon_home", 64, ".rodata"),
                symbol("core_init", 640, ".text"),
                // unreferenced asset contributes 0 bytes
                symbol("unused_bitmap_splash", 0, ".rodata"),
            ],
        };

        let report = diff_elf_snapshots(&single_glyph, &full_font_and_unused).unwrap();
        assert_eq!(report.domain, MeasurementDomain::BoardHardware);
        assert_eq!(report.flash_before, 4352);
        assert_eq!(report.flash_after, 6528);
        assert_eq!(report.flash_delta, 2176);
        assert_eq!(report.debug_delta, 6144);
        assert_eq!(report.unattributed_delta, 128);
        assert!(
            report
                .symbol_deltas
                .iter()
                .all(|d| d.name != "unused_bitmap_splash")
        );

        let text = format_report(&report);
        assert!(text.contains("board-hardware"));
        assert!(text.contains("flash (loadable): 4352 -> 6528 bytes (+2176)"));
        assert!(text.contains("debug (non-flash): 2048 -> 8192 bytes (+6144)"));
        assert!(text.contains("font: +1984 bytes"));
        assert!(text.contains("unattributed: +128 bytes"));
    }
}
