//! Host-side skip/rebuild reason report for declarative views (Issue #218).
//!
//! Consumes generator metadata on the host only so default `no_std` firmware
//! carries zero debug strings. Kept separate from single-frame duplicate layout
//! counts (#164).

/// Static stability classification inferred for a node parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamStability {
    /// Compile-time or invariant constant that should not change between frames.
    StableConstant,
    /// Collection tracked via an explicit version/epoch counter.
    VersionedCollection,
    /// Field expected to change on every frame.
    VolatilePerFrame,
    /// Parameter whose value cannot be compared for equality.
    Uncomparable,
}

impl ParamStability {
    /// Short human-readable label for host-side reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StableConstant => "stable-constant",
            Self::VersionedCollection => "versioned-collection",
            Self::VolatilePerFrame => "volatile-per-frame",
            Self::Uncomparable => "uncomparable",
        }
    }
}

/// Metadata emitted by the Mio generator for a single parameter dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamMeta {
    pub name: String,
    pub stability: ParamStability,
    pub comparable: bool,
}

impl ParamMeta {
    pub fn new(name: impl Into<String>, stability: ParamStability, comparable: bool) -> Self {
        Self {
            name: name.into(),
            stability,
            comparable,
        }
    }
}

/// Runtime change observation for a single parameter on the current frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamObservation {
    pub name: String,
    pub changed: bool,
}

impl ParamObservation {
    pub fn new(name: impl Into<String>, changed: bool) -> Self {
        Self {
            name: name.into(),
            changed,
        }
    }
}

/// Static generator metadata for a declarative view node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeMeta {
    pub node_id: String,
    pub params: Vec<ParamMeta>,
}

impl NodeMeta {
    pub fn new(node_id: impl Into<String>, params: Vec<ParamMeta>) -> Self {
        Self {
            node_id: node_id.into(),
            params,
        }
    }

    /// Whether every parameter dependency supports equality comparison.
    pub fn all_comparable(&self) -> bool {
        self.params.iter().all(|p| p.comparable && p.stability != ParamStability::Uncomparable)
    }

    /// Whether static analysis predicts this node is eligible for rebuild skipping.
    pub fn is_cache_eligible(&self) -> bool {
        self.all_comparable()
            && self
                .params
                .iter()
                .all(|p| p.stability != ParamStability::VolatilePerFrame)
    }
}

/// Actual rebuild outcome and primary cause for a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebuildReason {
    Skipped,
    FirstBuild,
    UncomparableParam {
        param: String,
    },
    VolatileParam {
        param: String,
    },
    ParamChanged {
        param: String,
        stability: ParamStability,
    },
}

/// Diagnostic report entry for a single declarative view node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSkipReport {
    pub node_id: String,
    pub dependencies: Vec<String>,
    pub comparable: bool,
    pub cache_eligible: bool,
    pub rebuilt: bool,
    pub reason: RebuildReason,
    pub mismatch: Option<String>,
}

/// Collection of per-node skip/rebuild reports for a frame or snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkipReport {
    pub nodes: Vec<NodeSkipReport>,
}

impl SkipReport {
    pub fn new(nodes: Vec<NodeSkipReport>) -> Self {
        Self { nodes }
    }

    /// Formats the report into a compact multi-line text table for host diagnostics.
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        for node in &self.nodes {
            let status = if node.rebuilt { "REBUILD" } else { "SKIP" };
            let reason = match &node.reason {
                RebuildReason::Skipped => "all dependencies unchanged".to_string(),
                RebuildReason::FirstBuild => "first build".to_string(),
                RebuildReason::UncomparableParam { param } => {
                    format!("uncomparable param `{param}`")
                }
                RebuildReason::VolatileParam { param } => {
                    format!("volatile param `{param}`")
                }
                RebuildReason::ParamChanged { param, stability } => {
                    format!("param `{param}` changed ({})", stability.as_str())
                }
            };
            out.push_str(&format!(
                "[{}] {} | deps=[{}] | comparable={} | cache_eligible={} | reason={}",
                status,
                node.node_id,
                node.dependencies.join(", "),
                node.comparable,
                node.cache_eligible,
                reason
            ));
            if let Some(mismatch) = &node.mismatch {
                out.push_str(&format!(" | MISMATCH: {mismatch}"));
            }
            out.push('\n');
        }
        out
    }
}

/// Evaluates a node's static metadata against runtime parameter observations.
pub fn analyze_node(
    meta: &NodeMeta,
    observations: &[ParamObservation],
    is_first_build: bool,
) -> NodeSkipReport {
    let dependencies: Vec<String> = meta.params.iter().map(|p| p.name.clone()).collect();
    let comparable = meta.all_comparable();
    let cache_eligible = meta.is_cache_eligible();

    if is_first_build {
        return NodeSkipReport {
            node_id: meta.node_id.clone(),
            dependencies,
            comparable,
            cache_eligible,
            rebuilt: true,
            reason: RebuildReason::FirstBuild,
            mismatch: None,
        };
    }

    if let Some(bad) = meta
        .params
        .iter()
        .find(|p| !p.comparable || p.stability == ParamStability::Uncomparable)
    {
        return NodeSkipReport {
            node_id: meta.node_id.clone(),
            dependencies,
            comparable,
            cache_eligible,
            rebuilt: true,
            reason: RebuildReason::UncomparableParam {
                param: bad.name.clone(),
            },
            mismatch: None,
        };
    }

    let mut mismatch: Option<String> = None;

    for param in &meta.params {
        let changed = observations
            .iter()
            .find(|obs| obs.name == param.name)
            .is_some_and(|obs| obs.changed);

        if param.stability == ParamStability::VolatilePerFrame {
            if !changed {
                mismatch = Some(format!(
                    "static volatile param `{}` did not change at runtime",
                    param.name
                ));
                continue;
            }
            return NodeSkipReport {
                node_id: meta.node_id.clone(),
                dependencies,
                comparable,
                cache_eligible,
                rebuilt: true,
                reason: RebuildReason::VolatileParam {
                    param: param.name.clone(),
                },
                mismatch,
            };
        }

        if changed {
            if param.stability == ParamStability::StableConstant {
                mismatch = Some(format!(
                    "static stable-constant param `{}` changed at runtime",
                    param.name
                ));
            }
            return NodeSkipReport {
                node_id: meta.node_id.clone(),
                dependencies,
                comparable,
                cache_eligible,
                rebuilt: true,
                reason: RebuildReason::ParamChanged {
                    param: param.name.clone(),
                    stability: param.stability,
                },
                mismatch,
            };
        }
    }

    NodeSkipReport {
        node_id: meta.node_id.clone(),
        dependencies,
        comparable,
        cache_eligible,
        rebuilt: false,
        reason: RebuildReason::Skipped,
        mismatch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_constant_and_versioned_collection_skip_when_unchanged() {
        let header = NodeMeta::new(
            "header_card",
            vec![
                ParamMeta::new("title", ParamStability::StableConstant, true),
                ParamMeta::new("items", ParamStability::VersionedCollection, true),
            ],
        );

        let obs = vec![
            ParamObservation::new("title", false),
            ParamObservation::new("items", false),
        ];

        let report = analyze_node(&header, &obs, false);
        assert!(report.comparable);
        assert!(report.cache_eligible);
        assert!(!report.rebuilt);
        assert_eq!(report.reason, RebuildReason::Skipped);
        assert!(report.mismatch.is_none());
    }

    #[test]
    fn versioned_collection_change_identifies_failing_param() {
        let list = NodeMeta::new(
            "item_list",
            vec![
                ParamMeta::new("label", ParamStability::StableConstant, true),
                ParamMeta::new("items", ParamStability::VersionedCollection, true),
            ],
        );

        let obs = vec![
            ParamObservation::new("label", false),
            ParamObservation::new("items", true),
        ];

        let report = analyze_node(&list, &obs, false);
        assert!(report.cache_eligible);
        assert!(report.rebuilt);
        assert_eq!(
            report.reason,
            RebuildReason::ParamChanged {
                param: "items".to_string(),
                stability: ParamStability::VersionedCollection,
            }
        );
        assert!(report.mismatch.is_none());
    }

    #[test]
    fn volatile_per_frame_field_marks_node_ineligible_and_rebuilds() {
        let ticker = NodeMeta::new(
            "clock_ticker",
            vec![
                ParamMeta::new("prefix", ParamStability::StableConstant, true),
                ParamMeta::new("frame_ms", ParamStability::VolatilePerFrame, true),
            ],
        );

        let obs = vec![
            ParamObservation::new("prefix", false),
            ParamObservation::new("frame_ms", true),
        ];

        let report = analyze_node(&ticker, &obs, false);
        assert!(report.comparable);
        assert!(!report.cache_eligible);
        assert!(report.rebuilt);
        assert_eq!(
            report.reason,
            RebuildReason::VolatileParam {
                param: "frame_ms".to_string(),
            }
        );
        assert!(report.mismatch.is_none());
    }

    #[test]
    fn detects_mismatch_when_stable_constant_changes_at_runtime() {
        let badge = NodeMeta::new(
            "status_badge",
            vec![ParamMeta::new("color", ParamStability::StableConstant, true)],
        );

        let obs = vec![ParamObservation::new("color", true)];
        let report = analyze_node(&badge, &obs, false);

        assert!(report.cache_eligible);
        assert!(report.rebuilt);
        assert!(
            report
                .mismatch
                .as_deref()
                .is_some_and(|m| m.contains("stable-constant") && m.contains("color"))
        );

        let formatted = SkipReport::new(vec![report]).format_text();
        assert!(formatted.contains("REBUILD"));
        assert!(formatted.contains("MISMATCH:"));
    }

    #[test]
    fn detects_mismatch_when_volatile_param_does_not_change() {
        let gauge = NodeMeta::new(
            "temp_gauge",
            vec![ParamMeta::new("raw_tick", ParamStability::VolatilePerFrame, true)],
        );

        let obs = vec![ParamObservation::new("raw_tick", false)];
        let report = analyze_node(&gauge, &obs, false);

        assert!(!report.cache_eligible);
        assert!(!report.rebuilt);
        assert!(
            report
                .mismatch
                .as_deref()
                .is_some_and(|m| m.contains("volatile") && m.contains("raw_tick"))
        );
    }

    #[test]
    fn uncomparable_param_disables_skipping() {
        let panel = NodeMeta::new(
            "custom_panel",
            vec![ParamMeta::new("callback", ParamStability::Uncomparable, false)],
        );

        let report = analyze_node(&panel, &[], false);
        assert!(!report.comparable);
        assert!(!report.cache_eligible);
        assert!(report.rebuilt);
        assert_eq!(
            report.reason,
            RebuildReason::UncomparableParam {
                param: "callback".to_string(),
            }
        );
    }
}
