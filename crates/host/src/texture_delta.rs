//! External texture delta lifecycle for optional host compositing backends.
//!
//! Enforces a strict three-phase frame order inspired by `egui::FullOutput`:
//! 1. **Upload** (`delta.set`): apply texture creations/replacements before drawing.
//! 2. **Draw** (`draw_ids`): sample active textures and pin their generation handles for the frame.
//! 3. **Release** (`delta.free`): retire unreferenced textures immediately after drawing, or keep
//!    retired generations alive until every in-flight frame referencing them completes.

use std::collections::BTreeMap;

/// Logical identifier for an external host texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextureId(pub u64);

/// Monotonically increasing generation assigned to each texture upload or replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextureGeneration(pub u64);

/// Versioned handle uniquely identifying one uploaded revision of a [`TextureId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextureHandle {
    pub id: TextureId,
    pub generation: TextureGeneration,
}

/// CPU-side image payload uploaded during the upload phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextureImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl TextureImage {
    /// Creates a new image payload with dimensions and raw pixel bytes.
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pixels,
        }
    }
}

/// Per-frame texture updates consumed in upload -> draw -> release order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextureDelta {
    /// Textures created or replaced before the frame is drawn.
    pub set: Vec<(TextureId, TextureImage)>,
    /// Textures scheduled for release after the frame is drawn.
    pub free: Vec<TextureId>,
}

impl TextureDelta {
    /// Returns an empty delta with no uploads or releases.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when there are no pending uploads or releases.
    pub fn is_empty(&self) -> bool {
        self.set.is_empty() && self.free.is_empty()
    }
}

/// Errors returned when a frame references an unavailable texture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextureError {
    /// A draw call requested a [`TextureId`] that has no active uploaded revision.
    MissingTexture(TextureId),
    /// A frame id was submitted while already tracked as in flight.
    DuplicateInFlightFrame(u64),
}

/// Trace event recorded for deterministic replay of the three lifecycle phases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhaseEvent {
    Upload {
        frame: u64,
        handle: TextureHandle,
        width: u32,
        height: u32,
    },
    Draw {
        frame: u64,
        handles: Vec<TextureHandle>,
    },
    DeferredRelease {
        frame: u64,
        handle: TextureHandle,
    },
    Release {
        frame: u64,
        handle: TextureHandle,
    },
    SkipSubmit {
        frame: u64,
    },
}

/// Snapshot of current texture residency and in-flight frame counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureStats {
    /// Number of currently active (bound) logical textures.
    pub active_textures: usize,
    /// Number of retired texture generations still kept alive for in-flight frames.
    pub retired_textures: usize,
    /// Total live allocations (`active_textures + retired_textures`).
    pub live_textures: usize,
    /// Number of submitted frames awaiting completion.
    pub in_flight_frames: usize,
}

#[derive(Debug, Clone)]
struct TextureEntry {
    handle: TextureHandle,
    image: TextureImage,
    ref_count: usize,
}

/// Tracks active and retired external texture generations across upload, draw, and release phases.
#[derive(Debug, Default)]
pub struct TextureCompositor {
    next_generation: u64,
    active: BTreeMap<TextureId, TextureEntry>,
    retired: BTreeMap<TextureHandle, TextureEntry>,
    in_flight: BTreeMap<u64, Vec<TextureHandle>>,
    trace: Vec<PhaseEvent>,
}

impl TextureCompositor {
    /// Creates an empty compositor with no active textures.
    pub fn new() -> Self {
        Self::default()
    }

    /// Executes the three-phase lifecycle for a frame: upload -> draw -> release.
    ///
    /// When `defer_complete` is `false`, the frame completes immediately before returning so any
    /// unreferenced freed or replaced generations are released synchronously. When `true`, all
    /// referenced handles remain valid until [`complete_frame`](Self::complete_frame) is called.
    pub fn submit_frame(
        &mut self,
        frame: u64,
        delta: TextureDelta,
        draw_ids: &[TextureId],
        defer_complete: bool,
    ) -> Result<Vec<TextureHandle>, TextureError> {
        if self.in_flight.contains_key(&frame) {
            return Err(TextureError::DuplicateInFlightFrame(frame));
        }

        // Phase 1: apply uploads/replacements before draw.
        for (id, image) in delta.set {
            self.apply_upload(frame, id, image);
        }

        // Phase 2: resolve and pin textures sampled by this frame.
        let mut drawn_handles = Vec::with_capacity(draw_ids.len());
        for &id in draw_ids {
            let entry = self
                .active
                .get_mut(&id)
                .ok_or(TextureError::MissingTexture(id))?;
            entry.ref_count += 1;
            drawn_handles.push(entry.handle);
        }
        self.trace.push(PhaseEvent::Draw {
            frame,
            handles: drawn_handles.clone(),
        });
        self.in_flight.insert(frame, drawn_handles.clone());

        // Phase 3: apply frees after draw (deferring if still pinned by any in-flight frame).
        for id in delta.free {
            self.retire_active(frame, id);
        }

        if !defer_complete {
            self.complete_frame(frame);
        }

        Ok(drawn_handles)
    }

    /// Records a skipped submission without emitting a draw phase.
    ///
    /// Pending uploads are still applied and pending frees are retired so subsequent frames stay
    /// consistent and unreferenced resources return to baseline.
    pub fn skip_frame(&mut self, frame: u64, delta: TextureDelta) {
        self.trace.push(PhaseEvent::SkipSubmit { frame });
        for (id, image) in delta.set {
            self.apply_upload(frame, id, image);
        }
        for id in delta.free {
            self.retire_active(frame, id);
        }
    }

    /// Marks an in-flight frame as completed and releases any retired generations whose reference
    /// count drops to zero.
    ///
    /// Returns `true` if the frame was tracked as in flight.
    pub fn complete_frame(&mut self, frame: u64) -> bool {
        let Some(handles) = self.in_flight.remove(&frame) else {
            return false;
        };

        for handle in handles {
            if let Some(entry) = self.active.get_mut(&handle.id)
                && entry.handle == handle
            {
                entry.ref_count = entry.ref_count.saturating_sub(1);
                continue;
            }
            let mut should_release = false;
            if let Some(entry) = self.retired.get_mut(&handle) {
                entry.ref_count = entry.ref_count.saturating_sub(1);
                if entry.ref_count == 0 {
                    should_release = true;
                }
            }
            if should_release {
                self.retired.remove(&handle);
                self.trace.push(PhaseEvent::Release { frame, handle });
            }
        }
        true
    }

    /// Returns `true` if `handle` is still resident (either active or retired for an in-flight frame).
    pub fn is_valid(&self, handle: TextureHandle) -> bool {
        self.active
            .get(&handle.id)
            .is_some_and(|e| e.handle == handle)
            || self.retired.contains_key(&handle)
    }

    /// Returns the image payload for a still-valid handle, if present.
    pub fn image(&self, handle: TextureHandle) -> Option<&TextureImage> {
        if let Some(entry) = self.active.get(&handle.id)
            && entry.handle == handle
        {
            return Some(&entry.image);
        }
        self.retired.get(&handle).map(|e| &e.image)
    }

    /// Returns the current residency and in-flight frame counters.
    pub fn stats(&self) -> TextureStats {
        let active_textures = self.active.len();
        let retired_textures = self.retired.len();
        TextureStats {
            active_textures,
            retired_textures,
            live_textures: active_textures + retired_textures,
            in_flight_frames: self.in_flight.len(),
        }
    }

    /// Returns the recorded lifecycle phase trace for replay and assertions.
    pub fn trace(&self) -> &[PhaseEvent] {
        &self.trace
    }

    /// Clears the recorded lifecycle phase trace.
    pub fn clear_trace(&mut self) {
        self.trace.clear();
    }

    fn apply_upload(&mut self, frame: u64, id: TextureId, image: TextureImage) {
        self.next_generation += 1;
        let handle = TextureHandle {
            id,
            generation: TextureGeneration(self.next_generation),
        };
        let width = image.width;
        let height = image.height;
        let entry = TextureEntry {
            handle,
            image,
            ref_count: 0,
        };
        if let Some(old) = self.active.insert(id, entry) {
            self.finish_retire(frame, old);
        }
        self.trace.push(PhaseEvent::Upload {
            frame,
            handle,
            width,
            height,
        });
    }

    fn retire_active(&mut self, frame: u64, id: TextureId) {
        if let Some(entry) = self.active.remove(&id) {
            self.finish_retire(frame, entry);
        }
    }

    fn finish_retire(&mut self, frame: u64, entry: TextureEntry) {
        let handle = entry.handle;
        if entry.ref_count > 0 {
            self.retired.insert(handle, entry);
            self.trace
                .push(PhaseEvent::DeferredRelease { frame, handle });
        } else {
            self.trace.push(PhaseEvent::Release { frame, handle });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_image(byte: u8) -> TextureImage {
        TextureImage::new(2, 2, vec![byte; 16])
    }

    #[test]
    fn same_frame_create_draw_free_orders_phases_and_returns_to_baseline() {
        let mut comp = TextureCompositor::new();
        let id = TextureId(7);
        let delta = TextureDelta {
            set: vec![(id, solid_image(0xAA))],
            free: vec![id],
        };

        let handles = comp.submit_frame(1, delta, &[id], false).unwrap();
        assert_eq!(handles.len(), 1);
        let handle = handles[0];
        assert!(!comp.is_valid(handle));
        assert_eq!(
            comp.stats(),
            TextureStats {
                active_textures: 0,
                retired_textures: 0,
                live_textures: 0,
                in_flight_frames: 0,
            }
        );

        let trace = comp.trace();
        assert_eq!(trace.len(), 4);
        assert!(matches!(
            trace[0],
            PhaseEvent::Upload { frame: 1, handle: h, .. } if h == handle
        ));
        assert!(matches!(
            &trace[1],
            PhaseEvent::Draw { frame: 1, handles } if handles == &[handle]
        ));
        assert!(matches!(
            trace[2],
            PhaseEvent::DeferredRelease { frame: 1, handle: h } if h == handle
        ));
        assert!(matches!(
            trace[3],
            PhaseEvent::Release { frame: 1, handle: h } if h == handle
        ));
    }

    #[test]
    fn cross_frame_replace_keeps_old_texture_valid_until_delayed_complete() {
        let mut comp = TextureCompositor::new();
        let id = TextureId(1);

        let frame1_handles = comp
            .submit_frame(
                1,
                TextureDelta {
                    set: vec![(id, solid_image(0x11))],
                    free: vec![],
                },
                &[id],
                true,
            )
            .unwrap();
        let h1 = frame1_handles[0];

        let frame2_handles = comp
            .submit_frame(
                2,
                TextureDelta {
                    set: vec![(id, solid_image(0x22))],
                    free: vec![],
                },
                &[id],
                true,
            )
            .unwrap();
        let h2 = frame2_handles[0];
        assert_ne!(h1.generation, h2.generation);

        // Delayed completion: both old and new revisions must remain valid.
        assert!(comp.is_valid(h1));
        assert!(comp.is_valid(h2));
        assert_eq!(comp.image(h1).unwrap().pixels[0], 0x11);
        assert_eq!(comp.image(h2).unwrap().pixels[0], 0x22);
        assert_eq!(
            comp.stats(),
            TextureStats {
                active_textures: 1,
                retired_textures: 1,
                live_textures: 2,
                in_flight_frames: 2,
            }
        );

        // Completing frame 1 releases only the retired revision.
        assert!(comp.complete_frame(1));
        assert!(!comp.is_valid(h1));
        assert!(comp.is_valid(h2));
        assert_eq!(
            comp.stats(),
            TextureStats {
                active_textures: 1,
                retired_textures: 0,
                live_textures: 1,
                in_flight_frames: 1,
            }
        );

        // Completing frame 2 brings in-flight count back to baseline while keeping active texture.
        assert!(comp.complete_frame(2));
        assert!(comp.is_valid(h2));
        assert_eq!(
            comp.stats(),
            TextureStats {
                active_textures: 1,
                retired_textures: 0,
                live_textures: 1,
                in_flight_frames: 0,
            }
        );
    }

    #[test]
    fn skip_submit_emits_no_draw_and_respects_in_flight_textures() {
        let mut comp = TextureCompositor::new();
        let id1 = TextureId(10);
        let id2 = TextureId(20);

        let h1 = comp
            .submit_frame(
                1,
                TextureDelta {
                    set: vec![(id1, solid_image(0x33))],
                    free: vec![],
                },
                &[id1],
                true,
            )
            .unwrap()[0];

        // Skip frame 2 while freeing both an in-flight texture and a new unreferenced texture.
        comp.skip_frame(
            2,
            TextureDelta {
                set: vec![(id2, solid_image(0x44))],
                free: vec![id1, id2],
            },
        );

        assert!(comp.is_valid(h1));
        assert_eq!(
            comp.stats(),
            TextureStats {
                active_textures: 0,
                retired_textures: 1,
                live_textures: 1,
                in_flight_frames: 1,
            }
        );

        assert!(comp.trace().iter().any(|e| matches!(e, PhaseEvent::SkipSubmit { frame: 2 })));
        assert!(!comp.trace().iter().any(|e| matches!(e, PhaseEvent::Draw { frame: 2, .. })));

        assert!(comp.complete_frame(1));
        assert!(!comp.is_valid(h1));
        assert_eq!(
            comp.stats(),
            TextureStats {
                active_textures: 0,
                retired_textures: 0,
                live_textures: 0,
                in_flight_frames: 0,
            }
        );
    }
}
