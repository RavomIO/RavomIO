//! Multi-image build and delivery manifest planner (Zephyr Sysbuild-inspired).
//!
//! Generates a deterministic, dependency-ordered delivery plan for optional
//! bootloader, application, and static asset images. Plan-only: never writes
//! to a device.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Role of an image inside a multi-image project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageKind {
    Bootloader,
    App,
    Asset,
}

/// Declared specification for a single image in a multi-image project.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageSpec {
    pub id: String,
    pub kind: ImageKind,
    pub target: String,
    pub offset: u64,
    pub size: u64,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub artifact_id: String,
}

/// Produced artifact record supplied by a build (or simulated build).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactState {
    pub id: String,
    pub artifact_id: String,
    pub path: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub stale: bool,
}

/// A single resolved entry in a [`DeliveryManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct DeliveryItem {
    pub order: usize,
    pub id: String,
    pub kind: ImageKind,
    pub target: String,
    pub offset: u64,
    pub size: u64,
    pub depends_on: Vec<String>,
    pub artifact_id: String,
    pub path: String,
    pub size_bytes: u64,
}

/// Deterministic, dependency-ordered delivery plan for one or more images.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct DeliveryManifest {
    pub items: Vec<DeliveryItem>,
    pub plan_only: bool,
}

impl DeliveryManifest {
    /// Returns the IDs of images that were added or changed compared to `previous`,
    /// sorted lexicographically for stability.
    pub fn changed_images(&self, previous: &DeliveryManifest) -> Vec<String> {
        let prev_map: BTreeMap<&str, &DeliveryItem> = previous
            .items
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect();
        let mut changed = Vec::new();
        for item in &self.items {
            match prev_map.get(item.id.as_str()) {
                Some(prev)
                    if prev.kind == item.kind
                        && prev.target == item.target
                        && prev.offset == item.offset
                        && prev.size == item.size
                        && prev.artifact_id == item.artifact_id
                        && prev.path == item.path
                        && prev.size_bytes == item.size_bytes => {}
                _ => changed.push(item.id.clone()),
            }
        }
        changed.sort();
        changed
    }
}

/// Validates image declarations, resolves dependency order, checks for cycles
/// and overlapping flash regions, rejects missing or stale artifacts, and
/// returns a deterministically ordered [`DeliveryManifest`].
pub fn plan_delivery(
    specs: &[ImageSpec],
    artifacts: &[ArtifactState],
) -> Result<DeliveryManifest> {
    ensure!(!specs.is_empty(), "at least one image spec is required");

    let mut spec_map: BTreeMap<&str, &ImageSpec> = BTreeMap::new();
    for spec in specs {
        ensure!(!spec.id.is_empty(), "image id must not be empty");
        ensure!(
            !spec.target.is_empty(),
            "image `{}` target must not be empty",
            spec.id
        );
        ensure!(spec.size > 0, "image `{}` size must be positive", spec.id);
        ensure!(
            !spec.artifact_id.is_empty(),
            "image `{}` artifact_id must not be empty",
            spec.id
        );
        ensure!(
            spec_map.insert(spec.id.as_str(), spec).is_none(),
            "duplicate image id `{}`",
            spec.id
        );
    }

    // Check for overlapping flash regions.
    let mut regions: Vec<(u64, u64, &str)> = Vec::with_capacity(specs.len());
    for spec in specs {
        let end = spec
            .offset
            .checked_add(spec.size)
            .with_context(|| format!("image `{}` flash region overflows u64", spec.id))?;
        regions.push((spec.offset, end, spec.id.as_str()));
    }
    regions.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(b.2)));
    for pair in regions.windows(2) {
        let (start_a, end_a, id_a) = pair[0];
        let (start_b, _end_b, id_b) = pair[1];
        if start_b < end_a {
            bail!(
                "overlapping flash region between `{id_a}` (0x{start_a:x}..0x{end_a:x}) and `{id_b}` (starts at 0x{start_b:x})"
            );
        }
    }

    // Build dependency graph and in-degree counts.
    let mut in_degree: BTreeMap<&str, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for spec in specs {
        in_degree.entry(spec.id.as_str()).or_insert(0);
        let mut seen_deps = BTreeSet::new();
        for dep in &spec.depends_on {
            ensure!(
                dep != &spec.id,
                "image `{}` cannot depend on itself",
                spec.id
            );
            ensure!(
                spec_map.contains_key(dep.as_str()),
                "image `{}` depends on missing image `{}`",
                spec.id,
                dep
            );
            if seen_deps.insert(dep.as_str()) {
                *in_degree.entry(spec.id.as_str()).or_insert(0) += 1;
                dependents
                    .entry(dep.as_str())
                    .or_default()
                    .push(spec.id.as_str());
            }
        }
    }

    // Deterministic Kahn's topological sort using BTreeSet (tie-break by id).
    let mut ready: BTreeSet<&str> = in_degree
        .iter()
        .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
        .collect();
    let mut ordered_ids: Vec<&str> = Vec::with_capacity(specs.len());
    while let Some(id) = ready.pop_first() {
        ordered_ids.push(id);
        if let Some(children) = dependents.get(id) {
            for &child in children {
                let deg = in_degree.get_mut(child).expect("child in in_degree");
                *deg -= 1;
                if *deg == 0 {
                    ready.insert(child);
                }
            }
        }
    }
    if ordered_ids.len() != specs.len() {
        let cyclic: Vec<&str> = in_degree
            .into_iter()
            .filter_map(|(id, deg)| (deg > 0).then_some(id))
            .collect();
        bail!(
            "cyclic dependency detected among images: {}",
            cyclic.join(", ")
        );
    }

    // Index artifacts and detect duplicates.
    let mut artifact_map: BTreeMap<&str, &ArtifactState> = BTreeMap::new();
    for art in artifacts {
        ensure!(
            artifact_map.insert(art.id.as_str(), art).is_none(),
            "duplicate artifact state for image `{}`",
            art.id
        );
    }

    // Assemble delivery items in deterministic topological order.
    let mut items = Vec::with_capacity(ordered_ids.len());
    for (order, id) in ordered_ids.into_iter().enumerate() {
        let spec = spec_map[id];
        let art = artifact_map
            .get(id)
            .with_context(|| format!("missing artifact for image `{id}`"))?;
        ensure!(
            !art.stale,
            "stale artifact rejected for image `{id}` (path: {})",
            art.path
        );
        ensure!(
            art.artifact_id == spec.artifact_id,
            "artifact identity mismatch for image `{id}`: expected `{}`, got `{}`",
            spec.artifact_id,
            art.artifact_id
        );
        ensure!(
            art.size_bytes <= spec.size,
            "artifact for image `{id}` ({} bytes) exceeds declared region size ({} bytes)",
            art.size_bytes,
            spec.size
        );
        let mut deps = spec.depends_on.clone();
        deps.sort();
        deps.dedup();
        items.push(DeliveryItem {
            order,
            id: spec.id.clone(),
            kind: spec.kind,
            target: spec.target.clone(),
            offset: spec.offset,
            size: spec.size,
            depends_on: deps,
            artifact_id: art.artifact_id.clone(),
            path: art.path.clone(),
            size_bytes: art.size_bytes,
        });
    }

    Ok(DeliveryManifest {
        items,
        plan_only: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_specs() -> Vec<ImageSpec> {
        vec![
            ImageSpec {
                id: "assets".into(),
                kind: ImageKind::Asset,
                target: "data".into(),
                offset: 0x0010_0000,
                size: 0x0002_0000,
                depends_on: vec![],
                artifact_id: "assets-v1".into(),
            },
            ImageSpec {
                id: "app".into(),
                kind: ImageKind::App,
                target: "riscv32imc-unknown-none-elf".into(),
                offset: 0x0001_0000,
                size: 0x0008_0000,
                depends_on: vec!["bootloader".into(), "assets".into()],
                artifact_id: "app-v1".into(),
            },
            ImageSpec {
                id: "bootloader".into(),
                kind: ImageKind::Bootloader,
                target: "riscv32imc-unknown-none-elf".into(),
                offset: 0x0000_0000,
                size: 0x0001_0000,
                depends_on: vec![],
                artifact_id: "boot-v1".into(),
            },
        ]
    }

    fn sample_artifacts() -> Vec<ArtifactState> {
        vec![
            ArtifactState {
                id: "bootloader".into(),
                artifact_id: "boot-v1".into(),
                path: "target/boot.bin".into(),
                size_bytes: 16 * 1024,
                stale: false,
            },
            ArtifactState {
                id: "app".into(),
                artifact_id: "app-v1".into(),
                path: "target/app.bin".into(),
                size_bytes: 128 * 1024,
                stale: false,
            },
            ArtifactState {
                id: "assets".into(),
                artifact_id: "assets-v1".into(),
                path: "target/assets.bin".into(),
                size_bytes: 32 * 1024,
                stale: false,
            },
        ]
    }

    #[test]
    fn single_image_workflow_compatible() {
        let specs = vec![ImageSpec {
            id: "app".into(),
            kind: ImageKind::App,
            target: "riscv32imc-unknown-none-elf".into(),
            offset: 0x0,
            size: 0x8_0000,
            depends_on: vec![],
            artifact_id: "app-v1".into(),
        }];
        let artifacts = vec![ArtifactState {
            id: "app".into(),
            artifact_id: "app-v1".into(),
            path: "target/app.bin".into(),
            size_bytes: 64 * 1024,
            stale: false,
        }];
        let manifest = plan_delivery(&specs, &artifacts).unwrap();
        assert!(manifest.plan_only);
        assert_eq!(manifest.items.len(), 1);
        assert_eq!(manifest.items[0].id, "app");
        assert_eq!(manifest.items[0].order, 0);
    }

    #[test]
    fn deterministic_topological_order_independent_of_input_order() {
        let specs_a = sample_specs();
        let mut specs_b = sample_specs();
        specs_b.reverse();

        let artifacts = sample_artifacts();
        let m_a = plan_delivery(&specs_a, &artifacts).unwrap();
        let m_b = plan_delivery(&specs_b, &artifacts).unwrap();
        assert_eq!(m_a, m_b);

        let ids: Vec<&str> = m_a.items.iter().map(|i| i.id.as_str()).collect();
        // `assets` and `bootloader` have no deps; sorted lexicographically before `app`.
        assert_eq!(ids, vec!["assets", "bootloader", "app"]);
    }

    #[test]
    fn rejects_cyclic_dependencies() {
        let mut specs = sample_specs();
        specs[2].depends_on.push("app".into()); // bootloader -> app -> bootloader
        let err = plan_delivery(&specs, &sample_artifacts())
            .unwrap_err()
            .to_string();
        assert!(err.contains("cyclic dependency"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_missing_image_and_missing_artifact() {
        let mut specs = sample_specs();
        specs[1].depends_on.push("recovery".into());
        let err = plan_delivery(&specs, &sample_artifacts())
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing image"), "unexpected error: {err}");

        let specs = sample_specs();
        let mut artifacts = sample_artifacts();
        artifacts.pop(); // drop assets
        let err = plan_delivery(&specs, &artifacts).unwrap_err().to_string();
        assert!(err.contains("missing artifact"), "unexpected error: {err}");
    }

    #[test]
    fn rejects_overlapping_flash_regions() {
        let mut specs = sample_specs();
        specs[1].offset = 0x0000_8000; // overlaps bootloader 0x0000_0000..0x0001_0000
        let err = plan_delivery(&specs, &sample_artifacts())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("overlapping flash region"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_stale_or_mismatched_artifacts() {
        let specs = sample_specs();
        let mut artifacts = sample_artifacts();
        artifacts[1].stale = true;
        let err = plan_delivery(&specs, &artifacts).unwrap_err().to_string();
        assert!(err.contains("stale artifact"), "unexpected error: {err}");

        let mut artifacts = sample_artifacts();
        artifacts[1].artifact_id = "app-v0".into();
        let err = plan_delivery(&specs, &artifacts).unwrap_err().to_string();
        assert!(err.contains("mismatch"), "unexpected error: {err}");
    }

    #[test]
    fn app_only_change_detected_without_affecting_other_images() {
        let specs_v1 = sample_specs();
        let artifacts_v1 = sample_artifacts();
        let m_v1 = plan_delivery(&specs_v1, &artifacts_v1).unwrap();

        let mut specs_v2 = sample_specs();
        specs_v2[1].artifact_id = "app-v2".into();
        let mut artifacts_v2 = sample_artifacts();
        artifacts_v2[1].artifact_id = "app-v2".into();
        artifacts_v2[1].size_bytes = 130 * 1024;
        let m_v2 = plan_delivery(&specs_v2, &artifacts_v2).unwrap();

        assert_eq!(m_v2.changed_images(&m_v1), vec!["app"]);
    }
}
