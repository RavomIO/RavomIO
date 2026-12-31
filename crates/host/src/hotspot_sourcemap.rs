//! Sidecar node-ID-to-source-location mapping for timeline hotspot attribution.
//!
//! Keeps on-target trace events compact by recording only a short `node_id` and
//! [`RenderPhase`], then optionally expanding them against a build-matched
//! [`NodeSourceMap`] during host-side timeline export.

use std::collections::BTreeMap;

/// Rendering phase recorded for a declared UI node in a timeline span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderPhase {
    Build,
    Measure,
    Draw,
}

impl RenderPhase {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Measure => "measure",
            Self::Draw => "draw",
        }
    }
}

/// Source location metadata associated with a compact numeric node ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSourceEntry {
    pub node_id: u32,
    pub symbol: String,
    pub file: String,
    pub line: u32,
    pub column: u32,
}

/// Sidecar mapping generated at build time, guarded by a `build_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSourceMap {
    build_id: String,
    entries: BTreeMap<u32, NodeSourceEntry>,
}

impl NodeSourceMap {
    /// Creates an empty source map bound to a specific `build_id`.
    pub fn new(build_id: impl Into<String>) -> Self {
        Self {
            build_id: build_id.into(),
            entries: BTreeMap::new(),
        }
    }

    #[inline]
    pub fn build_id(&self) -> &str {
        &self.build_id
    }

    pub fn insert(&mut self, entry: NodeSourceEntry) {
        self.entries.insert(entry.node_id, entry);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Resolves a `node_id` only when the trace's `build_id` matches this map.
    pub fn resolve_for_build(
        &self,
        trace_build_id: &str,
        node_id: u32,
    ) -> Result<Option<&NodeSourceEntry>, SourceMapError> {
        if self.build_id != trace_build_id {
            return Err(SourceMapError::BuildIdMismatch {
                expected: self.build_id.clone(),
                actual: trace_build_id.to_string(),
            });
        }
        Ok(self.entries.get(&node_id))
    }
}

/// Errors produced when expanding compact trace spans with a sidecar source map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceMapError {
    BuildIdMismatch { expected: String, actual: String },
}

/// Compact on-target timeline span emitted during frame execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceSpan {
    pub node_id: u32,
    /// Instance index for dynamic lists (`None` for singleton nodes).
    pub instance_index: Option<u32>,
    pub phase: RenderPhase,
    pub start_us: u64,
    pub duration_us: u64,
}

/// Expanded timeline span enriched with optional source location info.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSpan {
    pub node_id: u32,
    pub instance_index: Option<u32>,
    pub phase: RenderPhase,
    pub start_us: u64,
    pub duration_us: u64,
    pub symbol: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

/// Expands a slice of compact [`TraceSpan`] records against an optional [`NodeSourceMap`].
///
/// If `source_map` is `Some`, its `build_id` must match `trace_build_id`; otherwise an
/// error is returned so stale maps never misattribute spans to the wrong source line.
pub fn expand_spans(
    trace_build_id: &str,
    spans: &[TraceSpan],
    source_map: Option<&NodeSourceMap>,
) -> Result<Vec<ResolvedSpan>, SourceMapError> {
    if let Some(map) = source_map
        && map.build_id() != trace_build_id
    {
        return Err(SourceMapError::BuildIdMismatch {
            expected: map.build_id().to_string(),
            actual: trace_build_id.to_string(),
        });
    }

    let mut out = Vec::with_capacity(spans.len());
    for span in spans {
        let entry = match source_map {
            Some(map) => map.entries.get(&span.node_id),
            None => None,
        };
        out.push(ResolvedSpan {
            node_id: span.node_id,
            instance_index: span.instance_index,
            phase: span.phase,
            start_us: span.start_us,
            duration_us: span.duration_us,
            symbol: entry.map(|e| e.symbol.clone()),
            file: entry.map(|e| e.file.clone()),
            line: entry.map(|e| e.line),
            column: entry.map(|e| e.column),
        });
    }
    Ok(out)
}

/// Sampling filter that restricts dynamic list tracing to selected item indices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListSamplingPolicy {
    sampled: BTreeMap<u32, Vec<u32>>,
}

impl ListSamplingPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures a list `node_id` to emit trace spans only for `indices`.
    pub fn sample_instances(&mut self, list_node_id: u32, mut indices: Vec<u32>) {
        indices.sort_unstable();
        indices.dedup();
        self.sampled.insert(list_node_id, indices);
    }

    /// Returns `true` if a span for `(node_id, instance_index)` should be recorded.
    pub fn should_record(&self, node_id: u32, instance_index: Option<u32>) -> bool {
        match (self.sampled.get(&node_id), instance_index) {
            (Some(allowed), Some(idx)) => allowed.binary_search(&idx).is_ok(),
            (Some(_), None) => true,
            (None, _) => true,
        }
    }
}

/// Summary comparing trace record volume and firmware size with tracing disabled vs enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverheadComparison {
    pub records_off: usize,
    pub records_on: usize,
    pub firmware_bytes_off: usize,
    pub firmware_bytes_on: usize,
}

impl OverheadComparison {
    #[inline]
    pub const fn record_delta(&self) -> isize {
        self.records_on as isize - self.records_off as isize
    }

    #[inline]
    pub const fn firmware_delta_bytes(&self) -> isize {
        self.firmware_bytes_on as isize - self.firmware_bytes_off as isize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_map() -> NodeSourceMap {
        let mut map = NodeSourceMap::new("build-abc123");
        map.insert(NodeSourceEntry {
            node_id: 7,
            symbol: String::from("ExpensiveChart"),
            file: String::from("src/chart.rs"),
            line: 42,
            column: 5,
        });
        map
    }

    #[test]
    fn locates_build_measure_draw_phases_for_expensive_subtree() {
        let map = sample_map();
        let spans = [
            TraceSpan {
                node_id: 7,
                instance_index: None,
                phase: RenderPhase::Build,
                start_us: 100,
                duration_us: 400,
            },
            TraceSpan {
                node_id: 7,
                instance_index: None,
                phase: RenderPhase::Measure,
                start_us: 500,
                duration_us: 300,
            },
            TraceSpan {
                node_id: 7,
                instance_index: None,
                phase: RenderPhase::Draw,
                start_us: 800,
                duration_us: 1200,
            },
        ];

        let resolved = expand_spans("build-abc123", &spans, Some(&map)).expect("build id matches");
        assert_eq!(resolved.len(), 3);
        assert_eq!(resolved[0].phase, RenderPhase::Build);
        assert_eq!(resolved[1].phase, RenderPhase::Measure);
        assert_eq!(resolved[2].phase, RenderPhase::Draw);
        for r in &resolved {
            assert_eq!(r.symbol.as_deref(), Some("ExpensiveChart"));
            assert_eq!(r.file.as_deref(), Some("src/chart.rs"));
            assert_eq!(r.line, Some(42));
            assert_eq!(r.column, Some(5));
        }
    }

    #[test]
    fn rejects_mismatched_build_id_without_misattributing_lines() {
        let map = sample_map();
        let spans = [TraceSpan {
            node_id: 7,
            instance_index: None,
            phase: RenderPhase::Draw,
            start_us: 10,
            duration_us: 90,
        }];

        let err = expand_spans("build-stale999", &spans, Some(&map)).unwrap_err();
        assert_eq!(
            err,
            SourceMapError::BuildIdMismatch {
                expected: String::from("build-abc123"),
                actual: String::from("build-stale999"),
            }
        );

        let err_single = map.resolve_for_build("build-stale999", 7).unwrap_err();
        assert_eq!(err_single, err);
    }

    #[test]
    fn expand_without_map_preserves_compact_spans() {
        let spans = [TraceSpan {
            node_id: 7,
            instance_index: None,
            phase: RenderPhase::Measure,
            start_us: 50,
            duration_us: 25,
        }];

        let resolved = expand_spans("build-abc123", &spans, None).expect("no map cannot mismatch");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].node_id, 7);
        assert_eq!(resolved[0].symbol, None);
        assert_eq!(resolved[0].file, None);
        assert_eq!(resolved[0].line, None);
    }

    #[test]
    fn dynamic_list_sampling_limits_recorded_instances() {
        let mut policy = ListSamplingPolicy::new();
        policy.sample_instances(12, vec![0, 5, 5, 9]);

        let recorded: Vec<u32> = (0..1000)
            .filter(|&idx| policy.should_record(12, Some(idx)))
            .collect();
        assert_eq!(recorded, vec![0, 5, 9]);
        assert!(policy.should_record(12, None));
        assert!(policy.should_record(99, Some(500)));
    }

    #[test]
    fn overhead_comparison_reports_deltas() {
        let cmp = OverheadComparison {
            records_off: 0,
            records_on: 3,
            firmware_bytes_off: 48_000,
            firmware_bytes_on: 48_128,
        };
        assert_eq!(cmp.record_delta(), 3);
        assert_eq!(cmp.firmware_delta_bytes(), 128);
    }
}
