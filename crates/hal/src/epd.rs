//! Board-provided e-paper (EPD) temperature-zone refresh profile selector.
//!
//! Selects among opaque, vendor-supplied refresh configurations without
//! synthesizing waveforms. Applies boundary hysteresis to avoid oscillating
//! across temperature thresholds, falls back to a conservative full-refresh
//! profile when temperature data is missing or outside supported zones, and
//! enables partial refresh only when the board configuration explicitly allows it.

/// Refresh mode selected for an e-paper update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum EpdRefreshMode {
    /// Full refresh (always used for conservative fallbacks).
    Full,
    /// Partial refresh (only when explicitly allowed by board, profile, and caller).
    Partial,
}

/// Why a particular refresh profile was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum EpdSelectionReason {
    /// Temperature matched a supported zone directly.
    ZoneMatch,
    /// Kept the previously active zone due to boundary hysteresis.
    HysteresisHold,
    /// Temperature reading was unavailable (sensor fault or missing data).
    MissingTemperature,
    /// Temperature fell outside all vendor-supported zones.
    UnsupportedZone,
}

/// Vendor-provided refresh profile for a single temperature zone.
///
/// The `waveform_lut` slice holds opaque board/vendor data; this crate never
/// synthesizes or modifies waveform bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpdProfile<'a> {
    /// Human-readable profile identifier (e.g. `"cold-0-10"`, `"normal-10-40"`).
    pub id: &'a str,
    /// Inclusive lower bound in degrees Celsius.
    pub min_temp_c: i16,
    /// Inclusive upper bound in degrees Celsius.
    pub max_temp_c: i16,
    /// Opaque vendor-provided waveform / LUT configuration bytes.
    pub waveform_lut: &'a [u8],
    /// Whether this vendor profile supports partial refresh.
    pub supports_partial: bool,
}

/// Board-level configuration for selecting vendor EPD refresh profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpdTempZoneConfig<'a> {
    /// Vendor-supplied profiles evaluated in order.
    pub profiles: &'a [EpdProfile<'a>],
    /// Conservative fallback profile index used on missing data or unsupported zones.
    pub fallback_profile_index: usize,
    /// Boundary hysteresis in degrees Celsius applied to the active zone.
    pub hysteresis_c: u16,
    /// Explicit board-level opt-in for partial refresh. Defaults to `false`.
    pub board_allows_partial: bool,
}

/// Result of selecting a refresh profile for an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpdSelection<'a> {
    /// Index into [`EpdTempZoneConfig::profiles`].
    pub profile_index: usize,
    /// Selected vendor profile.
    pub profile: &'a EpdProfile<'a>,
    /// Selected refresh mode (`Full` or `Partial`).
    pub mode: EpdRefreshMode,
    /// Reason for this selection.
    pub reason: EpdSelectionReason,
}

/// Stateful selector that tracks the active temperature zone for hysteresis.
#[derive(Debug, Clone, Copy)]
pub struct EpdTempZoneSelector<'a> {
    config: EpdTempZoneConfig<'a>,
    active_index: Option<usize>,
}

impl<'a> EpdTempZoneSelector<'a> {
    /// Create a new selector with no active zone yet.
    pub const fn new(config: EpdTempZoneConfig<'a>) -> Self {
        Self {
            config,
            active_index: None,
        }
    }

    /// Currently active profile index, if any selection has occurred.
    pub const fn active_index(&self) -> Option<usize> {
        self.active_index
    }

    /// Select a refresh profile for the given temperature reading.
    ///
    /// Returns `None` only if the configured `fallback_profile_index` is out of
    /// bounds (e.g. an empty `profiles` slice).
    pub fn select(
        &mut self,
        temp_c: Option<i16>,
        request_partial: bool,
    ) -> Option<EpdSelection<'a>> {
        let fallback_profile = self.config.profiles.get(self.config.fallback_profile_index)?;

        let Some(temp) = temp_c else {
            self.active_index = Some(self.config.fallback_profile_index);
            return Some(EpdSelection {
                profile_index: self.config.fallback_profile_index,
                profile: fallback_profile,
                mode: EpdRefreshMode::Full,
                reason: EpdSelectionReason::MissingTemperature,
            });
        };

        // Keep active zone when within hysteresis band to prevent oscillation.
        if let Some(active_idx) = self.active_index
            && let Some(active) = self.config.profiles.get(active_idx)
            && temp_in_range(temp, active.min_temp_c, active.max_temp_c, self.config.hysteresis_c)
        {
            let reason = if temp_in_range(temp, active.min_temp_c, active.max_temp_c, 0) {
                EpdSelectionReason::ZoneMatch
            } else {
                EpdSelectionReason::HysteresisHold
            };
            let mode = self.resolve_mode(active, request_partial, reason);
            return Some(EpdSelection {
                profile_index: active_idx,
                profile: active,
                mode,
                reason,
            });
        }

        // Scan profiles in vendor-configured order.
        if let Some((idx, profile)) = self
            .config
            .profiles
            .iter()
            .enumerate()
            .find(|(_, p)| temp_in_range(temp, p.min_temp_c, p.max_temp_c, 0))
        {
            self.active_index = Some(idx);
            let mode = self.resolve_mode(profile, request_partial, EpdSelectionReason::ZoneMatch);
            return Some(EpdSelection {
                profile_index: idx,
                profile,
                mode,
                reason: EpdSelectionReason::ZoneMatch,
            });
        }

        // No zone matched: conservative fallback to full refresh.
        self.active_index = Some(self.config.fallback_profile_index);
        Some(EpdSelection {
            profile_index: self.config.fallback_profile_index,
            profile: fallback_profile,
            mode: EpdRefreshMode::Full,
            reason: EpdSelectionReason::UnsupportedZone,
        })
    }

    fn resolve_mode(
        &self,
        profile: &EpdProfile<'a>,
        request_partial: bool,
        reason: EpdSelectionReason,
    ) -> EpdRefreshMode {
        let is_fallback = matches!(
            reason,
            EpdSelectionReason::MissingTemperature | EpdSelectionReason::UnsupportedZone
        );
        if request_partial && self.config.board_allows_partial && profile.supports_partial && !is_fallback {
            EpdRefreshMode::Partial
        } else {
            EpdRefreshMode::Full
        }
    }
}

fn temp_in_range(temp_c: i16, min_c: i16, max_c: i16, hysteresis_c: u16) -> bool {
    let t = i32::from(temp_c);
    let h = i32::from(hysteresis_c);
    let lo = i32::from(min_c) - h;
    let hi = i32::from(max_c) + h;
    t >= lo && t <= hi
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLD_LUT: [u8; 2] = [0x11, 0x22];
    const NORMAL_LUT: [u8; 2] = [0x33, 0x44];
    const WARM_LUT: [u8; 2] = [0x55, 0x66];

    const TEST_PROFILES: [EpdProfile<'static>; 3] = [
        EpdProfile {
            id: "cold",
            min_temp_c: 0,
            max_temp_c: 10,
            waveform_lut: &COLD_LUT,
            supports_partial: false,
        },
        EpdProfile {
            id: "normal",
            min_temp_c: 11,
            max_temp_c: 30,
            waveform_lut: &NORMAL_LUT,
            supports_partial: true,
        },
        EpdProfile {
            id: "warm",
            min_temp_c: 31,
            max_temp_c: 50,
            waveform_lut: &WARM_LUT,
            supports_partial: true,
        },
    ];

    fn make_config(board_allows_partial: bool) -> EpdTempZoneConfig<'static> {
        EpdTempZoneConfig {
            profiles: &TEST_PROFILES,
            fallback_profile_index: 1,
            hysteresis_c: 2,
            board_allows_partial,
        }
    }

    #[test]
    fn sweeps_across_thresholds_with_hysteresis() {
        let mut sel = EpdTempZoneSelector::new(make_config(true));

        let s = sel.select(Some(20), false).unwrap();
        assert_eq!(s.profile.id, "normal");
        assert_eq!(s.reason, EpdSelectionReason::ZoneMatch);
        assert_eq!(s.mode, EpdRefreshMode::Full);

        // Drop slightly below 11°C (within hysteresis_c = 2 -> down to 9°C): hold normal.
        let s = sel.select(Some(9), false).unwrap();
        assert_eq!(s.profile.id, "normal");
        assert_eq!(s.reason, EpdSelectionReason::HysteresisHold);

        // Drop past hysteresis band (8°C): switch to cold.
        let s = sel.select(Some(8), false).unwrap();
        assert_eq!(s.profile.id, "cold");
        assert_eq!(s.reason, EpdSelectionReason::ZoneMatch);

        // Rise into normal hysteresis hold (12°C -> within 10 + 2): hold cold.
        let s = sel.select(Some(12), false).unwrap();
        assert_eq!(s.profile.id, "cold");
        assert_eq!(s.reason, EpdSelectionReason::HysteresisHold);

        // Rise past hysteresis band (13°C): switch back to normal.
        let s = sel.select(Some(13), false).unwrap();
        assert_eq!(s.profile.id, "normal");
        assert_eq!(s.reason, EpdSelectionReason::ZoneMatch);
    }

    #[test]
    fn missing_temp_and_unsupported_zone_use_conservative_full_fallback() {
        let mut sel = EpdTempZoneSelector::new(make_config(true));

        let missing = sel.select(None, true).unwrap();
        assert_eq!(missing.profile_index, 1);
        assert_eq!(missing.profile.waveform_lut, &NORMAL_LUT);
        assert_eq!(missing.mode, EpdRefreshMode::Full);
        assert_eq!(missing.reason, EpdSelectionReason::MissingTemperature);

        let too_cold = sel.select(Some(-10), true).unwrap();
        assert_eq!(too_cold.profile_index, 1);
        assert_eq!(too_cold.mode, EpdRefreshMode::Full);
        assert_eq!(too_cold.reason, EpdSelectionReason::UnsupportedZone);

        let too_hot = sel.select(Some(65), true).unwrap();
        assert_eq!(too_hot.profile_index, 1);
        assert_eq!(too_hot.mode, EpdRefreshMode::Full);
        assert_eq!(too_hot.reason, EpdSelectionReason::UnsupportedZone);
    }

    #[test]
    fn partial_refresh_requires_board_and_profile_opt_in() {
        // Board disallows partial refresh -> always Full even when profile supports it.
        let mut board_locked = EpdTempZoneSelector::new(make_config(false));
        let s = board_locked.select(Some(20), true).unwrap();
        assert_eq!(s.profile.id, "normal");
        assert_eq!(s.mode, EpdRefreshMode::Full);

        // Board allows partial refresh -> Partial only on profiles that support it.
        let mut board_allowed = EpdTempZoneSelector::new(make_config(true));
        let s = board_allowed.select(Some(20), true).unwrap();
        assert_eq!(s.profile.id, "normal");
        assert_eq!(s.mode, EpdRefreshMode::Partial);

        let s = board_allowed.select(Some(5), true).unwrap();
        assert_eq!(s.profile.id, "cold");
        assert_eq!(s.mode, EpdRefreshMode::Full);
    }

    #[test]
    fn empty_profiles_returns_none() {
        let mut sel = EpdTempZoneSelector::new(EpdTempZoneConfig {
            profiles: &[],
            fallback_profile_index: 0,
            hysteresis_c: 2,
            board_allows_partial: false,
        });
        assert!(sel.select(Some(20), false).is_none());
        assert_eq!(sel.active_index(), None);
    }
}
