//! Traceable raw-ADC-to-calibrated-battery-voltage conversion (`#![no_std]`).
//!
//! Separates raw ADC readings, calibration status/source, resistive voltage
//! divider scaling, and display units (mV) so different chips, attenuation
//! settings, or missing calibration parameters never silently share a single
//! hardcoded ratio. Simulated readings are always tagged with
//! [`VoltageSource::Simulated`] so they cannot be mistaken for real battery
//! measurements.

use core::fmt;

/// ADC input attenuation tier (mirrors ESP-IDF / `esp-hal` conventions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum AdcAttenuation {
    /// 0 dB attenuation (no scaling).
    Db0,
    /// 2.5 dB attenuation.
    Db2_5,
    /// 6 dB attenuation.
    Db6,
    /// 11 dB attenuation (legacy ESP32-C3 full-range setting).
    Db11,
    /// 12 dB attenuation (ESP-IDF v5+ full-range setting).
    Db12,
}

/// Origin/trust level of a converted [`BatteryReading`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum VoltageSource {
    /// Pin voltage computed from two-point calibration data (e.g. eFuse or bench points).
    Calibrated,
    /// Pin voltage estimated from nominal `vref_mv / full_scale_raw` (no calibration points).
    Estimated,
    /// Sample originated from a simulator or synthetic source; never treat as hardware measurement.
    Simulated,
}

/// Single fixed calibration point mapping a raw ADC code to pin voltage in millivolts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CalibrationPoint {
    pub raw: u16,
    pub pin_mv: u32,
}

/// Resistive voltage divider between battery (`V_bat`) and ADC pin (`V_pin`).
///
/// `V_bat = V_pin * (r_top_ohm + r_bottom_ohm) / r_bottom_ohm`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct VoltageDivider {
    pub r_top_ohm: u32,
    pub r_bottom_ohm: u32,
}

impl VoltageDivider {
    /// Creates a 1:1 direct connection (no external divider).
    #[inline]
    pub const fn unity() -> Self {
        Self {
            r_top_ohm: 0,
            r_bottom_ohm: 1,
        }
    }

    /// Validates divider resistor values and checks for arithmetic overflow.
    #[inline]
    pub const fn validate(&self) -> Result<(), BatteryError> {
        if self.r_bottom_ohm == 0 {
            return Err(BatteryError::InvalidDivider);
        }
        if self.r_top_ohm.checked_add(self.r_bottom_ohm).is_none() {
            return Err(BatteryError::InvalidDivider);
        }
        Ok(())
    }

    /// Scales ADC pin voltage (mV) up to battery voltage (mV) using integer rounding.
    pub fn scale_pin_mv(&self, pin_mv: u32) -> Result<u32, BatteryError> {
        self.validate()?;
        let num_sum = (self.r_top_ohm as u64) + (self.r_bottom_ohm as u64);
        let denom = self.r_bottom_ohm as u64;
        let scaled = (pin_mv as u64)
            .checked_mul(num_sum)
            .ok_or(BatteryError::Overflow)?
            .checked_add(denom / 2)
            .ok_or(BatteryError::Overflow)?
            / denom;
        u32::try_from(scaled).map_err(|_| BatteryError::Overflow)
    }
}

/// Raw ADC sample paired with acquisition context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct BatterySample {
    pub raw: u16,
    pub attenuation: AdcAttenuation,
    /// Must be `true` for desktop/host/synthetic samples.
    pub is_simulated: bool,
}

/// Configuration for converting raw ADC codes into traceable battery readings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct BatteryAdcConfig {
    /// Maximum raw ADC code (e.g. `4095` for a 12-bit ADC). Must be `> 0`.
    pub full_scale_raw: u16,
    /// Nominal pin full-scale voltage in mV used only when `calibration_points` is `None`.
    pub vref_mv: u32,
    /// Attenuation tier used when acquiring samples.
    pub attenuation: AdcAttenuation,
    /// Resistive divider between battery and ADC pin.
    pub divider: VoltageDivider,
    /// Raw codes at or below this threshold are treated as an open/disconnected sense line.
    pub open_circuit_raw_threshold: u16,
    /// Optional two-point calibration `(low, high)` for the configured attenuation tier.
    pub calibration_points: Option<(CalibrationPoint, CalibrationPoint)>,
}

/// Converted battery measurement retaining full provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct BatteryReading {
    pub raw: u16,
    pub pin_mv: u32,
    pub battery_mv: u32,
    pub source: VoltageSource,
    pub saturated: bool,
    pub attenuation: AdcAttenuation,
}

impl BatteryReading {
    /// Returns the display voltage in millivolts.
    #[inline]
    pub const fn display_mv(&self) -> u32 {
        self.battery_mv
    }

    /// Returns `true` if this reading came from real hardware calibration points.
    #[inline]
    pub const fn is_calibrated(&self) -> bool {
        matches!(self.source, VoltageSource::Calibrated)
    }

    /// Returns `true` if this reading is safe to record as a measured battery voltage.
    #[inline]
    pub const fn is_measured(&self) -> bool {
        !matches!(self.source, VoltageSource::Simulated)
    }
}

/// Errors returned during battery ADC conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum BatteryError {
    /// `full_scale_raw` was zero.
    InvalidFullScale,
    /// Voltage divider had `r_bottom_ohm == 0` or overflowing resistor sum.
    InvalidDivider,
    /// Calibration points were non-monotonic (`hi.raw <= lo.raw` or `hi.pin_mv < lo.pin_mv`).
    InvalidCalibration,
    /// Sample attenuation did not match the configured attenuation tier.
    AttenuationMismatch,
    /// Raw reading fell at or below `open_circuit_raw_threshold`.
    OpenCircuit { raw: u16 },
    /// Intermediate integer conversion overflowed `u32`/`u64`.
    Overflow,
}

impl fmt::Display for BatteryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFullScale => write!(f, "invalid ADC full_scale_raw (must be > 0)"),
            Self::InvalidDivider => write!(f, "invalid battery voltage divider configuration"),
            Self::InvalidCalibration => write!(f, "invalid ADC calibration points"),
            Self::AttenuationMismatch => write!(f, "ADC sample attenuation does not match config"),
            Self::OpenCircuit { raw } => {
                write!(f, "battery sense line open circuit (raw={raw})")
            }
            Self::Overflow => write!(f, "battery voltage conversion overflow"),
        }
    }
}

impl core::error::Error for BatteryError {}

/// Converts a raw [`BatterySample`] into a traceable [`BatteryReading`].
pub fn convert_battery_sample(
    sample: BatterySample,
    config: &BatteryAdcConfig,
) -> Result<BatteryReading, BatteryError> {
    if config.full_scale_raw == 0 {
        return Err(BatteryError::InvalidFullScale);
    }
    config.divider.validate()?;

    if sample.attenuation != config.attenuation {
        return Err(BatteryError::AttenuationMismatch);
    }
    if sample.raw <= config.open_circuit_raw_threshold {
        return Err(BatteryError::OpenCircuit { raw: sample.raw });
    }

    let saturated = sample.raw >= config.full_scale_raw;
    let clamped_raw = sample.raw.min(config.full_scale_raw);

    let (pin_mv, computed_source) = match config.calibration_points {
        Some((lo, hi)) => {
            if hi.raw <= lo.raw || hi.pin_mv < lo.pin_mv {
                return Err(BatteryError::InvalidCalibration);
            }
            let raw_span = (hi.raw - lo.raw) as u64;
            let mv_span = (hi.pin_mv - lo.pin_mv) as u64;
            let pin_mv = if clamped_raw >= lo.raw {
                let delta_raw = (clamped_raw - lo.raw) as u64;
                let delta_mv = delta_raw
                    .checked_mul(mv_span)
                    .ok_or(BatteryError::Overflow)?
                    .checked_add(raw_span / 2)
                    .ok_or(BatteryError::Overflow)?
                    / raw_span;
                lo.pin_mv
                    .checked_add(u32::try_from(delta_mv).map_err(|_| BatteryError::Overflow)?)
                    .ok_or(BatteryError::Overflow)?
            } else {
                let delta_raw = (lo.raw - clamped_raw) as u64;
                let delta_mv = delta_raw
                    .checked_mul(mv_span)
                    .ok_or(BatteryError::Overflow)?
                    .checked_add(raw_span / 2)
                    .ok_or(BatteryError::Overflow)?
                    / raw_span;
                lo.pin_mv
                    .saturating_sub(u32::try_from(delta_mv).map_err(|_| BatteryError::Overflow)?)
            };
            (pin_mv, VoltageSource::Calibrated)
        }
        None => {
            let full = config.full_scale_raw as u64;
            let mv = (clamped_raw as u64)
                .checked_mul(config.vref_mv as u64)
                .ok_or(BatteryError::Overflow)?
                .checked_add(full / 2)
                .ok_or(BatteryError::Overflow)?
                / full;
            (
                u32::try_from(mv).map_err(|_| BatteryError::Overflow)?,
                VoltageSource::Estimated,
            )
        }
    };

    let battery_mv = config.divider.scale_pin_mv(pin_mv)?;
    let source = if sample.is_simulated {
        VoltageSource::Simulated
    } else {
        computed_source
    };

    Ok(BatteryReading {
        raw: sample.raw,
        pin_mv,
        battery_mv,
        source,
        saturated,
        attenuation: sample.attenuation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn esp32c3_config(
        calibration_points: Option<(CalibrationPoint, CalibrationPoint)>,
    ) -> BatteryAdcConfig {
        BatteryAdcConfig {
            full_scale_raw: 4095,
            vref_mv: 3100,
            attenuation: AdcAttenuation::Db11,
            divider: VoltageDivider {
                r_top_ohm: 100_000,
                r_bottom_ohm: 100_000,
            },
            open_circuit_raw_threshold: 16,
            calibration_points,
        }
    }

    #[test]
    fn calibrated_fixed_point_and_divider_conversion() {
        let cfg = esp32c3_config(Some((
            CalibrationPoint {
                raw: 1000,
                pin_mv: 800,
            },
            CalibrationPoint {
                raw: 3000,
                pin_mv: 2400,
            },
        )));
        let sample = BatterySample {
            raw: 2500,
            attenuation: AdcAttenuation::Db11,
            is_simulated: false,
        };
        let reading = convert_battery_sample(sample, &cfg).expect("conversion should succeed");
        assert_eq!(reading.pin_mv, 2000);
        assert_eq!(reading.battery_mv, 4000);
        assert_eq!(reading.display_mv(), 4000);
        assert_eq!(reading.source, VoltageSource::Calibrated);
        assert!(reading.is_calibrated());
        assert!(reading.is_measured());
        assert!(!reading.saturated);
    }

    #[test]
    fn missing_calibration_marks_estimated_source() {
        let cfg = esp32c3_config(None);
        let sample = BatterySample {
            raw: 2048,
            attenuation: AdcAttenuation::Db11,
            is_simulated: false,
        };
        let reading = convert_battery_sample(sample, &cfg).expect("estimated conversion");
        assert_eq!(reading.source, VoltageSource::Estimated);
        assert!(!reading.is_calibrated());
        assert!(reading.is_measured());
        assert_eq!(reading.pin_mv, 1550);
        assert_eq!(reading.battery_mv, 3100);
    }

    #[test]
    fn simulated_sample_is_never_marked_measured() {
        let cfg = esp32c3_config(Some((
            CalibrationPoint {
                raw: 1000,
                pin_mv: 800,
            },
            CalibrationPoint {
                raw: 3000,
                pin_mv: 2400,
            },
        )));
        let sample = BatterySample {
            raw: 2500,
            attenuation: AdcAttenuation::Db11,
            is_simulated: true,
        };
        let reading = convert_battery_sample(sample, &cfg).expect("simulated conversion");
        assert_eq!(reading.source, VoltageSource::Simulated);
        assert!(!reading.is_measured());
        assert!(!reading.is_calibrated());
    }

    #[test]
    fn detects_saturation_open_circuit_and_invalid_configs() {
        let cfg = esp32c3_config(None);

        // Saturation
        let sat = convert_battery_sample(
            BatterySample {
                raw: 4095,
                attenuation: AdcAttenuation::Db11,
                is_simulated: false,
            },
            &cfg,
        )
        .expect("saturated reading should still return");
        assert!(sat.saturated);

        // Open circuit / disconnected sense line
        let err = convert_battery_sample(
            BatterySample {
                raw: 10,
                attenuation: AdcAttenuation::Db11,
                is_simulated: false,
            },
            &cfg,
        )
        .unwrap_err();
        assert_eq!(err, BatteryError::OpenCircuit { raw: 10 });

        // Invalid divider (r_bottom == 0)
        let mut bad_div = cfg;
        bad_div.divider.r_bottom_ohm = 0;
        let err = convert_battery_sample(
            BatterySample {
                raw: 2000,
                attenuation: AdcAttenuation::Db11,
                is_simulated: false,
            },
            &bad_div,
        )
        .unwrap_err();
        assert_eq!(err, BatteryError::InvalidDivider);

        // Attenuation mismatch
        let err = convert_battery_sample(
            BatterySample {
                raw: 2000,
                attenuation: AdcAttenuation::Db0,
                is_simulated: false,
            },
            &cfg,
        )
        .unwrap_err();
        assert_eq!(err, BatteryError::AttenuationMismatch);
    }
}
