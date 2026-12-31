//! Static RAM budget accounting for UI rendering tiers and linker sections.
//!
//! Splits `.data`, `.bss`, strip buffer, double buffer, and reserved stack
//! without double-counting buffers that already reside in `.bss`.
//! Unknown stack upper bounds are represented explicitly as [`StackBound::Unknown`]
//! and are never reported as zero bytes.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Origin of the measured RAM figures. Host simulations and target-board
/// measurements are labeled separately so estimates are never confused with
/// hardware readings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RamMeasurementSource {
    /// Measured or estimated on the host simulator.
    HostSimulated,
    /// Measured from a target-board ELF/linker result.
    TargetMeasured,
}

impl fmt::Display for RamMeasurementSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostSimulated => f.write_str("host-simulated"),
            Self::TargetMeasured => f.write_str("target-measured"),
        }
    }
}

/// Reserved stack bound for static RAM accounting.
///
/// Use [`StackBound::Unknown`] when no linker or static analysis bound is
/// available; it is never reported as `0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "bytes", rename_all = "kebab-case")]
pub enum StackBound {
    Known(usize),
    Unknown,
}

impl fmt::Display for StackBound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(bytes) => write!(f, "{bytes} B"),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// Raw section and buffer sizes to account against a board's SRAM budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RamSectionBreakdown {
    pub data_bytes: usize,
    pub bss_bytes: usize,
    pub strip_buffer_bytes: usize,
    pub double_buffer_bytes: usize,
    /// When `true`, `strip_buffer_bytes` and `double_buffer_bytes` are already
    /// contained in `bss_bytes` (e.g. from linker output) and are NOT added a
    /// second time to the total.
    pub buffers_in_bss: bool,
    pub reserved_stack: StackBound,
}

/// A single line item in a [`RamBudgetReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RamContribution {
    pub name: String,
    pub bytes: usize,
    /// `true` when this buffer is already accounted for inside `.bss`.
    pub included_in_bss: bool,
}

/// Classification of known static RAM usage against the configured budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RamBudgetStatus {
    WithinBudget,
    ExactLimit,
    Exceeded,
}

impl fmt::Display for RamBudgetStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WithinBudget => f.write_str("within-budget"),
            Self::ExactLimit => f.write_str("exact-limit"),
            Self::Exceeded => f.write_str("exceeded"),
        }
    }
}

/// Evaluated static RAM budget report for a board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RamBudgetReport {
    pub board: String,
    pub source: RamMeasurementSource,
    pub budget_bytes: usize,
    pub total_known_bytes: usize,
    pub exceeded_bytes: usize,
    pub status: RamBudgetStatus,
    pub stack_bound: StackBound,
    pub stack_unknown: bool,
    pub contributions: Vec<RamContribution>,
    pub primary_contributor: Option<RamContribution>,
}

impl RamBudgetReport {
    /// Returns a human-readable summary that labels the measurement source,
    /// avoids printing `0` for an unknown stack bound, and highlights any
    /// over-budget bytes and the largest counted contributor.
    pub fn format_summary(&self) -> String {
        let stack_text = match self.stack_bound {
            StackBound::Known(bytes) => format!("{bytes} B"),
            StackBound::Unknown => "unknown (not counted as 0)".to_owned(),
        };
        let mut lines = Vec::new();
        lines.push(format!(
            "board={} source={} status={} known={} B budget={} B exceeded={} B stack={}",
            self.board,
            self.source,
            self.status,
            self.total_known_bytes,
            self.budget_bytes,
            self.exceeded_bytes,
            stack_text,
        ));
        for item in &self.contributions {
            if item.included_in_bss {
                lines.push(format!(
                    "  - {}: {} B (included in .bss; not double-counted)",
                    item.name, item.bytes
                ));
            } else {
                lines.push(format!("  - {}: {} B", item.name, item.bytes));
            }
        }
        if self.stack_unknown {
            lines.push("  - reserved_stack: unknown (upper bound unavailable)".to_owned());
        }
        if let Some(primary) = &self.primary_contributor {
            lines.push(format!(
                "primary_contributor: {} ({} B)",
                primary.name, primary.bytes
            ));
        }
        lines.join("\n")
    }
}

/// Evaluates static RAM usage against `budget_bytes`.
///
/// - When `breakdown.buffers_in_bss` is `true`, `strip_buffer_bytes` and
///   `double_buffer_bytes` are listed for visibility with
///   `included_in_bss = true` and are excluded from the total sum to prevent
///   double counting.
/// - When `breakdown.reserved_stack` is [`StackBound::Unknown`],
///   `stack_unknown` is set to `true` and `stack_bound` stays `Unknown`
///   rather than being reported as `0`.
pub fn evaluate_ram_budget(
    board: &str,
    budget_bytes: usize,
    source: RamMeasurementSource,
    breakdown: &RamSectionBreakdown,
) -> RamBudgetReport {
    let mut contributions = vec![
        RamContribution {
            name: ".data".to_owned(),
            bytes: breakdown.data_bytes,
            included_in_bss: false,
        },
        RamContribution {
            name: ".bss".to_owned(),
            bytes: breakdown.bss_bytes,
            included_in_bss: false,
        },
        RamContribution {
            name: "strip_buffer".to_owned(),
            bytes: breakdown.strip_buffer_bytes,
            included_in_bss: breakdown.buffers_in_bss,
        },
        RamContribution {
            name: "double_buffer".to_owned(),
            bytes: breakdown.double_buffer_bytes,
            included_in_bss: breakdown.buffers_in_bss,
        },
    ];

    let (stack_bytes, stack_unknown) = match breakdown.reserved_stack {
        StackBound::Known(bytes) => {
            contributions.push(RamContribution {
                name: "reserved_stack".to_owned(),
                bytes,
                included_in_bss: false,
            });
            (bytes, false)
        }
        StackBound::Unknown => (0, true),
    };

    let buffer_extra = if breakdown.buffers_in_bss {
        0
    } else {
        breakdown
            .strip_buffer_bytes
            .saturating_add(breakdown.double_buffer_bytes)
    };

    let total_known_bytes = breakdown
        .data_bytes
        .saturating_add(breakdown.bss_bytes)
        .saturating_add(buffer_extra)
        .saturating_add(stack_bytes);

    let exceeded_bytes = total_known_bytes.saturating_sub(budget_bytes);
    let status = if total_known_bytes < budget_bytes {
        RamBudgetStatus::WithinBudget
    } else if total_known_bytes == budget_bytes {
        RamBudgetStatus::ExactLimit
    } else {
        RamBudgetStatus::Exceeded
    };

    let primary_contributor = contributions
        .iter()
        .filter(|c| !c.included_in_bss)
        .max_by_key(|c| c.bytes)
        .cloned();

    RamBudgetReport {
        board: board.to_owned(),
        source,
        budget_bytes,
        total_known_bytes,
        exceeded_bytes,
        status,
        stack_bound: breakdown.reserved_stack,
        stack_unknown,
        contributions,
        primary_contributor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BOARD;

    #[test]
    fn within_exact_and_exceeded_budgets() {
        let base = RamSectionBreakdown {
            data_bytes: 512,
            bss_bytes: 2048,
            strip_buffer_bytes: 2048,
            double_buffer_bytes: 0,
            buffers_in_bss: false,
            reserved_stack: StackBound::Known(1024),
        };
        // total = 512 + 2048 + 2048 + 0 + 1024 = 5632
        let within = evaluate_ram_budget(BOARD, 8192, RamMeasurementSource::TargetMeasured, &base);
        assert_eq!(within.status, RamBudgetStatus::WithinBudget);
        assert_eq!(within.total_known_bytes, 5632);
        assert_eq!(within.exceeded_bytes, 0);
        assert!(!within.stack_unknown);

        let exact = evaluate_ram_budget(BOARD, 5632, RamMeasurementSource::TargetMeasured, &base);
        assert_eq!(exact.status, RamBudgetStatus::ExactLimit);
        assert_eq!(exact.exceeded_bytes, 0);

        let over = evaluate_ram_budget(BOARD, 4096, RamMeasurementSource::TargetMeasured, &base);
        assert_eq!(over.status, RamBudgetStatus::Exceeded);
        assert_eq!(over.exceeded_bytes, 1536);
        assert_eq!(over.primary_contributor.as_ref().unwrap().bytes, 2048);
    }

    #[test]
    fn buffers_in_bss_are_not_double_counted() {
        let breakdown = RamSectionBreakdown {
            data_bytes: 256,
            bss_bytes: 4096,
            strip_buffer_bytes: 2048,
            double_buffer_bytes: 2048,
            buffers_in_bss: true,
            reserved_stack: StackBound::Known(1024),
        };
        let report =
            evaluate_ram_budget(BOARD, 6000, RamMeasurementSource::TargetMeasured, &breakdown);
        // 256 + 4096 + 1024 = 5376 (buffers not added again)
        assert_eq!(report.total_known_bytes, 5376);
        assert_eq!(report.status, RamBudgetStatus::WithinBudget);
        assert_eq!(report.primary_contributor.as_ref().unwrap().name, ".bss");
        let summary = report.format_summary();
        assert!(summary.contains("not double-counted"));
    }

    #[test]
    fn unknown_stack_bound_is_never_reported_as_zero() {
        let breakdown = RamSectionBreakdown {
            data_bytes: 256,
            bss_bytes: 1024,
            strip_buffer_bytes: 2048,
            double_buffer_bytes: 0,
            buffers_in_bss: false,
            reserved_stack: StackBound::Unknown,
        };
        let report =
            evaluate_ram_budget(BOARD, 4096, RamMeasurementSource::HostSimulated, &breakdown);
        assert!(report.stack_unknown);
        assert_eq!(report.stack_bound, StackBound::Unknown);
        let summary = report.format_summary();
        assert!(summary.contains("source=host-simulated"));
        assert!(summary.contains("stack=unknown"));
        assert!(!summary.contains("stack=0"));
        assert!(summary.contains("reserved_stack: unknown"));
    }
}
