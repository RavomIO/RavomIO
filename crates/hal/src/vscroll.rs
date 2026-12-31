//! Opt-in ST7789 hardware vertical scrolling (`VSCRDEF` `0x33`, `VSCSAD` `0x37`, `NORON` `0x13`).
//!
//! Zero-heap, `no_std` planner that maps logical vertical scroll deltas onto ST7789's 240×320
//! internal GRAM circular buffer. When rotation (`MADCTL.MV`), panel geometry, overlays, or a
//! large scroll jump make hardware scrolling unsafe or unprofitable, the planner explicitly falls
//! back to [`ScrollPlan::FullRedraw`] so callers can run the normal refresh path.

use ravomio_ui::IRect;

/// Total row count of ST7789's internal GRAM along the vertical scroll axis.
pub const ST7789_GRAM_HEIGHT: u16 = 320;

/// `MADCTL` (`0x36`) bit 5 (`MV`): row/column exchange (landscape orientation).
/// Hardware vertical scrolling only operates along the internal 320-row axis, so `MV=1`
/// is incompatible with logical vertical scrolling.
pub const MADCTL_MV: u8 = 0x20;

/// Hardware vertical scroll definition parameters sent with `VSCRDEF` (`0x33`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct VerticalScrollDef {
    /// Top fixed area height in GRAM rows (includes `y_offset`).
    pub tfa: u16,
    /// Vertical scrolling area height in GRAM rows.
    pub vsa: u16,
    /// Bottom fixed area height in GRAM rows.
    pub bfa: u16,
}

impl VerticalScrollDef {
    /// Encodes `VSCRDEF` (`0x33`) parameter payload `[TFA, VSA, BFA]` big-endian.
    #[inline]
    pub const fn to_bytes(self) -> [u8; 6] {
        [
            (self.tfa >> 8) as u8,
            (self.tfa & 0xFF) as u8,
            (self.vsa >> 8) as u8,
            (self.vsa & 0xFF) as u8,
            (self.bfa >> 8) as u8,
            (self.bfa & 0xFF) as u8,
        ]
    }
}

/// Encodes `VSCSAD` (`0x37`) start address payload big-endian.
#[inline]
pub const fn vscsad_bytes(vsp: u16) -> [u8; 2] {
    [(vsp >> 8) as u8, (vsp & 0xFF) as u8]
}

/// A full-width contiguous row span to write into ST7789 GRAM after shifting `VSCSAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ScrollWriteWindow {
    /// Destination row in logical panel coordinates (`0..height`), before `y_offset`.
    /// Note: callers writing directly to GRAM should use `gram_row` (which already includes
    /// `y_offset` and circular wrap).
    pub gram_row: u16,
    /// Starting row in the logical viewport (`0..vsa`) whose pixels belong in this window.
    pub logical_viewport_row: u16,
    /// Number of full-width rows in this window.
    pub rows: u16,
}

impl ScrollWriteWindow {
    /// Converts this window into a panel-local [`IRect`] with `y_offset` already baked into
    /// `gram_row` (subtract `y_offset` when passing to `St7789::begin_window` which re-adds it).
    #[inline]
    pub const fn panel_rect(self, width: i32, y_offset: u16) -> IRect {
        IRect::new(0, (self.gram_row - y_offset) as i32, width, self.rows as i32)
    }

    /// Number of RGB565 bytes transmitted for this full-width window (excluding command headers).
    #[inline]
    pub const fn payload_bytes(self, width: i32) -> usize {
        (width as usize) * (self.rows as usize) * 2
    }
}

/// Planned hardware update for one vertical scroll step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollPlan {
    /// No scroll occurred; nothing to write.
    NoOp,
    /// Hardware vertical scroll is active: set `VSCSAD` to `new_vsp`, then write `windows[..window_count]`.
    HardwareScroll {
        new_vsp: u16,
        windows: [ScrollWriteWindow; 2],
        window_count: u8,
    },
    /// Hardware scroll cannot be used (unsupported panel, rotated `MV=1`, overlay, or large jump).
    /// Caller should exit scroll mode if active and run normal full-viewport redraw.
    FullRedraw { rect: IRect },
}

/// Opt-in vertical scroll state machine for a full-width viewport on ST7789.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct St7789VerticalScroller {
    width: i32,
    height: i32,
    y_offset: u16,
    madctl: u8,
    top_fixed: u16,
    bottom_fixed: u16,
    def: VerticalScrollDef,
    vsp: u16,
    supported: bool,
    active: bool,
}

impl St7789VerticalScroller {
    /// Creates a scroller for a panel with optional fixed header (`top_fixed`) and footer (`bottom_fixed`).
    pub const fn new(
        width: i32,
        height: i32,
        y_offset: u16,
        madctl: u8,
        top_fixed: u16,
        bottom_fixed: u16,
    ) -> Self {
        let mut supported = (madctl & MADCTL_MV) == 0 && width > 0 && height > 0;
        let h_u16 = if height > 0 { height as u16 } else { 0 };
        if top_fixed.saturating_add(bottom_fixed) >= h_u16 {
            supported = false;
        }
        let tfa = y_offset.saturating_add(top_fixed);
        let vsa = h_u16.saturating_sub(top_fixed.saturating_add(bottom_fixed));
        let used = tfa.saturating_add(vsa);
        if used > ST7789_GRAM_HEIGHT {
            supported = false;
        }
        let bfa = ST7789_GRAM_HEIGHT.saturating_sub(used);

        Self {
            width,
            height,
            y_offset,
            madctl,
            top_fixed,
            bottom_fixed,
            def: VerticalScrollDef { tfa, vsa, bfa },
            vsp: tfa,
            supported,
            active: false,
        }
    }

    /// Returns whether this panel geometry and `MADCTL` orientation support hardware vertical scroll.
    #[inline]
    pub const fn is_supported(&self) -> bool {
        self.supported
    }

    /// Returns the `VSCRDEF` (`0x33`) definition for this viewport.
    #[inline]
    pub const fn definition(&self) -> VerticalScrollDef {
        self.def
    }

    /// Current vertical scroll start pointer (`VSCSAD` `0x37`).
    #[inline]
    pub const fn vsp(&self) -> u16 {
        self.vsp
    }

    /// Whether hardware scroll mode is currently active.
    #[inline]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Full-width logical viewport rect in panel coordinates.
    #[inline]
    pub const fn viewport_rect(&self) -> IRect {
        IRect::new(0, self.top_fixed as i32, self.width, self.def.vsa as i32)
    }

    /// Marks hardware scroll mode active (call after sending `VSCRDEF` and initial `VSCSAD`).
    pub fn activate(&mut self) -> bool {
        if !self.supported {
            return false;
        }
        self.vsp = self.def.tfa;
        self.active = true;
        true
    }

    /// Resets scroll state to default when leaving a page (caller should also send `NORON` `0x13`).
    pub fn reset(&mut self) {
        self.vsp = self.def.tfa;
        self.active = false;
    }

    /// Plans a vertical scroll by `dy` logical rows.
    ///
    /// - `dy > 0`: content moves up (new rows appear at the bottom of the viewport).
    /// - `dy < 0`: content moves down (new rows appear at the top of the viewport).
    /// - `has_overlay`: floating overlay/popup overlaps the viewport -> falls back to `FullRedraw`.
    pub fn plan_scroll(&mut self, dy: i32, has_overlay: bool) -> ScrollPlan {
        let viewport = self.viewport_rect();
        if !self.supported || has_overlay {
            self.active = false;
            return ScrollPlan::FullRedraw { rect: viewport };
        }
        if dy == 0 {
            return ScrollPlan::NoOp;
        }
        let vsa = self.def.vsa as i32;
        if dy.unsigned_abs() as i32 >= vsa {
            self.vsp = self.def.tfa;
            self.active = false;
            return ScrollPlan::FullRedraw { rect: viewport };
        }

        let tfa = self.def.tfa;
        let vsa_u16 = self.def.vsa;
        let old_rel = (self.vsp - tfa) as i32;
        let new_rel = (old_rel + dy).rem_euclid(vsa) as u16;
        let new_vsp = tfa + new_rel;
        let old_vsp = self.vsp;
        self.vsp = new_vsp;
        self.active = true;

        let count = dy.unsigned_abs() as u16;
        let (gram_start, logical_start) = if dy > 0 {
            // Revealed at bottom of viewport: old top rows wrap to the bottom slots.
            (old_vsp, vsa_u16 - count)
        } else {
            // Revealed at top of viewport: new top rows occupy [new_vsp .. new_vsp + count).
            (new_vsp, 0)
        };

        let mut windows = [ScrollWriteWindow {
            gram_row: 0,
            logical_viewport_row: 0,
            rows: 0,
        }; 2];
        let limit = tfa + vsa_u16;
        let window_count = if gram_start + count <= limit {
            windows[0] = ScrollWriteWindow {
                gram_row: gram_start,
                logical_viewport_row: logical_start,
                rows: count,
            };
            1
        } else {
            let first_rows = limit - gram_start;
            let second_rows = count - first_rows;
            windows[0] = ScrollWriteWindow {
                gram_row: gram_start,
                logical_viewport_row: logical_start,
                rows: first_rows,
            };
            windows[1] = ScrollWriteWindow {
                gram_row: tfa,
                logical_viewport_row: logical_start + first_rows,
                rows: second_rows,
            };
            2
        };

        ScrollPlan::HardwareScroll {
            new_vsp,
            windows,
            window_count,
        }
    }

    /// Maps a logical panel row `y` (`0..height`) to its physical ST7789 GRAM row.
    #[inline]
    pub const fn logical_to_gram_row(&self, logical_y: u16) -> u16 {
        let top = self.top_fixed;
        let bottom_start = self.height as u16 - self.bottom_fixed;
        if logical_y < top || logical_y >= bottom_start || !self.active {
            return self.y_offset + logical_y;
        }
        let vp_row = logical_y - top;
        let rel = (self.vsp - self.def.tfa + vp_row) % self.def.vsa;
        self.def.tfa + rel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simple software ST7789 GRAM model (240×320 rows, storing a row-id per row).
    struct SimGram {
        rows: [u32; ST7789_GRAM_HEIGHT as usize],
        vscrdef: VerticalScrollDef,
        vsp: u16,
        windows_written: usize,
        bytes_written: usize,
    }

    impl SimGram {
        fn new(def: VerticalScrollDef) -> Self {
            Self {
                rows: [0; ST7789_GRAM_HEIGHT as usize],
                vscrdef: def,
                vsp: def.tfa,
                windows_written: 0,
                bytes_written: 0,
            }
        }

        fn write_full_width_rows(&mut self, gram_row: u16, width: i32, src: &[u32]) {
            self.windows_written += 1;
            self.bytes_written += (width as usize) * src.len() * 2;
            for (i, &val) in src.iter().enumerate() {
                self.rows[gram_row as usize + i] = val;
            }
        }

        fn read_visible_viewport(&self, top_fixed: u16) -> [u32; 192] {
            let mut out = [0u32; 192];
            let tfa = self.vscrdef.tfa;
            let vsa = self.vscrdef.vsa;
            for (i, slot) in out.iter_mut().enumerate().take(vsa as usize) {
                let rel = ((self.vsp - tfa) as usize + i) % vsa as usize;
                *slot = self.rows[tfa as usize + rel];
            }
            let _ = top_fixed;
            out
        }
    }

    #[test]
    fn portrait_240x240_scroll_matches_reference_across_wrap_and_both_directions() {
        let width = 240;
        let height = 240;
        let top_fixed = 32;
        let bottom_fixed = 16;
        let mut scroller = St7789VerticalScroller::new(width, height, 0, 0x00, top_fixed, bottom_fixed);
        assert!(scroller.is_supported());
        assert_eq!(
            scroller.definition(),
            VerticalScrollDef {
                tfa: 32,
                vsa: 192,
                bfa: 96,
            }
        );

        let mut gram = SimGram::new(scroller.definition());
        assert!(scroller.activate());

        // Initial content: logical row i holds value (1000 + i).
        let mut scroll_offset: i32 = 0;
        let row_value = |off: i32, vp_row: usize| (1000 + off + vp_row as i32) as u32;
        let init: [u32; 192] = core::array::from_fn(|i| row_value(scroll_offset, i));
        gram.write_full_width_rows(scroller.definition().tfa, width, &init);

        let mut hw_windows = 0usize;
        let mut hw_bytes = 0usize;
        let mut full_windows = 0usize;
        let mut full_bytes = 0usize;

        // Scroll down 250 lines (past 192-row wrap boundary), then up 40 lines, then step by 3.
        let mut deltas = [1i32; 300];
        for d in &mut deltas[250..290] {
            *d = -1;
        }
        for d in &mut deltas[290..300] {
            *d = 3;
        }

        for dy in deltas {
            scroll_offset += dy;
            let plan = scroller.plan_scroll(dy, false);
            full_windows += 1;
            full_bytes += (width as usize) * 192 * 2;

            match plan {
                ScrollPlan::HardwareScroll {
                    new_vsp,
                    windows,
                    window_count,
                } => {
                    gram.vsp = new_vsp;
                    for win in &windows[..window_count as usize] {
                        let start = win.logical_viewport_row as usize;
                        let count = win.rows as usize;
                        let mut buf = [0u32; 192];
                        for (i, slot) in buf.iter_mut().enumerate().take(count) {
                            *slot = row_value(scroll_offset, start + i);
                        }
                        gram.write_full_width_rows(win.gram_row, width, &buf[..count]);
                        hw_windows += 1;
                        hw_bytes += win.payload_bytes(width);
                    }
                }
                other => panic!("unexpected plan: {other:?}"),
            }

            let visible = gram.read_visible_viewport(top_fixed);
            for (i, &actual) in visible.iter().enumerate() {
                assert_eq!(
                    actual,
                    row_value(scroll_offset, i),
                    "mismatch at scroll_offset={scroll_offset}, row={i}"
                );
            }
        }

        // Hardware scroll should transfer drastically fewer bytes than full redraws.
        assert!(hw_bytes < full_bytes / 100);
        assert_eq!(hw_windows, 300); // 1-row/3-row single steps never split across wrap boundary
        assert_eq!(full_windows, 300);
        assert_eq!(hw_bytes, (290 + 10 * 3) * (width as usize) * 2);
    }

    #[test]
    fn multi_row_wrap_splits_into_two_windows() {
        let mut scroller = St7789VerticalScroller::new(240, 240, 0, 0x00, 32, 16);
        assert!(scroller.activate());

        // Move near end of scrolling area: vsa = 192, tfa = 32, limit = 224.
        let _ = scroller.plan_scroll(190, false);
        assert_eq!(scroller.vsp(), 222);

        // Now scroll by +5: GRAM rows [222..224) (2 rows) + [32..35) (3 rows).
        match scroller.plan_scroll(5, false) {
            ScrollPlan::HardwareScroll {
                new_vsp,
                windows,
                window_count,
            } => {
                assert_eq!(new_vsp, 35);
                assert_eq!(window_count, 2);
                assert_eq!(
                    windows[0],
                    ScrollWriteWindow {
                        gram_row: 222,
                        logical_viewport_row: 187,
                        rows: 2,
                    }
                );
                assert_eq!(
                    windows[1],
                    ScrollWriteWindow {
                        gram_row: 32,
                        logical_viewport_row: 189,
                        rows: 3,
                    }
                );
            }
            other => panic!("expected split hardware scroll, got {other:?}"),
        }
    }

    #[test]
    fn fallbacks_for_rotation_overlay_large_jump_and_panel_bounds() {
        // Landscape (MADCTL MV=1) is incompatible -> FullRedraw.
        let mut landscape = St7789VerticalScroller::new(320, 240, 0, 0x60, 0, 0);
        assert!(!landscape.is_supported());
        assert_eq!(
            landscape.plan_scroll(1, false),
            ScrollPlan::FullRedraw {
                rect: IRect::new(0, 0, 320, 240)
            }
        );

        // Panel exceeding 320 GRAM rows with y_offset -> unsupported.
        let oob = St7789VerticalScroller::new(240, 280, 50, 0x00, 0, 0);
        assert!(!oob.is_supported());

        // Floating overlay -> FullRedraw.
        let mut portrait = St7789VerticalScroller::new(240, 240, 0, 0x00, 32, 16);
        assert!(portrait.activate());
        assert_eq!(
            portrait.plan_scroll(2, true),
            ScrollPlan::FullRedraw {
                rect: IRect::new(0, 32, 240, 192)
            }
        );
        assert!(!portrait.is_active());

        // Large jump (|dy| >= vsa) -> FullRedraw.
        assert!(portrait.activate());
        assert_eq!(
            portrait.plan_scroll(192, false),
            ScrollPlan::FullRedraw {
                rect: IRect::new(0, 32, 240, 192)
            }
        );
        assert!(!portrait.is_active());

        // Reset restores vsp to tfa.
        assert!(portrait.activate());
        let _ = portrait.plan_scroll(10, false);
        assert_eq!(portrait.vsp(), 42);
        portrait.reset();
        assert!(!portrait.is_active());
        assert_eq!(portrait.vsp(), 32);
    }
}
