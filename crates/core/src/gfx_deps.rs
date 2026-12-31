//! Advisory analyzer for unused graphics features activated via Cargo feature unification.
//!
//! Only inspects `DepKind::Normal` edges so host-only build or dev dependencies
//! never produce false positives when auditing target-side link usage.

use std::collections::{BTreeMap, BTreeSet};

/// Category of a tracked graphics feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GfxFeatureCategory {
    Image,
    Font,
    Debug,
}

impl GfxFeatureCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Font => "font",
            Self::Debug => "debug",
        }
    }
}

/// Cargo dependency kind. Only [`DepKind::Normal`] participates in target linking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DepKind {
    Normal,
    Build,
    Dev,
}

/// Directed edge in a resolved feature graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureEdge {
    pub from: String,
    pub to: String,
    pub kind: DepKind,
    pub enabled_features: Vec<String>,
}

/// Advisory finding for a graphics feature enabled on the target but absent from final link usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnusedGfxAdvice {
    pub category: GfxFeatureCategory,
    pub package: String,
    pub feature: String,
    /// All target-side activation chains from the root crate to `(package, feature)`.
    pub chains: Vec<Vec<String>>,
}

/// Lightweight Cargo feature-unification graph for a single root crate.
#[derive(Debug, Clone, Default)]
pub struct FeatureGraph {
    pub root: String,
    pub edges: Vec<FeatureEdge>,
}

impl FeatureGraph {
    pub fn new(root: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            edges: Vec::new(),
        }
    }

    pub fn add_edge(
        &mut self,
        from: impl Into<String>,
        to: impl Into<String>,
        kind: DepKind,
        enabled_features: impl IntoIterator<Item = impl Into<String>>,
    ) {
        self.edges.push(FeatureEdge {
            from: from.into(),
            to: to.into(),
            kind,
            enabled_features: enabled_features.into_iter().map(Into::into).collect(),
        });
    }

    /// Returns all sorted, cycle-free `Normal` activation chains from `self.root`
    /// that enable `feature` on `target_pkg`.
    ///
    /// Host-only `Build` and `Dev` edges are ignored.
    pub fn trace_feature(&self, target_pkg: &str, feature: &str) -> Vec<Vec<String>> {
        let mut adj: BTreeMap<&str, Vec<&FeatureEdge>> = BTreeMap::new();
        for edge in &self.edges {
            if edge.kind == DepKind::Normal {
                adj.entry(edge.from.as_str()).or_default().push(edge);
            }
        }

        let mut results = Vec::new();
        let mut path = vec![self.root.as_str()];
        let mut visited = BTreeSet::new();
        visited.insert(self.root.as_str());

        dfs_trace(
            self.root.as_str(),
            target_pkg,
            feature,
            &adj,
            &mut path,
            &mut visited,
            &mut results,
        );

        results.sort();
        results.dedup();
        results
    }

    /// Audits `tracked` features on `target_pkg` against `used_features` observed in
    /// the final target link result. Returns advisory entries only.
    pub fn audit_unused(
        &self,
        target_pkg: &str,
        tracked: &[(String, GfxFeatureCategory)],
        used_features: &[String],
    ) -> Vec<UnusedGfxAdvice> {
        let used: BTreeSet<&str> = used_features.iter().map(String::as_str).collect();
        let mut findings = Vec::new();

        for (feature, category) in tracked {
            if used.contains(feature.as_str()) {
                continue;
            }
            let chains = self.trace_feature(target_pkg, feature);
            if !chains.is_empty() {
                findings.push(UnusedGfxAdvice {
                    category: *category,
                    package: target_pkg.to_string(),
                    feature: feature.clone(),
                    chains,
                });
            }
        }

        findings
    }
}

fn dfs_trace<'a>(
    current: &'a str,
    target_pkg: &str,
    feature: &str,
    adj: &BTreeMap<&'a str, Vec<&'a FeatureEdge>>,
    path: &mut Vec<&'a str>,
    visited: &mut BTreeSet<&'a str>,
    results: &mut Vec<Vec<String>>,
) {
    let Some(edges) = adj.get(current) else {
        return;
    };

    for edge in edges {
        let next = edge.to.as_str();
        if next == target_pkg && edge.enabled_features.iter().any(|f| f == feature) {
            let mut chain: Vec<String> = path.iter().map(|s| (*s).to_string()).collect();
            chain.push(format!("{next}[{feature}]"));
            results.push(chain);
        }

        if visited.insert(next) {
            path.push(next);
            dfs_trace(next, target_pkg, feature, adj, path, visited, results);
            path.pop();
            visited.remove(next);
        }
    }
}

/// Formats advisory findings as human-readable suggestions.
pub fn format_advice(advices: &[UnusedGfxAdvice]) -> String {
    if advices.is_empty() {
        return "No unused graphics features detected on target.".to_string();
    }

    let mut out = String::new();
    for item in advices {
        out.push_str(&format!(
            "advice: unused {} feature `{}[{}]` enabled via:\n",
            item.category.as_str(),
            item.package,
            item.feature
        ));
        for chain in &item.chains {
            out.push_str(&format!("  - {}\n", chain.join(" -> ")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracked_defaults() -> Vec<(String, GfxFeatureCategory)> {
        vec![
            ("image-png".to_string(), GfxFeatureCategory::Image),
            ("font-cjk".to_string(), GfxFeatureCategory::Font),
            ("debug-overlay".to_string(), GfxFeatureCategory::Debug),
        ]
    }

    #[test]
    fn dual_indirect_sources_disable_one_still_enabled_disable_all_clears() {
        // Two independent dependencies both enable `ravomio-ui[image-png]`.
        let mut graph = FeatureGraph::new("minimal-ui");
        graph.add_edge("minimal-ui", "dep-a", DepKind::Normal, Vec::<&str>::new());
        graph.add_edge("minimal-ui", "dep-b", DepKind::Normal, Vec::<&str>::new());
        graph.add_edge("dep-a", "ravomio-ui", DepKind::Normal, ["image-png"]);
        graph.add_edge("dep-b", "ravomio-ui", DepKind::Normal, ["image-png"]);

        let tracked = tracked_defaults();
        let used: Vec<String> = Vec::new();

        // Both active -> 2 chains reported.
        let both = graph.audit_unused("ravomio-ui", &tracked, &used);
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].category, GfxFeatureCategory::Image);
        assert_eq!(
            both[0].chains,
            vec![
                vec!["minimal-ui", "dep-a", "ravomio-ui[image-png]"],
                vec!["minimal-ui", "dep-b", "ravomio-ui[image-png]"],
            ]
        );

        // Disable one source (`dep-a`) -> still active via `dep-b`.
        let mut one_disabled = FeatureGraph::new("minimal-ui");
        one_disabled.add_edge("minimal-ui", "dep-a", DepKind::Normal, Vec::<&str>::new());
        one_disabled.add_edge("minimal-ui", "dep-b", DepKind::Normal, Vec::<&str>::new());
        one_disabled.add_edge("dep-b", "ravomio-ui", DepKind::Normal, ["image-png"]);

        let one = one_disabled.audit_unused("ravomio-ui", &tracked, &used);
        assert_eq!(one.len(), 1);
        assert_eq!(
            one[0].chains,
            vec![vec!["minimal-ui", "dep-b", "ravomio-ui[image-png]"]]
        );

        // Disable all sources -> no unused feature advice.
        let mut all_disabled = FeatureGraph::new("minimal-ui");
        all_disabled.add_edge("minimal-ui", "dep-a", DepKind::Normal, Vec::<&str>::new());
        all_disabled.add_edge("minimal-ui", "dep-b", DepKind::Normal, Vec::<&str>::new());

        let none = all_disabled.audit_unused("ravomio-ui", &tracked, &used);
        assert!(none.is_empty());
        assert_eq!(
            format_advice(&none),
            "No unused graphics features detected on target."
        );
    }

    #[test]
    fn host_only_build_and_dev_deps_do_not_false_positive() {
        let mut graph = FeatureGraph::new("minimal-ui");
        // Host-only build and dev dependencies enable font & debug features.
        graph.add_edge("minimal-ui", "build-tool", DepKind::Build, Vec::<&str>::new());
        graph.add_edge("build-tool", "ravomio-ui", DepKind::Normal, ["font-cjk"]);
        graph.add_edge("minimal-ui", "ravomio-ui", DepKind::Dev, ["debug-overlay"]);
        // Target normal dep enables only image-png, which is actually used.
        graph.add_edge("minimal-ui", "ravomio-ui", DepKind::Normal, ["image-png"]);

        let tracked = tracked_defaults();
        let used = vec!["image-png".to_string()];

        let findings = graph.audit_unused("ravomio-ui", &tracked, &used);
        assert!(
            findings.is_empty(),
            "host-only build/dev deps must not trigger target unused-feature advice: {findings:?}"
        );
    }

    #[test]
    fn format_advice_lists_category_and_chains() {
        let advices = vec![UnusedGfxAdvice {
            category: GfxFeatureCategory::Debug,
            package: "ravomio-ui".to_string(),
            feature: "debug-overlay".to_string(),
            chains: vec![vec![
                "minimal-ui".to_string(),
                "helper".to_string(),
                "ravomio-ui[debug-overlay]".to_string(),
            ]],
        }];
        let text = format_advice(&advices);
        assert!(text.contains("unused debug feature `ravomio-ui[debug-overlay]`"));
        assert!(text.contains("minimal-ui -> helper -> ravomio-ui[debug-overlay]"));
    }
}
