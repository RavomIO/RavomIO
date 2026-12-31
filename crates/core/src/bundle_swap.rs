use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

const POINTER_FILE: &str = "pointer.toml";
const SLOTS_DIR: &str = "slots";
/// Conservative serialized metadata overhead reserved for pointer and manifest files.
pub const METADATA_OVERHEAD_BYTES: usize = 1024;

/// 32-bit FNV-1a checksum used to verify bundle payloads without extra dependencies.
pub fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in bytes {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Metadata stored alongside a resource bundle slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleManifest {
    pub version: u32,
    pub compat_abi: u32,
    pub payload_len: usize,
    pub checksum: u32,
}

/// In-memory resource bundle ready to be staged into a [`BundleStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundlePayload {
    pub manifest: BundleManifest,
    pub data: Vec<u8>,
}

impl BundlePayload {
    /// Builds a payload with a computed checksum and exact byte length.
    pub fn new(version: u32, compat_abi: u32, data: Vec<u8>) -> Self {
        let checksum = fnv1a_32(&data);
        let payload_len = data.len();
        Self {
            manifest: BundleManifest {
                version,
                compat_abi,
                payload_len,
                checksum,
            },
            data,
        }
    }
}

/// Boot-time compatibility contract checked before accepting a candidate or active bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootCompatContract {
    pub expected_abi: u32,
    pub max_bundle_bytes: usize,
}

/// Verifies that a bundle manifest and payload match the boot compatibility contract and checksum.
pub fn check_bundle_compat(
    manifest: &BundleManifest,
    data: &[u8],
    compat: &BootCompatContract,
) -> Result<()> {
    ensure!(
        manifest.compat_abi == compat.expected_abi,
        "bundle v{} ABI mismatch: expected {}, got {}",
        manifest.version,
        compat.expected_abi,
        manifest.compat_abi
    );
    ensure!(
        data.len() == manifest.payload_len,
        "bundle v{} length mismatch: manifest {}, actual {}",
        manifest.version,
        manifest.payload_len,
        data.len()
    );
    ensure!(
        data.len() <= compat.max_bundle_bytes,
        "bundle v{} size {} exceeds max allowed {}",
        manifest.version,
        data.len(),
        compat.max_bundle_bytes
    );
    let actual_checksum = fnv1a_32(data);
    ensure!(
        actual_checksum == manifest.checksum,
        "bundle v{} checksum mismatch: expected {:#010x}, got {:#010x}",
        manifest.version,
        manifest.checksum,
        actual_checksum
    );
    Ok(())
}

/// Persistence step where the simulator can inject a power-loss interruption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapStage {
    WriteCandidate,
    VerifyCandidate,
    CommitPointer,
    ReclaimOld,
}

/// State persisted in `pointer.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PointerStage {
    Stable,
    PendingCommit,
    Committed,
}

/// Atomic slot pointer persisted on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivePointer {
    pub active_version: u32,
    pub previous_version: Option<u32>,
    pub stage: PointerStage,
}

/// Storage budget report for staging a candidate bundle without overwriting the active one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageBudgetReport {
    pub total_capacity_bytes: usize,
    pub active_bytes: usize,
    pub candidate_bytes: usize,
    pub metadata_overhead_bytes: usize,
    pub peak_required_bytes: usize,
    pub extra_budget_bytes: usize,
    pub fits: bool,
}

/// Result returned by [`BundleStore::boot_select`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSelection {
    pub selected_version: u32,
    pub recovered_from_power_loss: bool,
    pub reclaimed_old: bool,
}

/// File-backed simulator for staged resource bundle swaps (does not touch real Flash).
pub struct BundleStore {
    root: PathBuf,
    capacity_bytes: usize,
    compat: BootCompatContract,
}

impl BundleStore {
    /// Initializes a new store directory with a valid initial active bundle.
    pub fn init(
        root: impl Into<PathBuf>,
        capacity_bytes: usize,
        compat: BootCompatContract,
        initial: &BundlePayload,
    ) -> Result<Self> {
        let store = Self {
            root: root.into(),
            capacity_bytes,
            compat,
        };
        check_bundle_compat(&initial.manifest, &initial.data, &compat)?;
        fs::create_dir_all(store.slots_dir())
            .with_context(|| format!("failed to create slots dir in {}", store.root.display()))?;
        let required = initial.data.len().saturating_add(METADATA_OVERHEAD_BYTES);
        ensure!(
            required <= capacity_bytes,
            "initial bundle requires {} bytes, exceeds capacity {}",
            required,
            capacity_bytes
        );
        store.write_slot(initial)?;
        store.write_pointer(&ActivePointer {
            active_version: initial.manifest.version,
            previous_version: None,
            stage: PointerStage::Stable,
        })?;
        Ok(store)
    }

    /// Re-opens an existing store directory (simulating a reboot).
    pub fn open(
        root: impl Into<PathBuf>,
        capacity_bytes: usize,
        compat: BootCompatContract,
    ) -> Self {
        Self {
            root: root.into(),
            capacity_bytes,
            compat,
        }
    }

    /// Reports the peak and extra storage budget required to stage a candidate of `candidate_len`.
    pub fn budget_report(&self, candidate_len: usize) -> Result<StorageBudgetReport> {
        let pointer = self.read_pointer()?;
        let active_bytes = self
            .load_slot(pointer.active_version)
            .map(|p| p.data.len())
            .unwrap_or(0);
        let peak_required_bytes = active_bytes
            .saturating_add(candidate_len)
            .saturating_add(METADATA_OVERHEAD_BYTES);
        let extra_budget_bytes = candidate_len.saturating_add(METADATA_OVERHEAD_BYTES);
        Ok(StorageBudgetReport {
            total_capacity_bytes: self.capacity_bytes,
            active_bytes,
            candidate_bytes: candidate_len,
            metadata_overhead_bytes: METADATA_OVERHEAD_BYTES,
            peak_required_bytes,
            extra_budget_bytes,
            fits: peak_required_bytes <= self.capacity_bytes,
        })
    }

    /// Stages, verifies, commits, and reclaims a candidate bundle.
    ///
    /// When `fail_after` is `Some(stage)`, returns an error immediately after persisting `stage`
    /// to simulate a power loss.
    pub fn stage_and_swap(
        &self,
        candidate: &BundlePayload,
        fail_after: Option<SwapStage>,
    ) -> Result<()> {
        let pointer = self.read_pointer()?;
        let old_version = pointer.active_version;
        ensure!(
            candidate.manifest.version != old_version,
            "candidate version {} must differ from active version {}",
            candidate.manifest.version,
            old_version
        );

        let budget = self.budget_report(candidate.data.len())?;
        ensure!(
            budget.fits,
            "insufficient storage for staged swap: need {} bytes (extra {} bytes), capacity {} bytes",
            budget.peak_required_bytes,
            budget.extra_budget_bytes,
            budget.total_capacity_bytes
        );

        // Stage 1: write candidate slot without touching active slot or pointer.
        self.write_slot(candidate)?;
        if fail_after == Some(SwapStage::WriteCandidate) {
            bail!("simulated power loss after WriteCandidate");
        }

        // Stage 2: verify candidate from disk using boot compatibility checks.
        let disk_candidate = self.load_slot(candidate.manifest.version)?;
        check_bundle_compat(&disk_candidate.manifest, &disk_candidate.data, &self.compat)?;
        if fail_after == Some(SwapStage::VerifyCandidate) {
            bail!("simulated power loss after VerifyCandidate");
        }

        // Stage 3: atomically commit pointer to candidate while preserving old slot.
        self.write_pointer(&ActivePointer {
            active_version: candidate.manifest.version,
            previous_version: Some(old_version),
            stage: PointerStage::Committed,
        })?;
        if fail_after == Some(SwapStage::CommitPointer) {
            bail!("simulated power loss after CommitPointer");
        }

        // Stage 4: reclaim old slot and mark pointer stable.
        self.remove_slot(old_version);
        self.write_pointer(&ActivePointer {
            active_version: candidate.manifest.version,
            previous_version: None,
            stage: PointerStage::Stable,
        })?;
        if fail_after == Some(SwapStage::ReclaimOld) {
            bail!("simulated power loss after ReclaimOld");
        }

        Ok(())
    }

    /// Selects the complete, compatible bundle version after boot and cleans up any leftover slot.
    pub fn boot_select(&self) -> Result<BootSelection> {
        let pointer = self.read_pointer()?;
        let active_ok = self
            .load_slot(pointer.active_version)
            .and_then(|p| {
                check_bundle_compat(&p.manifest, &p.data, &self.compat)?;
                Ok(())
            })
            .is_ok();

        if active_ok {
            let mut reclaimed_old = false;
            let mut recovered = pointer.stage != PointerStage::Stable;
            if let Some(prev) = pointer.previous_version
                && prev != pointer.active_version
            {
                if self.slot_exists(prev) {
                    self.remove_slot(prev);
                    reclaimed_old = true;
                }
                recovered = true;
            }
            if recovered || reclaimed_old {
                self.write_pointer(&ActivePointer {
                    active_version: pointer.active_version,
                    previous_version: None,
                    stage: PointerStage::Stable,
                })?;
            }
            return Ok(BootSelection {
                selected_version: pointer.active_version,
                recovered_from_power_loss: recovered,
                reclaimed_old,
            });
        }

        if let Some(prev) = pointer.previous_version {
            let prev_ok = self
                .load_slot(prev)
                .and_then(|p| {
                    check_bundle_compat(&p.manifest, &p.data, &self.compat)?;
                    Ok(())
                })
                .is_ok();
            if prev_ok {
                let mut reclaimed_old = false;
                if self.slot_exists(pointer.active_version) {
                    self.remove_slot(pointer.active_version);
                    reclaimed_old = true;
                }
                self.write_pointer(&ActivePointer {
                    active_version: prev,
                    previous_version: None,
                    stage: PointerStage::Stable,
                })?;
                return Ok(BootSelection {
                    selected_version: prev,
                    recovered_from_power_loss: true,
                    reclaimed_old,
                });
            }
        }

        bail!(
            "no valid bundle found on boot (active={}, previous={:?})",
            pointer.active_version,
            pointer.previous_version
        );
    }

    /// Reads the currently persisted pointer.
    pub fn read_pointer(&self) -> Result<ActivePointer> {
        let path = self.pointer_path();
        let text = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
    }

    /// Loads and returns a slot payload from disk without running compat checks.
    pub fn load_slot(&self, version: u32) -> Result<BundlePayload> {
        let manifest_path = self.manifest_path(version);
        let data_path = self.data_path(version);
        let manifest_text = fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read {}", manifest_path.display()))?;
        let manifest: BundleManifest = toml::from_str(&manifest_text)
            .with_context(|| format!("failed to parse {}", manifest_path.display()))?;
        let data = fs::read(&data_path)
            .with_context(|| format!("failed to read {}", data_path.display()))?;
        Ok(BundlePayload { manifest, data })
    }

    /// Checks whether either slot file exists for `version`.
    pub fn slot_exists(&self, version: u32) -> bool {
        self.manifest_path(version).exists() || self.data_path(version).exists()
    }

    fn write_slot(&self, payload: &BundlePayload) -> Result<()> {
        let version = payload.manifest.version;
        let data_path = self.data_path(version);
        let manifest_path = self.manifest_path(version);
        atomic_write(&data_path, &payload.data)?;
        let manifest_text =
            toml::to_string(&payload.manifest).context("failed to serialize bundle manifest")?;
        atomic_write(&manifest_path, manifest_text.as_bytes())
    }

    fn remove_slot(&self, version: u32) {
        let _ = fs::remove_file(self.manifest_path(version));
        let _ = fs::remove_file(self.data_path(version));
    }

    fn write_pointer(&self, pointer: &ActivePointer) -> Result<()> {
        let text = toml::to_string(pointer).context("failed to serialize active pointer")?;
        atomic_write(&self.pointer_path(), text.as_bytes())
    }

    fn pointer_path(&self) -> PathBuf {
        self.root.join(POINTER_FILE)
    }

    fn slots_dir(&self) -> PathBuf {
        self.root.join(SLOTS_DIR)
    }

    fn manifest_path(&self, version: u32) -> PathBuf {
        self.slots_dir().join(format!("v{version}.manifest.toml"))
    }

    fn data_path(&self, version: u32) -> PathBuf {
        self.slots_dir().join(format!("v{version}.bin"))
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("path has no parent: {}", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("invalid file name: {}", path.display()))?;
    let tmp_path = parent.join(format!(".{file_name}.tmp"));
    fs::write(&tmp_path, bytes)
        .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to rename {} to {}", tmp_path.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn compat() -> BootCompatContract {
        BootCompatContract {
            expected_abi: 1,
            max_bundle_bytes: 64 * 1024,
        }
    }

    #[test]
    fn power_loss_after_each_stage_selects_complete_old_or_new() {
        let stages = [
            (SwapStage::WriteCandidate, 1),
            (SwapStage::VerifyCandidate, 1),
            (SwapStage::CommitPointer, 2),
            (SwapStage::ReclaimOld, 2),
        ];

        for (stage, expected_version) in stages {
            let dir = tempdir().unwrap();
            let v1 = BundlePayload::new(1, 1, b"old-bundle-v1".to_vec());
            let v2 = BundlePayload::new(2, 1, b"new-bundle-v2".to_vec());
            let store = BundleStore::init(dir.path(), 8 * 1024, compat(), &v1).unwrap();

            let err = store.stage_and_swap(&v2, Some(stage)).unwrap_err();
            assert!(err.to_string().contains("simulated power loss"));

            let rebooted = BundleStore::open(dir.path(), 8 * 1024, compat());
            let boot = rebooted.boot_select().unwrap();
            assert_eq!(boot.selected_version, expected_version);

            // Repeated boot is idempotent and does not corrupt the selected version.
            let boot2 = rebooted.boot_select().unwrap();
            assert_eq!(boot2.selected_version, expected_version);
            assert!(!boot2.recovered_from_power_loss);
            assert!(!boot2.reclaimed_old);
        }
    }

    #[test]
    fn insufficient_space_preserves_old_bundle_and_reports_budget() {
        let dir = tempdir().unwrap();
        let v1 = BundlePayload::new(1, 1, vec![0xAA; 1024]);
        let v2 = BundlePayload::new(2, 1, vec![0xBB; 1024]);
        let capacity = 1024 + METADATA_OVERHEAD_BYTES + 128;
        let store = BundleStore::init(dir.path(), capacity, compat(), &v1).unwrap();

        let report = store.budget_report(v2.data.len()).unwrap();
        assert!(!report.fits);
        assert_eq!(report.active_bytes, 1024);
        assert_eq!(report.candidate_bytes, 1024);
        assert_eq!(report.extra_budget_bytes, 1024 + METADATA_OVERHEAD_BYTES);
        assert_eq!(report.peak_required_bytes, 2048 + METADATA_OVERHEAD_BYTES);

        let err = store.stage_and_swap(&v2, None).unwrap_err();
        assert!(err.to_string().contains("insufficient storage"));

        let boot = store.boot_select().unwrap();
        assert_eq!(boot.selected_version, 1);
    }

    #[test]
    fn incompatible_candidate_fails_and_keeps_old_bundle() {
        let dir = tempdir().unwrap();
        let v1 = BundlePayload::new(1, 1, b"stable-v1".to_vec());
        let bad_abi = BundlePayload::new(2, 99, b"bad-abi-v2".to_vec());
        let store = BundleStore::init(dir.path(), 8 * 1024, compat(), &v1).unwrap();

        let err = store.stage_and_swap(&bad_abi, None).unwrap_err();
        assert!(err.to_string().contains("ABI mismatch"));

        let boot = store.boot_select().unwrap();
        assert_eq!(boot.selected_version, 1);
    }

    #[test]
    fn corrupted_new_active_slot_falls_back_to_previous_slot() {
        let dir = tempdir().unwrap();
        let v1 = BundlePayload::new(1, 1, b"old-complete".to_vec());
        let v2 = BundlePayload::new(2, 1, b"new-complete".to_vec());
        let store = BundleStore::init(dir.path(), 8 * 1024, compat(), &v1).unwrap();

        // Simulate power loss after CommitPointer, then corrupt v2 on disk.
        let _ = store.stage_and_swap(&v2, Some(SwapStage::CommitPointer));
        fs::write(dir.path().join("slots/v2.bin"), b"corrupt!").unwrap();

        let boot = store.boot_select().unwrap();
        assert_eq!(boot.selected_version, 1);
        assert!(boot.recovered_from_power_loss);
        assert!(boot.reclaimed_old);
        assert!(!store.slot_exists(2));
    }
}
