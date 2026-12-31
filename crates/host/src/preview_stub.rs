//! Host-only preview data stubs for widgets that depend on real device services.
//!
//! This module lives exclusively in `ravomio-host` so preview/simulation markers
//! never enter `#![no_std]` firmware dependency trees (`ravomio-ui` / `ravomio-hal`).
//! Default previews never enumerate real hardware, serial ports, or network interfaces.

/// Selectable preview scenario for device-backed widgets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreviewScenario {
    /// Typical nominal operating values.
    #[default]
    Normal,
    /// Device service disconnected or offline (no serial/network required).
    Offline,
    /// Deterministic boundary/extreme values (e.g. cold temp, empty battery).
    Boundary,
    /// Simulated read/radio failure to exercise real error UI states.
    Fault,
}

impl PreviewScenario {
    /// Human-readable scenario tag for designer overlays and logs.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Offline => "offline",
            Self::Boundary => "boundary",
            Self::Fault => "fault",
        }
    }

    /// Cycles to the next scenario in deterministic order.
    #[inline]
    pub const fn next(self) -> Self {
        match self {
            Self::Normal => Self::Offline,
            Self::Offline => Self::Boundary,
            Self::Boundary => Self::Fault,
            Self::Fault => Self::Normal,
        }
    }
}

/// Traceable provenance attached to every preview stub value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewSource {
    /// Logical stub provider name (e.g. `"host::preview_stub::sensor"`).
    pub provider: &'static str,
    /// Scenario that produced this value.
    pub scenario: PreviewScenario,
    /// Always `true` for host-supplied preview stubs.
    pub is_simulated: bool,
    /// Short note describing the sample origin.
    pub detail: &'static str,
}

impl PreviewSource {
    const fn simulated(provider: &'static str, scenario: PreviewScenario, detail: &'static str) -> Self {
        Self {
            provider,
            scenario,
            is_simulated: true,
            detail,
        }
    }
}

/// Error returned by preview stubs in offline or fault scenarios.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewError {
    /// Hardware service is offline/unavailable in the preview environment.
    Offline,
    /// Simulated environmental sensor read timeout.
    SensorTimeout,
    /// Simulated BLE radio controller error.
    BleRadioError,
    /// Simulated battery fuel-gauge read failure.
    BatteryReadError,
}

impl PreviewError {
    /// Short message suitable for rendering in widget error states.
    #[inline]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Offline => "Device offline (preview stub)",
            Self::SensorTimeout => "Sensor timeout",
            Self::BleRadioError => "BLE radio error",
            Self::BatteryReadError => "Battery read failed",
        }
    }
}

/// Preview value paired with its traceable stub source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewValue<T> {
    pub value: Result<T, PreviewError>,
    pub source: PreviewSource,
}

/// Simulated environmental sensor reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SensorReading {
    /// Temperature in tenths of a degree Celsius (e.g. `235` = `23.5°C`).
    pub temp_c_x10: i16,
    /// Relative humidity percentage (`0..=100`).
    pub humidity_pct: u8,
    /// Barometric pressure in hPa.
    pub pressure_hpa: u16,
}

/// Simulated Bluetooth Low Energy connection state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BleStatus {
    Connected {
        rssi_dbm: i8,
        device_name: &'static str,
    },
    Advertising,
    Disconnected,
    Unavailable,
}

/// Simulated battery fuel-gauge state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatteryStatus {
    /// State of charge (`0..=100`).
    pub percent: u8,
    /// Pack voltage in millivolts.
    pub voltage_mv: u16,
    /// Whether external charging power is present.
    pub charging: bool,
}

/// Combined snapshot of all preview device stubs for a single frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewDeviceSnapshot {
    pub scenario: PreviewScenario,
    pub sensor: PreviewValue<SensorReading>,
    pub ble: PreviewValue<BleStatus>,
    pub battery: PreviewValue<BatteryStatus>,
}

/// Explicit host-only provider of stubbed device services for designer previews.
///
/// Never opens serial ports, enumerates BLE adapters, or accesses the network.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreviewDeviceProvider {
    scenario: PreviewScenario,
}

impl PreviewDeviceProvider {
    /// Creates a provider pinned to `scenario`.
    #[inline]
    pub const fn new(scenario: PreviewScenario) -> Self {
        Self { scenario }
    }

    /// Returns the currently active preview scenario.
    #[inline]
    pub const fn scenario(&self) -> PreviewScenario {
        self.scenario
    }

    /// Switches the active preview scenario.
    #[inline]
    pub fn set_scenario(&mut self, scenario: PreviewScenario) {
        self.scenario = scenario;
    }

    /// Returns a stubbed sensor reading with traceable source metadata.
    pub const fn sensor(&self) -> PreviewValue<SensorReading> {
        const PROVIDER: &str = "host::preview_stub::sensor";
        match self.scenario {
            PreviewScenario::Normal => PreviewValue {
                value: Ok(SensorReading {
                    temp_c_x10: 235,
                    humidity_pct: 48,
                    pressure_hpa: 1013,
                }),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "room ambient sample"),
            },
            PreviewScenario::Offline => PreviewValue {
                value: Err(PreviewError::Offline),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "no device attached"),
            },
            PreviewScenario::Boundary => PreviewValue {
                value: Ok(SensorReading {
                    temp_c_x10: -400,
                    humidity_pct: 100,
                    pressure_hpa: 1100,
                }),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "extreme cold/humidity"),
            },
            PreviewScenario::Fault => PreviewValue {
                value: Err(PreviewError::SensorTimeout),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "injected timeout"),
            },
        }
    }

    /// Returns a stubbed BLE status with traceable source metadata.
    pub const fn ble(&self) -> PreviewValue<BleStatus> {
        const PROVIDER: &str = "host::preview_stub::ble";
        match self.scenario {
            PreviewScenario::Normal => PreviewValue {
                value: Ok(BleStatus::Connected {
                    rssi_dbm: -58,
                    device_name: "RavomIO-Stub",
                }),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "connected stub peer"),
            },
            PreviewScenario::Offline => PreviewValue {
                value: Ok(BleStatus::Unavailable),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "radio offline"),
            },
            PreviewScenario::Boundary => PreviewValue {
                value: Ok(BleStatus::Connected {
                    rssi_dbm: -100,
                    device_name: "RavomIO-WeakSignal",
                }),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "weak RSSI boundary"),
            },
            PreviewScenario::Fault => PreviewValue {
                value: Err(PreviewError::BleRadioError),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "injected radio fault"),
            },
        }
    }

    /// Returns a stubbed battery status with traceable source metadata.
    pub const fn battery(&self) -> PreviewValue<BatteryStatus> {
        const PROVIDER: &str = "host::preview_stub::battery";
        match self.scenario {
            PreviewScenario::Normal => PreviewValue {
                value: Ok(BatteryStatus {
                    percent: 78,
                    voltage_mv: 3980,
                    charging: false,
                }),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "nominal discharge"),
            },
            PreviewScenario::Offline => PreviewValue {
                value: Err(PreviewError::Offline),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "gauge offline"),
            },
            PreviewScenario::Boundary => PreviewValue {
                value: Ok(BatteryStatus {
                    percent: 0,
                    voltage_mv: 3300,
                    charging: false,
                }),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "empty cutoff"),
            },
            PreviewScenario::Fault => PreviewValue {
                value: Err(PreviewError::BatteryReadError),
                source: PreviewSource::simulated(PROVIDER, self.scenario, "injected gauge fault"),
            },
        }
    }

    /// Captures all stubbed device readings for the current scenario.
    pub const fn snapshot(&self) -> PreviewDeviceSnapshot {
        PreviewDeviceSnapshot {
            scenario: self.scenario,
            sensor: self.sensor(),
            ble: self.ble(),
            battery: self.battery(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_provider_is_normal_and_traceable() {
        let provider = PreviewDeviceProvider::default();
        assert_eq!(provider.scenario(), PreviewScenario::Normal);

        let snap = provider.snapshot();
        assert_eq!(snap.scenario, PreviewScenario::Normal);
        assert!(snap.sensor.source.is_simulated);
        assert!(snap.ble.source.is_simulated);
        assert!(snap.battery.source.is_simulated);
        assert_eq!(snap.sensor.source.provider, "host::preview_stub::sensor");
        assert_eq!(snap.ble.source.provider, "host::preview_stub::ble");
        assert_eq!(snap.battery.source.provider, "host::preview_stub::battery");
        assert!(snap.sensor.value.is_ok());
        assert!(snap.ble.value.is_ok());
        assert!(snap.battery.value.is_ok());
    }

    #[test]
    fn offline_scenario_reports_unavailable_without_hardware() {
        let provider = PreviewDeviceProvider::new(PreviewScenario::Offline);
        let snap = provider.snapshot();

        assert_eq!(snap.sensor.value, Err(PreviewError::Offline));
        assert_eq!(snap.ble.value, Ok(BleStatus::Unavailable));
        assert_eq!(snap.battery.value, Err(PreviewError::Offline));
        assert_eq!(snap.sensor.source.scenario, PreviewScenario::Offline);
    }

    #[test]
    fn boundary_scenario_exposes_extreme_values() {
        let provider = PreviewDeviceProvider::new(PreviewScenario::Boundary);
        let snap = provider.snapshot();

        let sensor = snap.sensor.value.expect("boundary sensor value");
        assert_eq!(sensor.temp_c_x10, -400);
        assert_eq!(sensor.humidity_pct, 100);

        let ble = snap.ble.value.expect("boundary ble value");
        assert!(matches!(ble, BleStatus::Connected { rssi_dbm: -100, .. }));

        let battery = snap.battery.value.expect("boundary battery value");
        assert_eq!(battery.percent, 0);
        assert_eq!(battery.voltage_mv, 3300);
    }

    #[test]
    fn fault_scenario_triggers_error_messages() {
        let mut provider = PreviewDeviceProvider::default();
        provider.set_scenario(PreviewScenario::Fault);
        let snap = provider.snapshot();

        assert_eq!(snap.sensor.value.unwrap_err().message(), "Sensor timeout");
        assert_eq!(snap.ble.value.unwrap_err().message(), "BLE radio error");
        assert_eq!(
            snap.battery.value.unwrap_err().message(),
            "Battery read failed"
        );
    }

    #[test]
    fn scenario_cycle_wraps_back_to_normal() {
        let mut s = PreviewScenario::Normal;
        assert_eq!(s.as_str(), "normal");
        s = s.next();
        assert_eq!(s, PreviewScenario::Offline);
        s = s.next();
        assert_eq!(s, PreviewScenario::Boundary);
        s = s.next();
        assert_eq!(s, PreviewScenario::Fault);
        s = s.next();
        assert_eq!(s, PreviewScenario::Normal);
    }
}
