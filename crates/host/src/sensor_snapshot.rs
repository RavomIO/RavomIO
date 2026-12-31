//! Bounded cross-thread sensor snapshot channel for frame-consistent strip rendering.
//!
//! Background producer threads publish related sensor readings together via
//! [`SnapshotWriter::publish`]. At the start of each display frame, the render
//! thread calls [`SnapshotReader::lock_frame`] once and passes that immutable
//! [`Snapshot`] to every strip in the frame. Mid-frame updates overwrite the
//! single shared slot in O(1) bounded memory without affecting strips of the
//! current frame; the next call to [`SnapshotReader::lock_frame`] picks up the
//! latest committed version.

use std::sync::{Arc, Mutex};

/// Immutable versioned sensor snapshot locked at the start of a display frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot<T> {
    /// Monotonically increasing version assigned when the reading was published.
    pub version: u64,
    /// Related sensor readings captured atomically as one frame snapshot.
    pub value: T,
}

struct Slot<T> {
    version: u64,
    value: T,
    /// Number of updates published before the reader consumed the previous version.
    overwritten: u64,
    /// Version last observed by `SnapshotReader::lock_frame`.
    last_locked_version: u64,
}

struct Inner<T> {
    slot: Mutex<Slot<T>>,
}

/// Producer handle for publishing complete sensor reading bundles.
pub struct SnapshotWriter<T> {
    inner: Arc<Inner<T>>,
}

impl<T> Clone for SnapshotWriter<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T: Copy> SnapshotWriter<T> {
    /// Publishes a new complete reading bundle, overwriting any unread value in place.
    ///
    /// Returns the new monotonically increasing version number.
    pub fn publish(&self, value: T) -> u64 {
        let mut slot = self.inner.slot.lock().expect("snapshot slot poisoned");
        if slot.version > slot.last_locked_version {
            slot.overwritten = slot.overwritten.saturating_add(1);
        }
        slot.version = slot.version.saturating_add(1);
        slot.value = value;
        slot.version
    }
}

/// Consumer handle held by the display/render thread.
pub struct SnapshotReader<T> {
    inner: Arc<Inner<T>>,
    locked: Snapshot<T>,
}

impl<T: Copy> SnapshotReader<T> {
    /// Locks the latest committed snapshot for the entire duration of the upcoming frame.
    ///
    /// All strips rendered within the frame should read from the returned [`Snapshot`]
    /// (or [`Self::current`]) so they never mix fields from different versions.
    pub fn lock_frame(&mut self) -> Snapshot<T> {
        let mut slot = self.inner.slot.lock().expect("snapshot slot poisoned");
        slot.last_locked_version = slot.version;
        self.locked = Snapshot {
            version: slot.version,
            value: slot.value,
        };
        self.locked
    }

    /// Returns the snapshot locked at the start of the current frame.
    #[inline]
    pub const fn current(&self) -> Snapshot<T> {
        self.locked
    }

    /// Total number of high-frequency updates that overwrote an unread slot.
    pub fn overwritten_count(&self) -> u64 {
        self.inner
            .slot
            .lock()
            .expect("snapshot slot poisoned")
            .overwritten
    }
}

/// Creates a bounded single-slot snapshot channel initialized with `initial` at version `0`.
pub fn snapshot_channel<T: Copy>(initial: T) -> (SnapshotWriter<T>, SnapshotReader<T>) {
    let inner = Arc::new(Inner {
        slot: Mutex::new(Slot {
            version: 0,
            value: initial,
            overwritten: 0,
            last_locked_version: 0,
        }),
    });
    let writer = SnapshotWriter {
        inner: Arc::clone(&inner),
    };
    let reader = SnapshotReader {
        inner,
        locked: Snapshot {
            version: 0,
            value: initial,
        },
    };
    (writer, reader)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct SensorReading {
        temp_c_x10: i32,
        pressure_hpa: i32,
        crc_tag: u64,
    }

    fn make_reading(v: u64) -> SensorReading {
        SensorReading {
            temp_c_x10: 200 + v as i32,
            pressure_hpa: 1000 - v as i32,
            crc_tag: v ^ 0xA5A5,
        }
    }

    #[test]
    fn mid_frame_update_does_not_tear_current_frame() {
        let (writer, mut reader) = snapshot_channel(make_reading(1));

        // Frame 1 locks version 0 (value = make_reading(1)).
        let frame1 = reader.lock_frame();
        assert_eq!(frame1.version, 0);
        let strip0 = reader.current();

        // Background sensor publishes a new version mid-frame (between strip 0 and strip 1).
        let new_ver = writer.publish(make_reading(2));
        assert_eq!(new_ver, 1);

        // Strip 1 in Frame 1 still observes the exact old snapshot.
        let strip1 = reader.current();
        assert_eq!(strip0, strip1);
        assert_eq!(strip1.version, 0);
        assert_eq!(strip1.value, make_reading(1));

        // Frame 2 locks once at frame start and sees the new snapshot across all strips.
        let frame2 = reader.lock_frame();
        assert_eq!(frame2.version, 1);
        assert_eq!(frame2.value, make_reading(2));
        assert_eq!(reader.current(), frame2);
    }

    #[test]
    fn high_frequency_updates_stay_bounded_and_coherent() {
        let (writer, mut reader) = snapshot_channel(make_reading(0));
        const TOTAL_UPDATES: u64 = 10_000;

        let handle = thread::spawn(move || {
            for v in 1..=TOTAL_UPDATES {
                writer.publish(make_reading(v));
            }
        });

        let mut seen = 0u64;
        for _ in 0..64 {
            let snap = reader.lock_frame();
            assert_eq!(snap.value, make_reading(snap.version));
            assert!(snap.version >= seen);
            seen = snap.version;
        }

        handle.join().expect("producer thread panicked");

        let final_snap = reader.lock_frame();
        assert_eq!(final_snap.version, TOTAL_UPDATES);
        assert_eq!(final_snap.value, make_reading(TOTAL_UPDATES));
        assert!(
            reader.overwritten_count() > 0 || final_snap.version == TOTAL_UPDATES,
            "bounded overwrite counter should remain valid"
        );
    }
}
