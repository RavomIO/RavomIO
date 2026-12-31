//! Multi-axis input synchronization assembler (`no_std`, zero heap allocation).
//!
//! Stages per-device, per-contact axis updates (`X`, `Y`, `Pressure`, `Contact`) and commits
//! a single consistent [`PointerSample`] only when [`InputAxisEvent::Sync`] arrives. Single-key
//! events ([`InputAxisEvent::Key`]) bypass staging and emit immediately.

/// Raw axis, contact, sync, or key event reported by a board input driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum InputAxisEvent {
    /// Horizontal pointer coordinate.
    X(i32),
    /// Vertical pointer coordinate.
    Y(i32),
    /// Touch pressure reading (defaults to `0` if omitted before [`Self::Sync`]).
    Pressure(u16),
    /// Contact state (`true` = down/touching, `false` = up/released).
    Contact(bool),
    /// Synchronization boundary committing staged updates for the `(device_id, contact_id)`.
    Sync,
    /// Single-key event emitted immediately without waiting for a touch sync frame.
    Key { code: u16, pressed: bool },
}

/// Complete, consistent pointer sample committed at a [`InputAxisEvent::Sync`] boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PointerSample {
    pub device_id: u8,
    pub contact_id: u8,
    pub x: i32,
    pub y: i32,
    pub pressure: u16,
    pub contact: bool,
    pub timestamp_ms: u64,
}

/// Synchronized output emitted by [`InputSyncAssembler::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SyncOutput {
    /// Complete multi-axis pointer sample committed at a sync boundary.
    Pointer(PointerSample),
    /// Immediate single-key event that did not wait for any sync frame.
    Key {
        device_id: u8,
        code: u16,
        pressed: bool,
        timestamp_ms: u64,
    },
}

#[derive(Debug, Clone, Copy)]
struct PendingSlot {
    active: bool,
    device_id: u8,
    contact_id: u8,
    x: Option<i32>,
    y: Option<i32>,
    pressure: Option<u16>,
    contact: Option<bool>,
    last_update_ms: u64,
}

impl PendingSlot {
    const fn empty() -> Self {
        Self {
            active: false,
            device_id: 0,
            contact_id: 0,
            x: None,
            y: None,
            pressure: None,
            contact: None,
            last_update_ms: 0,
        }
    }

    fn clear(&mut self) {
        *self = Self::empty();
    }
}

/// Fixed-capacity assembler that buffers per-device, per-contact axis updates until `Sync`.
pub struct InputSyncAssembler<const MAX_SLOTS: usize = 8> {
    slots: [PendingSlot; MAX_SLOTS],
    timeout_ms: u64,
}

impl<const MAX_SLOTS: usize> InputSyncAssembler<MAX_SLOTS> {
    /// Creates an assembler whose incomplete half-frames expire after `timeout_ms`.
    pub const fn new(timeout_ms: u64) -> Self {
        Self {
            slots: [PendingSlot::empty(); MAX_SLOTS],
            timeout_ms,
        }
    }

    /// Returns the number of currently active (unsynchronized) half-frame slots.
    pub fn pending_count(&self) -> usize {
        self.slots.iter().filter(|slot| slot.active).count()
    }

    /// Clears all incomplete half-frames that have been idle for at least `timeout_ms`.
    /// Returns the number of cleared slots.
    pub fn expire_stale(&mut self, now_ms: u64) -> usize {
        let mut cleared = 0;
        for slot in &mut self.slots {
            if slot.active && now_ms.saturating_sub(slot.last_update_ms) >= self.timeout_ms {
                slot.clear();
                cleared += 1;
            }
        }
        cleared
    }

    /// Clears all incomplete half-frames belonging to `device_id` (e.g. on disconnect).
    /// Returns the number of cleared slots.
    pub fn disconnect_device(&mut self, device_id: u8) -> usize {
        let mut cleared = 0;
        for slot in &mut self.slots {
            if slot.active && slot.device_id == device_id {
                slot.clear();
                cleared += 1;
            }
        }
        cleared
    }

    /// Ingests an input event for `(device_id, contact_id)` at `now_ms`.
    ///
    /// - [`InputAxisEvent::Key`] bypasses staging and returns immediately.
    /// - Axis/contact updates stage into the slot for `(device_id, contact_id)` and return `None`.
    /// - [`InputAxisEvent::Sync`] clears the slot and returns `Some(SyncOutput::Pointer(_))` only
    ///   when `x`, `y`, and `contact` are all present (with `pressure` defaulting to `0`).
    pub fn push(
        &mut self,
        device_id: u8,
        contact_id: u8,
        event: InputAxisEvent,
        now_ms: u64,
    ) -> Option<SyncOutput> {
        if let InputAxisEvent::Key { code, pressed } = event {
            return Some(SyncOutput::Key {
                device_id,
                code,
                pressed,
                timestamp_ms: now_ms,
            });
        }

        self.expire_stale(now_ms);

        let idx = self.find_slot(device_id, contact_id);
        match event {
            InputAxisEvent::Sync => {
                let idx = idx?;
                let slot = self.slots[idx];
                self.slots[idx].clear();
                match (slot.x, slot.y, slot.contact) {
                    (Some(x), Some(y), Some(contact)) => {
                        Some(SyncOutput::Pointer(PointerSample {
                            device_id: slot.device_id,
                            contact_id: slot.contact_id,
                            x,
                            y,
                            pressure: slot.pressure.unwrap_or(0),
                            contact,
                            timestamp_ms: now_ms,
                        }))
                    }
                    _ => None,
                }
            }
            axis => {
                let idx = match idx {
                    Some(i) => i,
                    None => self.alloc_slot(device_id, contact_id, now_ms)?,
                };
                let slot = &mut self.slots[idx];
                slot.last_update_ms = now_ms;
                match axis {
                    InputAxisEvent::X(x) => slot.x = Some(x),
                    InputAxisEvent::Y(y) => slot.y = Some(y),
                    InputAxisEvent::Pressure(p) => slot.pressure = Some(p),
                    InputAxisEvent::Contact(c) => slot.contact = Some(c),
                    InputAxisEvent::Sync | InputAxisEvent::Key { .. } => unreachable!(),
                }
                None
            }
        }
    }

    fn find_slot(&self, device_id: u8, contact_id: u8) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.active && slot.device_id == device_id && slot.contact_id == contact_id)
    }

    fn alloc_slot(&mut self, device_id: u8, contact_id: u8, now_ms: u64) -> Option<usize> {
        let idx = self.slots.iter().position(|slot| !slot.active)?;
        self.slots[idx] = PendingSlot {
            active: true,
            device_id,
            contact_id,
            x: None,
            y: None,
            pressure: None,
            contact: None,
            last_update_ms: now_ms,
        };
        Some(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reordered_axes_commit_identical_sample_at_sync() {
        let mut asm = InputSyncAssembler::<4>::new(50);

        // Order 1: X, Y, Pressure, Contact, Sync
        assert_eq!(asm.push(1, 0, InputAxisEvent::X(120), 10), None);
        assert_eq!(asm.push(1, 0, InputAxisEvent::Y(240), 11), None);
        assert_eq!(asm.push(1, 0, InputAxisEvent::Pressure(512), 12), None);
        assert_eq!(asm.push(1, 0, InputAxisEvent::Contact(true), 13), None);
        let first = asm.push(1, 0, InputAxisEvent::Sync, 14);

        // Order 2: Contact, Pressure, Y, X, Sync
        assert_eq!(asm.push(1, 0, InputAxisEvent::Contact(true), 20), None);
        assert_eq!(asm.push(1, 0, InputAxisEvent::Pressure(512), 21), None);
        assert_eq!(asm.push(1, 0, InputAxisEvent::Y(240), 22), None);
        assert_eq!(asm.push(1, 0, InputAxisEvent::X(120), 23), None);
        let second = asm.push(1, 0, InputAxisEvent::Sync, 24);

        assert_eq!(
            first,
            Some(SyncOutput::Pointer(PointerSample {
                device_id: 1,
                contact_id: 0,
                x: 120,
                y: 240,
                pressure: 512,
                contact: true,
                timestamp_ms: 14,
            }))
        );
        assert_eq!(
            second,
            Some(SyncOutput::Pointer(PointerSample {
                device_id: 1,
                contact_id: 0,
                x: 120,
                y: 240,
                pressure: 512,
                contact: true,
                timestamp_ms: 24,
            }))
        );
        assert_eq!(asm.pending_count(), 0);
    }

    #[test]
    fn key_events_bypass_touch_frame_staging() {
        let mut asm = InputSyncAssembler::<4>::new(50);

        assert_eq!(asm.push(2, 0, InputAxisEvent::X(10), 1), None);
        assert_eq!(asm.pending_count(), 1);

        let key = asm.push(
            9,
            0,
            InputAxisEvent::Key {
                code: 0x01,
                pressed: true,
            },
            2,
        );
        assert_eq!(
            key,
            Some(SyncOutput::Key {
                device_id: 9,
                code: 0x01,
                pressed: true,
                timestamp_ms: 2,
            })
        );
        // Touch half-frame remains intact.
        assert_eq!(asm.pending_count(), 1);
    }

    #[test]
    fn timeout_and_disconnect_clear_half_frames_without_cross_talk() {
        let mut asm = InputSyncAssembler::<4>::new(50);

        // Device 1 contact 0 and Device 2 contact 0 interleave updates.
        assert_eq!(asm.push(1, 0, InputAxisEvent::X(10), 100), None);
        assert_eq!(asm.push(2, 0, InputAxisEvent::X(200), 105), None);
        assert_eq!(asm.push(1, 0, InputAxisEvent::Y(20), 110), None);
        assert_eq!(asm.push(2, 0, InputAxisEvent::Y(300), 115), None);
        assert_eq!(asm.push(1, 0, InputAxisEvent::Contact(true), 120), None);
        assert_eq!(asm.push(2, 0, InputAxisEvent::Contact(true), 125), None);

        // Disconnect device 1: only device 1 slot is cleared.
        assert_eq!(asm.disconnect_device(1), 1);
        assert_eq!(asm.pending_count(), 1);
        assert_eq!(asm.push(1, 0, InputAxisEvent::Sync, 130), None);

        // Device 2 completes cleanly with its own coordinates.
        assert_eq!(
            asm.push(2, 0, InputAxisEvent::Sync, 135),
            Some(SyncOutput::Pointer(PointerSample {
                device_id: 2,
                contact_id: 0,
                x: 200,
                y: 300,
                pressure: 0,
                contact: true,
                timestamp_ms: 135,
            }))
        );

        // Half-frame expires after timeout_ms.
        assert_eq!(asm.push(3, 1, InputAxisEvent::X(77), 200), None);
        assert_eq!(asm.expire_stale(249), 0);
        assert_eq!(asm.expire_stale(250), 1);
        assert_eq!(asm.pending_count(), 0);
    }

    #[test]
    fn incomplete_sync_discards_half_frame() {
        let mut asm = InputSyncAssembler::<4>::new(50);

        assert_eq!(asm.push(1, 0, InputAxisEvent::X(42), 10), None);
        assert_eq!(asm.push(1, 0, InputAxisEvent::Sync, 12), None);
        assert_eq!(asm.pending_count(), 0);
    }
}
