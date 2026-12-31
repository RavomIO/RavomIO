//! Relayout pass & discard-reason diagnostics for the desktop simulator.
//!
//! Tracks logical layout passes (`measure`, `discard`, `commit`) separately from
//! physical strip flushes so repeated passes (e.g. initial popup sizing or
//! constraint oscillation) can be diagnosed without conflating strip count with
//! logical layout count.

use std::fmt::Write;

/// Phase of a single logical layout pass within a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayoutPassPhase {
    /// Measurement pass without committing SPI or business side effects.
    Measure,
    /// Pass discarded because a constraint or popup required another pass.
    Discard,
    /// Final committed pass that may emit SPI flushes and business actions.
    Commit,
}

/// Reason a logical layout pass was discarded or aborted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayoutDiscardReason {
    /// First-frame popup/overlay measurement changed layout bounds.
    PopupInitialMeasure,
    /// Layout size changed mid-pass and invalidated computed geometry.
    SizeChangedDuringPass,
    /// Repeated layout requests hit the bounded pass limit (oscillation).
    ConstraintOscillation,
}

impl RelayoutDiscardReason {
    /// Short stable label for reports and trace logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PopupInitialMeasure => "popup_initial_measure",
            Self::SizeChangedDuringPass => "size_changed_during_pass",
            Self::ConstraintOscillation => "constraint_oscillation",
        }
    }
}

/// Diagnostic record for one logical layout pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayoutPassRecord {
    pub pass_index: u8,
    pub phase: RelayoutPassPhase,
    pub trigger_node: Option<String>,
    pub reason: Option<RelayoutDiscardReason>,
    pub spi_committed: bool,
    pub business_actions: u32,
}

/// Per-frame relayout diagnostic summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayoutFrameDiag {
    pub frame_id: u64,
    pub max_passes: u8,
    /// Physical strip count for this frame, tracked separately from logical passes.
    pub physical_strips: u32,
    pub passes: Vec<RelayoutPassRecord>,
    pub aborted: bool,
    pub abort_reason: Option<RelayoutDiscardReason>,
    pub abort_trigger_node: Option<String>,
}

impl RelayoutFrameDiag {
    /// Creates an empty diagnostic summary for `frame_id` with a bounded `max_passes`.
    pub fn new(frame_id: u64, max_passes: u8) -> Self {
        Self {
            frame_id,
            max_passes: max_passes.max(1),
            physical_strips: 0,
            passes: Vec::new(),
            aborted: false,
            abort_reason: None,
            abort_trigger_node: None,
        }
    }

    /// Records the physical strip count rendered for this frame.
    pub fn set_physical_strips(&mut self, strips: u32) {
        self.physical_strips = strips;
    }

    /// Records a logical measurement pass (never commits SPI or business actions).
    pub fn record_measure(&mut self, trigger_node: Option<&str>) {
        let pass_index = self.next_pass_index();
        self.passes.push(RelayoutPassRecord {
            pass_index,
            phase: RelayoutPassPhase::Measure,
            trigger_node: trigger_node.map(str::to_owned),
            reason: None,
            spi_committed: false,
            business_actions: 0,
        });
    }

    /// Records a discarded pass with the triggering node and discard reason.
    pub fn record_discard(&mut self, trigger_node: &str, reason: RelayoutDiscardReason) {
        let pass_index = self.next_pass_index();
        self.passes.push(RelayoutPassRecord {
            pass_index,
            phase: RelayoutPassPhase::Discard,
            trigger_node: Some(trigger_node.to_owned()),
            reason: Some(reason),
            spi_committed: false,
            business_actions: 0,
        });
    }

    /// Records a committed pass.
    pub fn record_commit(&mut self, business_actions: u32, spi_committed: bool) {
        let pass_index = self.next_pass_index();
        self.passes.push(RelayoutPassRecord {
            pass_index,
            phase: RelayoutPassPhase::Commit,
            trigger_node: None,
            reason: None,
            spi_committed,
            business_actions,
        });
    }

    /// Marks the frame as aborted after hitting the relayout bound.
    pub fn abort(&mut self, trigger_node: &str, reason: RelayoutDiscardReason) {
        self.aborted = true;
        self.abort_reason = Some(reason);
        self.abort_trigger_node = Some(trigger_node.to_owned());
    }

    /// Total logical passes recorded (distinct from [`physical_strips`](Self::physical_strips)).
    pub fn logical_pass_count(&self) -> usize {
        self.passes.len()
    }

    /// Number of discarded passes in this frame.
    pub fn discard_count(&self) -> usize {
        self.passes
            .iter()
            .filter(|p| p.phase == RelayoutPassPhase::Discard)
            .count()
    }

    /// Number of committed passes in this frame.
    pub fn commit_count(&self) -> usize {
        self.passes
            .iter()
            .filter(|p| p.phase == RelayoutPassPhase::Commit)
            .count()
    }

    /// Number of passes that produced an SPI commit.
    pub fn spi_commit_count(&self) -> usize {
        self.passes.iter().filter(|p| p.spi_committed).count()
    }

    /// Total business actions executed across all passes in this frame.
    pub fn total_business_actions(&self) -> u32 {
        self.passes.iter().map(|p| p.business_actions).sum()
    }

    /// Formats a concise diagnostic report for simulator output / frame trace.
    pub fn format_report(&self) -> String {
        let mut out = String::new();
        let _ = write!(
            out,
            "frame={} logical_passes={} physical_strips={} discards={} commits={} spi_commits={} actions={}",
            self.frame_id,
            self.logical_pass_count(),
            self.physical_strips,
            self.discard_count(),
            self.commit_count(),
            self.spi_commit_count(),
            self.total_business_actions(),
        );
        if self.aborted {
            let reason = self
                .abort_reason
                .map(RelayoutDiscardReason::as_str)
                .unwrap_or("unknown");
            let node = self.abort_trigger_node.as_deref().unwrap_or("unknown");
            let _ = write!(out, " aborted=true reason={reason} trigger={node}");
        }
        out
    }

    fn next_pass_index(&self) -> u8 {
        self.passes.len() as u8
    }
}

/// Runs a bounded logical relayout loop for one frame.
///
/// `evaluate_pass(pass_index)` returns:
/// - `Ok(())` when layout converged and this pass may be committed;
/// - `Err((trigger_node, reason))` when this pass must be discarded and retried.
///
/// Discarded passes never invoke `on_commit` (preventing SPI commits and duplicate
/// business actions). If `max_passes` is reached without convergence, the frame is
/// marked aborted with [`RelayoutDiscardReason::ConstraintOscillation`].
pub fn run_bounded_relayout<E, C>(
    frame_id: u64,
    max_passes: u8,
    physical_strips: u32,
    mut evaluate_pass: E,
    mut on_commit: C,
) -> RelayoutFrameDiag
where
    E: FnMut(u8) -> Result<(), (String, RelayoutDiscardReason)>,
    C: FnMut() -> (u32, bool),
{
    let limit = max_passes.max(1);
    let mut diag = RelayoutFrameDiag::new(frame_id, limit);
    diag.set_physical_strips(physical_strips);

    for pass_idx in 0..limit {
        match evaluate_pass(pass_idx) {
            Ok(()) => {
                let (actions, spi_committed) = on_commit();
                diag.record_commit(actions, spi_committed);
                return diag;
            }
            Err((node, reason)) => {
                diag.record_discard(&node, reason);
                if pass_idx + 1 == limit {
                    diag.abort(&node, RelayoutDiscardReason::ConstraintOscillation);
                }
            }
        }
    }

    diag
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_pass_normal_frame_commits_once_and_separates_strips() {
        let mut commit_calls = 0u32;
        let diag = run_bounded_relayout(
            1,
            3,
            8,
            |_pass| Ok(()),
            || {
                commit_calls += 1;
                (1, true)
            },
        );

        assert_eq!(diag.logical_pass_count(), 1);
        assert_eq!(diag.physical_strips, 8);
        assert_eq!(diag.discard_count(), 0);
        assert_eq!(diag.commit_count(), 1);
        assert_eq!(diag.spi_commit_count(), 1);
        assert_eq!(diag.total_business_actions(), 1);
        assert_eq!(commit_calls, 1);
        assert!(!diag.aborted);
    }

    #[test]
    fn popup_initial_measure_uses_two_passes_without_double_commit() {
        let mut commit_calls = 0u32;
        let diag = run_bounded_relayout(
            2,
            3,
            6,
            |pass| {
                if pass == 0 {
                    Err((
                        String::from("confirm_popup"),
                        RelayoutDiscardReason::PopupInitialMeasure,
                    ))
                } else {
                    Ok(())
                }
            },
            || {
                commit_calls += 1;
                (1, true)
            },
        );

        assert_eq!(diag.logical_pass_count(), 2);
        assert_eq!(diag.physical_strips, 6);
        assert_eq!(diag.discard_count(), 1);
        assert_eq!(diag.commit_count(), 1);
        assert_eq!(diag.spi_commit_count(), 1);
        assert_eq!(diag.total_business_actions(), 1);
        assert_eq!(commit_calls, 1);
        assert!(!diag.aborted);
        assert_eq!(diag.passes[0].trigger_node.as_deref(), Some("confirm_popup"));
        assert_eq!(
            diag.passes[0].reason,
            Some(RelayoutDiscardReason::PopupInitialMeasure)
        );
        assert!(!diag.passes[0].spi_committed);
        assert_eq!(diag.passes[0].business_actions, 0);
    }

    #[test]
    fn constraint_oscillation_aborts_without_spi_commit_or_actions() {
        let mut commit_calls = 0u32;
        let diag = run_bounded_relayout(
            3,
            2,
            4,
            |_pass| {
                Err((
                    String::from("split_pane"),
                    RelayoutDiscardReason::SizeChangedDuringPass,
                ))
            },
            || {
                commit_calls += 1;
                (1, true)
            },
        );

        assert_eq!(diag.logical_pass_count(), 2);
        assert_eq!(diag.physical_strips, 4);
        assert_eq!(diag.discard_count(), 2);
        assert_eq!(diag.commit_count(), 0);
        assert_eq!(diag.spi_commit_count(), 0);
        assert_eq!(diag.total_business_actions(), 0);
        assert_eq!(commit_calls, 0);
        assert!(diag.aborted);
        assert_eq!(
            diag.abort_reason,
            Some(RelayoutDiscardReason::ConstraintOscillation)
        );
        assert_eq!(diag.abort_trigger_node.as_deref(), Some("split_pane"));

        let report = diag.format_report();
        assert!(report.contains("logical_passes=2"));
        assert!(report.contains("physical_strips=4"));
        assert!(report.contains("aborted=true"));
        assert!(report.contains("reason=constraint_oscillation"));
        assert!(report.contains("trigger=split_pane"));
    }
}
