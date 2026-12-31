//! Staged settings loading and dependency-ordered commit (Zephyr `h_commit` style).
//!
//! All persisted display/touch settings are read, validated, and staged before
//! any hardware-visible state is committed. This guarantees that:
//! - Input key enumeration order does not affect the committed state or touch transform.
//! - Missing, legacy, and invalid keys have explicit, deterministic fallbacks.
//! - Initialization never triggers reverse write-back to persistent storage.

/// Panel display orientation in clockwise degrees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelOrientation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl PanelOrientation {
    /// Parses an orientation from canonical degree string (`"0"`, `"90"`, `"180"`, `"270"`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "0" | "deg0" => Some(Self::Deg0),
            "90" | "deg90" => Some(Self::Deg90),
            "180" | "deg180" => Some(Self::Deg180),
            "270" | "deg270" => Some(Self::Deg270),
            _ => None,
        }
    }

    /// Returns the canonical degree string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deg0 => "0",
            Self::Deg90 => "90",
            Self::Deg180 => "180",
            Self::Deg270 => "270",
        }
    }
}

/// Fixed-point (Q8) touch calibration parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchCalibration {
    pub offset_x: i16,
    pub offset_y: i16,
    pub scale_x_q8: u16,
    pub scale_y_q8: u16,
}

impl Default for TouchCalibration {
    fn default() -> Self {
        Self {
            offset_x: 0,
            offset_y: 0,
            scale_x_q8: 256,
            scale_y_q8: 256,
        }
    }
}

impl TouchCalibration {
    pub const MIN_OFFSET: i16 = -4096;
    pub const MAX_OFFSET: i16 = 4096;
    pub const MIN_SCALE_Q8: u16 = 64;
    pub const MAX_SCALE_Q8: u16 = 1024;

    /// Parses `"offset_x,offset_y,scale_x_q8,scale_y_q8"` with bounds validation.
    pub fn parse(raw: &str) -> Option<Self> {
        let mut parts = raw.split(',').map(str::trim);
        let offset_x: i16 = parts.next()?.parse().ok()?;
        let offset_y: i16 = parts.next()?.parse().ok()?;
        let scale_x_q8: u16 = parts.next()?.parse().ok()?;
        let scale_y_q8: u16 = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let cal = Self {
            offset_x,
            offset_y,
            scale_x_q8,
            scale_y_q8,
        };
        cal.is_valid().then_some(cal)
    }

    /// Returns true if all offsets and scales are within safe bounds.
    pub const fn is_valid(self) -> bool {
        self.offset_x >= Self::MIN_OFFSET
            && self.offset_x <= Self::MAX_OFFSET
            && self.offset_y >= Self::MIN_OFFSET
            && self.offset_y <= Self::MAX_OFFSET
            && self.scale_x_q8 >= Self::MIN_SCALE_Q8
            && self.scale_x_q8 <= Self::MAX_SCALE_Q8
            && self.scale_y_q8 >= Self::MIN_SCALE_Q8
            && self.scale_y_q8 <= Self::MAX_SCALE_Q8
    }
}

/// Canonical setting keys in strict dependency commit order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKey {
    /// Priority 0: must be applied before touch coordinates are mapped.
    PanelOrientation,
    /// Priority 1: depends on panel orientation for final coordinate transform.
    TouchCalibration,
    /// Priority 2: applied last so the first visible frame is already oriented.
    Brightness,
}

/// Canonical commit order for display/touch initialization.
pub const COMMIT_ORDER: [SettingKey; 3] = [
    SettingKey::PanelOrientation,
    SettingKey::TouchCalibration,
    SettingKey::Brightness,
];

pub const DEFAULT_BRIGHTNESS_PCT: u8 = 80;
pub const MIN_BRIGHTNESS_PCT: u8 = 1;
pub const MAX_BRIGHTNESS_PCT: u8 = 100;

/// Diagnostic flags recorded during staged settings loading.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StageDiagnostics {
    pub missing_keys: Vec<SettingKey>,
    pub invalid_keys: Vec<SettingKey>,
    pub used_legacy_alias: bool,
}

/// Staged settings buffer populated before commit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StagedSettings {
    orientation: Option<PanelOrientation>,
    touch_calibration: Option<TouchCalibration>,
    brightness_pct: Option<u8>,
    pub diagnostics: StageDiagnostics,
}

impl StagedSettings {
    /// Ingests a single persisted key-value pair without applying it.
    pub fn stage(&mut self, key: &str, value: &str) {
        match key.trim() {
            "panel.orientation" => match PanelOrientation::parse(value) {
                Some(v) => self.orientation = Some(v),
                None => self.diagnostics.invalid_keys.push(SettingKey::PanelOrientation),
            },
            "display.rotation" => {
                self.diagnostics.used_legacy_alias = true;
                if self.orientation.is_none() {
                    match PanelOrientation::parse(value) {
                        Some(v) => self.orientation = Some(v),
                        None => self.diagnostics.invalid_keys.push(SettingKey::PanelOrientation),
                    }
                }
            }
            "touch.calibration" => match TouchCalibration::parse(value) {
                Some(v) => self.touch_calibration = Some(v),
                None => self.diagnostics.invalid_keys.push(SettingKey::TouchCalibration),
            },
            "panel.brightness" => match parse_brightness(value) {
                Some(v) => self.brightness_pct = Some(v),
                None => self.diagnostics.invalid_keys.push(SettingKey::Brightness),
            },
            "display.brightness" => {
                self.diagnostics.used_legacy_alias = true;
                if self.brightness_pct.is_none() {
                    match parse_brightness(value) {
                        Some(v) => self.brightness_pct = Some(v),
                        None => self.diagnostics.invalid_keys.push(SettingKey::Brightness),
                    }
                }
            }
            _ => {}
        }
    }

    /// Resolves defaults and produces an ordered commit plan.
    ///
    /// Never triggers persistent write-back (`persisted_writeback` is always `false`).
    pub fn commit(mut self) -> CommittedSettings {
        let orientation = match self.orientation {
            Some(v) => v,
            None => {
                if !self.diagnostics.invalid_keys.contains(&SettingKey::PanelOrientation) {
                    self.diagnostics.missing_keys.push(SettingKey::PanelOrientation);
                }
                PanelOrientation::default()
            }
        };
        let touch_calibration = match self.touch_calibration {
            Some(v) => v,
            None => {
                if !self.diagnostics.invalid_keys.contains(&SettingKey::TouchCalibration) {
                    self.diagnostics.missing_keys.push(SettingKey::TouchCalibration);
                }
                TouchCalibration::default()
            }
        };
        let brightness_pct = match self.brightness_pct {
            Some(v) => v,
            None => {
                if !self.diagnostics.invalid_keys.contains(&SettingKey::Brightness) {
                    self.diagnostics.missing_keys.push(SettingKey::Brightness);
                }
                DEFAULT_BRIGHTNESS_PCT
            }
        };

        CommittedSettings {
            orientation,
            touch_calibration,
            brightness_pct,
            commit_order: COMMIT_ORDER,
            persisted_writeback: false,
            diagnostics: self.diagnostics,
        }
    }
}

/// Finalized settings ready to be applied in dependency order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedSettings {
    pub orientation: PanelOrientation,
    pub touch_calibration: TouchCalibration,
    pub brightness_pct: u8,
    pub commit_order: [SettingKey; 3],
    /// Always `false` on initialization so loading never writes back to storage.
    pub persisted_writeback: bool,
    pub diagnostics: StageDiagnostics,
}

impl CommittedSettings {
    /// Applies calibration and panel orientation to a raw touch sample.
    pub fn transform_touch(&self, raw_x: i32, raw_y: i32, width: i32, height: i32) -> (i32, i32) {
        let cal = self.touch_calibration;
        let cx = (raw_x + i32::from(cal.offset_x)) * i32::from(cal.scale_x_q8) / 256;
        let cy = (raw_y + i32::from(cal.offset_y)) * i32::from(cal.scale_y_q8) / 256;
        match self.orientation {
            PanelOrientation::Deg0 => (cx, cy),
            PanelOrientation::Deg90 => (height - 1 - cy, cx),
            PanelOrientation::Deg180 => (width - 1 - cx, height - 1 - cy),
            PanelOrientation::Deg270 => (cy, width - 1 - cx),
        }
    }
}

/// Loads all entries into a staging buffer and commits them in dependency order.
pub fn load_and_commit(entries: &[(&str, &str)]) -> CommittedSettings {
    let mut staged = StagedSettings::default();
    for (k, v) in entries {
        staged.stage(k, v);
    }
    staged.commit()
}

fn parse_brightness(raw: &str) -> Option<u8> {
    let v: u8 = raw.trim().parse().ok()?;
    (MIN_BRIGHTNESS_PCT..=MAX_BRIGHTNESS_PCT).contains(&v).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shuffled_keys_produce_identical_commit_and_touch_transform() {
        let a = [
            ("panel.orientation", "90"),
            ("touch.calibration", "10,-5,256,256"),
            ("panel.brightness", "65"),
        ];
        let b = [
            ("panel.brightness", "65"),
            ("panel.orientation", "90"),
            ("touch.calibration", "10,-5,256,256"),
        ];
        let c = [
            ("touch.calibration", "10,-5,256,256"),
            ("panel.brightness", "65"),
            ("panel.orientation", "90"),
        ];

        let ca = load_and_commit(&a);
        let cb = load_and_commit(&b);
        let cc = load_and_commit(&c);

        assert_eq!(ca, cb);
        assert_eq!(cb, cc);
        assert_eq!(ca.commit_order, COMMIT_ORDER);
        assert!(!ca.persisted_writeback);
        assert_eq!(
            ca.transform_touch(20, 30, 240, 320),
            cb.transform_touch(20, 30, 240, 320)
        );
        assert_eq!(
            ca.transform_touch(20, 30, 240, 320),
            cc.transform_touch(20, 30, 240, 320)
        );
    }

    #[test]
    fn missing_invalid_and_legacy_values_fall_back_without_writeback() {
        let entries = [
            ("display.rotation", "180"),
            ("touch.calibration", "bad,data"),
            ("panel.brightness", "250"),
        ];
        let committed = load_and_commit(&entries);

        assert_eq!(committed.orientation, PanelOrientation::Deg180);
        assert_eq!(committed.touch_calibration, TouchCalibration::default());
        assert_eq!(committed.brightness_pct, DEFAULT_BRIGHTNESS_PCT);
        assert!(committed.diagnostics.used_legacy_alias);
        assert!(committed
            .diagnostics
            .invalid_keys
            .contains(&SettingKey::TouchCalibration));
        assert!(committed
            .diagnostics
            .invalid_keys
            .contains(&SettingKey::Brightness));
        assert!(!committed.persisted_writeback);
    }

    #[test]
    fn empty_store_records_missing_keys_and_uses_defaults() {
        let committed = load_and_commit(&[]);
        assert_eq!(committed.orientation, PanelOrientation::Deg0);
        assert_eq!(committed.touch_calibration, TouchCalibration::default());
        assert_eq!(committed.brightness_pct, DEFAULT_BRIGHTNESS_PCT);
        assert_eq!(committed.diagnostics.missing_keys.len(), 3);
        assert!(!committed.persisted_writeback);
    }
}
