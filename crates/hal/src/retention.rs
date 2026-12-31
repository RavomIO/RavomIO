//! `#![no_std]` retained-RAM UI context snapshot and boot-path validation.
//!
//! Inspired by Zephyr Retention: for short sleeps on boards with retained SRAM,
//! save a compact, versioned, CRC-protected snapshot of the UI view context
//! (`page_id`, `selected_index`, `scroll_y`, `resource_version`) instead of
//! erasing/writing Flash on every sleep transition.
//!
//! Safety invariants:
//! - Cold resets always return to the initial page and never restore retained state.
//! - Truncated buffers, bad magic, format/resource version mismatches, and CRC
//!   failures all fall back cleanly to the initial page.
//! - Snapshots contain only plain integer view state — no raw pointers and no
//!   unconfirmed/pending commands — so restoring never replays actions.

/// Magic bytes identifying a RavomIO retained UI context record (`"RVRC"`).
pub const RETENTION_MAGIC: [u8; 4] = *b"RVRC";

/// Wire-format version for [`UiContextSnapshot`].
pub const RETENTION_FORMAT_VERSION: u16 = 1;

/// Fixed serialized size (in bytes) of a retained UI context record.
pub const RETAINED_CONTEXT_BYTES: usize = 32;

const CRC_OFFSET: usize = 28;

/// Plain, pointer-free UI context saved across short sleeps in retained RAM.
///
/// Intentionally excludes raw pointers and unconfirmed/pending commands so
/// wake-up restoration cannot dereference stale addresses or replay actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct UiContextSnapshot {
    /// Logical page identifier (not a pointer or address).
    pub page_id: u16,
    /// Currently selected item index within the page.
    pub selected_index: u16,
    /// Vertical scroll offset in logical pixels.
    pub scroll_y: i32,
    /// Asset/schema version that produced this snapshot.
    pub resource_version: u32,
}

/// Reason for the current boot sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BootKind {
    /// Power-on, brownout, or full cold reset.
    ColdReset,
    /// Wake from a short sleep where retained SRAM may still be valid.
    WarmSleepWake,
}

/// Reason why retained UI context was rejected and the UI returned to the initial page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum RestoreFallback {
    /// Cold reset explicitly skips retained context restoration.
    ColdReset,
    /// Retained buffer is shorter than [`RETAINED_CONTEXT_BYTES`].
    Truncated,
    /// Magic header does not match [`RETENTION_MAGIC`].
    BadMagic,
    /// Wire-format version does not match [`RETENTION_FORMAT_VERSION`].
    FormatVersionMismatch,
    /// CRC-32 check failed (corrupted or uninitialized RAM).
    BadChecksum,
    /// Snapshot `resource_version` differs from the running firmware's version.
    ResourceVersionMismatch,
}

/// Outcome of attempting to restore a UI context on boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum RestoreOutcome {
    /// Valid snapshot restored after a warm sleep wake.
    Restored(UiContextSnapshot),
    /// Boot fell back to the initial page for the given reason.
    InitialPage(RestoreFallback),
}

/// Summary of which boot path was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BootPath {
    /// Warm wake restored the retained UI context.
    RestoredWarmWake,
    /// Started at the initial page.
    InitialPage(RestoreFallback),
}

/// Diagnostic metrics recorded for a retention-backed sleep/wake cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct RetentionMetrics {
    /// Number of bytes occupied by the retained record.
    pub retained_bytes: usize,
    /// Boot path taken on the most recent restore check.
    pub boot_path: BootPath,
    /// Number of Flash/NVS writes avoided by saving to retained RAM instead.
    pub flash_writes_saved: u32,
    /// Number of pending actions replayed on restore (always `0` by contract).
    pub pending_actions_replayed: u32,
}

/// Standard CRC-32 (IEEE 802.3, reflected polynomial `0xEDB8_8320`).
#[inline]
pub const fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    let mut i = 0;
    while i < bytes.len() {
        crc ^= bytes[i] as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        i += 1;
    }
    !crc
}

/// Encodes `ctx` into `out` as a fixed 32-byte little-endian record with CRC-32.
///
/// Returns `Ok(RETAINED_CONTEXT_BYTES)` on success, or `Err(RestoreFallback::Truncated)`
/// if `out.len() < RETAINED_CONTEXT_BYTES`.
pub fn encode_retained_context(
    ctx: &UiContextSnapshot,
    out: &mut [u8],
) -> Result<usize, RestoreFallback> {
    if out.len() < RETAINED_CONTEXT_BYTES {
        return Err(RestoreFallback::Truncated);
    }

    let slot = &mut out[..RETAINED_CONTEXT_BYTES];
    slot.fill(0);
    slot[0..4].copy_from_slice(&RETENTION_MAGIC);
    slot[4..6].copy_from_slice(&RETENTION_FORMAT_VERSION.to_le_bytes());
    // bytes 6..8 reserved flags = 0
    slot[8..12].copy_from_slice(&ctx.resource_version.to_le_bytes());
    slot[12..14].copy_from_slice(&ctx.page_id.to_le_bytes());
    slot[14..16].copy_from_slice(&ctx.selected_index.to_le_bytes());
    slot[16..20].copy_from_slice(&ctx.scroll_y.to_le_bytes());
    // bytes 20..28 reserved = 0
    let crc = crc32_ieee(&slot[..CRC_OFFSET]);
    slot[CRC_OFFSET..RETAINED_CONTEXT_BYTES].copy_from_slice(&crc.to_le_bytes());
    Ok(RETAINED_CONTEXT_BYTES)
}

/// Decodes and validates a retained UI context record from `bytes`.
///
/// Checks buffer length, magic header, format version, CRC-32 checksum, and
/// `expected_resource_version` before returning the snapshot.
pub fn decode_retained_context(
    bytes: &[u8],
    expected_resource_version: u32,
) -> Result<UiContextSnapshot, RestoreFallback> {
    if bytes.len() < RETAINED_CONTEXT_BYTES {
        return Err(RestoreFallback::Truncated);
    }
    let slot = &bytes[..RETAINED_CONTEXT_BYTES];

    if slot[0..4] != RETENTION_MAGIC {
        return Err(RestoreFallback::BadMagic);
    }

    let version = u16::from_le_bytes([slot[4], slot[5]]);
    if version != RETENTION_FORMAT_VERSION {
        return Err(RestoreFallback::FormatVersionMismatch);
    }

    let stored_crc = u32::from_le_bytes([slot[28], slot[29], slot[30], slot[31]]);
    let computed_crc = crc32_ieee(&slot[..CRC_OFFSET]);
    if stored_crc != computed_crc {
        return Err(RestoreFallback::BadChecksum);
    }

    let resource_version = u32::from_le_bytes([slot[8], slot[9], slot[10], slot[11]]);
    if resource_version != expected_resource_version {
        return Err(RestoreFallback::ResourceVersionMismatch);
    }

    let page_id = u16::from_le_bytes([slot[12], slot[13]]);
    let selected_index = u16::from_le_bytes([slot[14], slot[15]]);
    let scroll_y = i32::from_le_bytes([slot[16], slot[17], slot[18], slot[19]]);

    Ok(UiContextSnapshot {
        page_id,
        selected_index,
        scroll_y,
        resource_version,
    })
}

/// Evaluates whether the retained buffer should be restored for `boot_kind`
/// and returns both the restore outcome and boot metrics.
pub fn restore_on_boot(
    boot_kind: BootKind,
    bytes: &[u8],
    expected_resource_version: u32,
) -> (RestoreOutcome, RetentionMetrics) {
    let outcome = match boot_kind {
        BootKind::ColdReset => RestoreOutcome::InitialPage(RestoreFallback::ColdReset),
        BootKind::WarmSleepWake => match decode_retained_context(bytes, expected_resource_version) {
            Ok(ctx) => RestoreOutcome::Restored(ctx),
            Err(reason) => RestoreOutcome::InitialPage(reason),
        },
    };

    let boot_path = match outcome {
        RestoreOutcome::Restored(_) => BootPath::RestoredWarmWake,
        RestoreOutcome::InitialPage(reason) => BootPath::InitialPage(reason),
    };

    let metrics = RetentionMetrics {
        retained_bytes: RETAINED_CONTEXT_BYTES,
        boot_path,
        flash_writes_saved: 0,
        pending_actions_replayed: 0,
    };

    (outcome, metrics)
}

/// Helper that tracks Flash writes avoided across short-sleep cycles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct RetentionTracker {
    metrics: RetentionMetrics,
}

impl RetentionTracker {
    /// Creates a new tracker with zero saved writes and an initial cold-reset boot path.
    #[inline]
    pub const fn new() -> Self {
        Self {
            metrics: RetentionMetrics {
                retained_bytes: RETAINED_CONTEXT_BYTES,
                boot_path: BootPath::InitialPage(RestoreFallback::ColdReset),
                flash_writes_saved: 0,
                pending_actions_replayed: 0,
            },
        }
    }

    /// Saves `ctx` into retained RAM (`out`) and increments `flash_writes_saved` on success.
    pub fn save_before_sleep(
        &mut self,
        ctx: &UiContextSnapshot,
        out: &mut [u8],
    ) -> Result<usize, RestoreFallback> {
        let written = encode_retained_context(ctx, out)?;
        self.metrics.flash_writes_saved = self.metrics.flash_writes_saved.saturating_add(1);
        Ok(written)
    }

    /// Restores UI context on boot and records the resulting `boot_path`.
    pub fn restore(
        &mut self,
        boot_kind: BootKind,
        bytes: &[u8],
        expected_resource_version: u32,
    ) -> RestoreOutcome {
        let (outcome, metrics) = restore_on_boot(boot_kind, bytes, expected_resource_version);
        self.metrics.boot_path = metrics.boot_path;
        self.metrics.pending_actions_replayed = 0;
        outcome
    }

    /// Clears the retained buffer so stale context cannot be restored on a future wake.
    #[inline]
    pub fn invalidate(&self, out: &mut [u8]) {
        out.fill(0);
    }

    /// Returns a snapshot of the recorded retention metrics.
    #[inline]
    pub const fn metrics(&self) -> RetentionMetrics {
        self.metrics
    }
}

impl Default for RetentionTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_warm_wake_restores_and_tracks_metrics() {
        let ctx = UiContextSnapshot {
            page_id: 3,
            selected_index: 5,
            scroll_y: -120,
            resource_version: 42,
        };
        let mut buf = [0u8; RETAINED_CONTEXT_BYTES];
        let mut tracker = RetentionTracker::new();

        let written = tracker.save_before_sleep(&ctx, &mut buf).unwrap();
        assert_eq!(written, RETAINED_CONTEXT_BYTES);

        let outcome = tracker.restore(BootKind::WarmSleepWake, &buf, 42);
        assert_eq!(outcome, RestoreOutcome::Restored(ctx));

        let m = tracker.metrics();
        assert_eq!(m.retained_bytes, RETAINED_CONTEXT_BYTES);
        assert_eq!(m.boot_path, BootPath::RestoredWarmWake);
        assert_eq!(m.flash_writes_saved, 1);
        assert_eq!(m.pending_actions_replayed, 0);
    }

    #[test]
    fn truncated_buffer_falls_back_to_initial_page() {
        let ctx = UiContextSnapshot {
            page_id: 2,
            selected_index: 1,
            scroll_y: 40,
            resource_version: 7,
        };
        let mut buf = [0u8; RETAINED_CONTEXT_BYTES];
        encode_retained_context(&ctx, &mut buf).unwrap();

        let (outcome, metrics) = restore_on_boot(BootKind::WarmSleepWake, &buf[..16], 7);
        assert_eq!(
            outcome,
            RestoreOutcome::InitialPage(RestoreFallback::Truncated)
        );
        assert_eq!(
            metrics.boot_path,
            BootPath::InitialPage(RestoreFallback::Truncated)
        );
        assert_eq!(metrics.pending_actions_replayed, 0);
    }

    #[test]
    fn cold_reset_ignores_valid_retained_buffer() {
        let ctx = UiContextSnapshot {
            page_id: 4,
            selected_index: 2,
            scroll_y: 80,
            resource_version: 1,
        };
        let mut buf = [0u8; RETAINED_CONTEXT_BYTES];
        encode_retained_context(&ctx, &mut buf).unwrap();

        let (outcome, metrics) = restore_on_boot(BootKind::ColdReset, &buf, 1);
        assert_eq!(
            outcome,
            RestoreOutcome::InitialPage(RestoreFallback::ColdReset)
        );
        assert_eq!(
            metrics.boot_path,
            BootPath::InitialPage(RestoreFallback::ColdReset)
        );
        assert_eq!(metrics.pending_actions_replayed, 0);
    }

    #[test]
    fn resource_version_change_falls_back_to_initial_page() {
        let ctx = UiContextSnapshot {
            page_id: 1,
            selected_index: 0,
            scroll_y: 0,
            resource_version: 10,
        };
        let mut buf = [0u8; RETAINED_CONTEXT_BYTES];
        encode_retained_context(&ctx, &mut buf).unwrap();

        let (outcome, metrics) = restore_on_boot(BootKind::WarmSleepWake, &buf, 11);
        assert_eq!(
            outcome,
            RestoreOutcome::InitialPage(RestoreFallback::ResourceVersionMismatch)
        );
        assert_eq!(
            metrics.boot_path,
            BootPath::InitialPage(RestoreFallback::ResourceVersionMismatch)
        );
    }

    #[test]
    fn corrupted_byte_triggers_checksum_fallback() {
        let ctx = UiContextSnapshot {
            page_id: 2,
            selected_index: 3,
            scroll_y: 16,
            resource_version: 5,
        };
        let mut buf = [0u8; RETAINED_CONTEXT_BYTES];
        encode_retained_context(&ctx, &mut buf).unwrap();
        buf[12] ^= 0x01;

        assert_eq!(
            decode_retained_context(&buf, 5),
            Err(RestoreFallback::BadChecksum)
        );
    }

    #[test]
    fn invalidate_clears_buffer_and_multiple_sleeps_accumulate_saved_writes() {
        let ctx = UiContextSnapshot {
            page_id: 5,
            selected_index: 9,
            scroll_y: 256,
            resource_version: 3,
        };
        let mut buf = [0u8; RETAINED_CONTEXT_BYTES];
        let mut tracker = RetentionTracker::new();

        tracker.save_before_sleep(&ctx, &mut buf).unwrap();
        tracker.save_before_sleep(&ctx, &mut buf).unwrap();
        assert_eq!(tracker.metrics().flash_writes_saved, 2);

        tracker.invalidate(&mut buf);
        assert_eq!(
            tracker.restore(BootKind::WarmSleepWake, &buf, 3),
            RestoreOutcome::InitialPage(RestoreFallback::BadMagic)
        );
        assert_eq!(tracker.metrics().pending_actions_replayed, 0);
    }
}
