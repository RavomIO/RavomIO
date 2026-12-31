use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt};

use crate::BOARD;

/// Logical function assigned to a physical GPIO pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinRole {
    DisplaySck,
    DisplayMosi,
    DisplayCs,
    DisplayDc,
    DisplayRst,
    Backlight,
    TouchSck,
    TouchMosi,
    TouchMiso,
    TouchCs,
    TouchIrq,
    Button,
}

impl PinRole {
    pub const fn label(self) -> &'static str {
        match self {
            Self::DisplaySck => "display_sck",
            Self::DisplayMosi => "display_mosi",
            Self::DisplayCs => "display_cs",
            Self::DisplayDc => "display_dc",
            Self::DisplayRst => "display_rst",
            Self::Backlight => "backlight",
            Self::TouchSck => "touch_sck",
            Self::TouchMosi => "touch_mosi",
            Self::TouchMiso => "touch_miso",
            Self::TouchCs => "touch_cs",
            Self::TouchIrq => "touch_irq",
            Self::Button => "button",
        }
    }

    /// Bus signal class when a pin can legally be shared across peripherals.
    pub const fn shared_bus_signal(self) -> Option<BusSignal> {
        match self {
            Self::DisplaySck | Self::TouchSck => Some(BusSignal::SpiSck),
            Self::DisplayMosi | Self::TouchMosi => Some(BusSignal::SpiMosi),
            Self::TouchMiso => Some(BusSignal::SpiMiso),
            Self::DisplayCs
            | Self::DisplayDc
            | Self::DisplayRst
            | Self::Backlight
            | Self::TouchCs
            | Self::TouchIrq
            | Self::Button => None,
        }
    }
}

impl fmt::Display for PinRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Shared bus signal kind that multiple peripherals may legally connect to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusSignal {
    SpiSck,
    SpiMosi,
    SpiMiso,
}

/// Provenance of a resolved pin assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinSource {
    BoardDefault(&'static str),
    ProjectOverride,
}

impl fmt::Display for PinSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BoardDefault(board) => write!(f, "board default ({board})"),
            Self::ProjectOverride => f.write_str("project override (mio.toml [pins])"),
        }
    }
}

/// Single resolved wiring entry with provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinEntry {
    pub role: PinRole,
    pub pin: String,
    pub source: PinSource,
}

/// Optional per-project pin overrides declared in `mio.toml` (`[pins]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PinOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_sck: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_mosi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_cs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_dc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_rst: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlight: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch_sck: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch_mosi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch_miso: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch_cs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub touch_irq: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub button: Option<String>,
}

impl PinOverrides {
    pub fn get(&self, role: PinRole) -> Option<&str> {
        match role {
            PinRole::DisplaySck => self.display_sck.as_deref(),
            PinRole::DisplayMosi => self.display_mosi.as_deref(),
            PinRole::DisplayCs => self.display_cs.as_deref(),
            PinRole::DisplayDc => self.display_dc.as_deref(),
            PinRole::DisplayRst => self.display_rst.as_deref(),
            PinRole::Backlight => self.backlight.as_deref(),
            PinRole::TouchSck => self.touch_sck.as_deref(),
            PinRole::TouchMosi => self.touch_mosi.as_deref(),
            PinRole::TouchMiso => self.touch_miso.as_deref(),
            PinRole::TouchCs => self.touch_cs.as_deref(),
            PinRole::TouchIrq => self.touch_irq.as_deref(),
            PinRole::Button => self.button.as_deref(),
        }
    }
}

/// Default board pinout and reserved pins for a supported target board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardPinMap {
    pub board: &'static str,
    pub defaults: &'static [(PinRole, &'static str)],
    pub reserved: &'static [(&'static str, &'static str)],
}

const ESP32_C3_DEFAULTS: &[(PinRole, &str)] = &[
    (PinRole::DisplaySck, "GPIO6"),
    (PinRole::DisplayMosi, "GPIO7"),
    (PinRole::DisplayCs, "GPIO10"),
    (PinRole::DisplayDc, "GPIO2"),
    (PinRole::DisplayRst, "GPIO3"),
    (PinRole::Backlight, "GPIO8"),
    (PinRole::TouchSck, "GPIO6"),
    (PinRole::TouchMosi, "GPIO7"),
    (PinRole::TouchMiso, "GPIO5"),
    (PinRole::TouchCs, "GPIO4"),
    (PinRole::TouchIrq, "GPIO1"),
    (PinRole::Button, "GPIO9"),
];

const ESP32_C3_RESERVED: &[(&str, &str)] = &[
    ("GPIO11", "VDD_SPI flash power"),
    ("GPIO12", "SPI flash HD"),
    ("GPIO13", "SPI flash WP"),
    ("GPIO14", "SPI flash CS0"),
    ("GPIO15", "SPI flash CLK"),
    ("GPIO16", "SPI flash D"),
    ("GPIO17", "SPI flash Q"),
    ("GPIO18", "USB D-"),
    ("GPIO19", "USB D+"),
];

impl BoardPinMap {
    pub fn for_board(board: &str) -> Option<Self> {
        if board == BOARD {
            Some(Self {
                board: BOARD,
                defaults: ESP32_C3_DEFAULTS,
                reserved: ESP32_C3_RESERVED,
            })
        } else {
            None
        }
    }

    pub fn reserved_reason(&self, pin: &str) -> Option<&'static str> {
        self.reserved
            .iter()
            .find(|(p, _)| *p == pin)
            .map(|(_, reason)| *reason)
    }
}

/// Resolved wiring table after applying optional project overrides onto board defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinTable {
    pub board: String,
    pub entries: Vec<PinEntry>,
}

impl PinTable {
    pub fn resolve(board: &BoardPinMap, overrides: Option<&PinOverrides>) -> Result<Self> {
        let mut entries = Vec::with_capacity(board.defaults.len());
        for &(role, default_pin) in board.defaults {
            let (pin, source) = match overrides.and_then(|o| o.get(role)) {
                Some(override_pin) => {
                    ensure!(
                        !override_pin.trim().is_empty(),
                        "pin override for `{role}` must not be empty"
                    );
                    (override_pin.trim().to_owned(), PinSource::ProjectOverride)
                }
                None => (default_pin.to_owned(), PinSource::BoardDefault(board.board)),
            };
            entries.push(PinEntry { role, pin, source });
        }

        let table = Self {
            board: board.board.to_owned(),
            entries,
        };
        table.validate(board)?;
        Ok(table)
    }

    pub fn get(&self, role: PinRole) -> Option<&PinEntry> {
        self.entries.iter().find(|e| e.role == role)
    }

    pub fn validate(&self, board: &BoardPinMap) -> Result<()> {
        let mut by_pin: BTreeMap<&str, Vec<&PinEntry>> = BTreeMap::new();
        for entry in &self.entries {
            if let Some(reason) = board.reserved_reason(&entry.pin) {
                bail!(
                    "pin `{}` assigned to `{}` (from {}) is reserved on `{}`: {reason}",
                    entry.pin,
                    entry.role,
                    entry.source,
                    board.board
                );
            }
            by_pin.entry(entry.pin.as_str()).or_default().push(entry);
        }

        for (pin, occupants) in by_pin {
            if occupants.len() < 2 {
                continue;
            }
            let first = occupants[0];
            for other in &occupants[1..] {
                let legal_shared = first.role.shared_bus_signal().is_some()
                    && first.role.shared_bus_signal() == other.role.shared_bus_signal();
                if !legal_shared {
                    bail!(
                        "pin conflict on `{pin}`: `{}` (from {}) conflicts with `{}` (from {})",
                        first.role,
                        first.source,
                        other.role,
                        other.source
                    );
                }
            }
        }
        Ok(())
    }

    pub fn format_table(&self) -> String {
        let mut out = format!("Board: {}\n", self.board);
        for entry in &self.entries {
            out.push_str(&format!(
                "{:<14} {:<8} {}\n",
                entry.role.label(),
                entry.pin,
                entry.source
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Project;

    #[test]
    fn default_board_pin_table_is_valid_and_unchanged() {
        let board = BoardPinMap::for_board(BOARD).unwrap();
        let table = PinTable::resolve(&board, None).unwrap();
        assert_eq!(table.entries.len(), ESP32_C3_DEFAULTS.len());
        assert_eq!(table.get(PinRole::DisplaySck).unwrap().pin, "GPIO6");
        assert_eq!(
            table.get(PinRole::DisplaySck).unwrap().source,
            PinSource::BoardDefault(BOARD)
        );
        // Legal shared SPI bus on default template
        assert_eq!(table.get(PinRole::TouchSck).unwrap().pin, "GPIO6");
        assert_eq!(table.get(PinRole::TouchMosi).unwrap().pin, "GPIO7");
        assert!(table.format_table().contains("board default"));
    }

    #[test]
    fn conflict_between_two_outputs_reports_both_sources() {
        let toml = r#"
board = "esp32-c3-devkitm-1"
monitor_baud = 115200

[pins]
backlight = "GPIO10"
"#;
        let err = Project::from_toml_str(toml)
            .err()
            .expect("expected pin validation error");
        let msg = format!("{err:#}");
        assert!(msg.contains("GPIO10"), "got: {msg}");
        assert!(msg.contains("display_cs"), "got: {msg}");
        assert!(msg.contains("backlight"), "got: {msg}");
        assert!(msg.contains("board default (esp32-c3-devkitm-1)"), "got: {msg}");
        assert!(msg.contains("project override (mio.toml [pins])"), "got: {msg}");
    }

    #[test]
    fn legal_shared_spi_bus_override_is_allowed() {
        let toml = r#"
board = "esp32-c3-devkitm-1"
monitor_baud = 115200

[pins]
display_sck = "GPIO20"
touch_sck = "GPIO20"
"#;
        let project = Project::from_toml_str(toml).unwrap();
        let board = BoardPinMap::for_board(BOARD).unwrap();
        let table = PinTable::resolve(&board, project.pins.as_ref()).unwrap();
        assert_eq!(table.get(PinRole::DisplaySck).unwrap().pin, "GPIO20");
        assert_eq!(
            table.get(PinRole::DisplaySck).unwrap().source,
            PinSource::ProjectOverride
        );
        assert_eq!(table.get(PinRole::TouchSck).unwrap().pin, "GPIO20");
        assert_eq!(
            table.get(PinRole::TouchSck).unwrap().source,
            PinSource::ProjectOverride
        );
    }

    #[test]
    fn reserved_pin_override_is_rejected_with_reason() {
        let toml = r#"
board = "esp32-c3-devkitm-1"
monitor_baud = 115200

[pins]
backlight = "GPIO18"
"#;
        let err = Project::from_toml_str(toml)
            .err()
            .expect("expected pin validation error");
        let msg = format!("{err:#}");
        assert!(msg.contains("GPIO18"), "got: {msg}");
        assert!(msg.contains("USB D-"), "got: {msg}");
        assert!(msg.contains("project override (mio.toml [pins])"), "got: {msg}");
    }

    #[test]
    fn removing_override_falls_back_to_board_default() {
        let board = BoardPinMap::for_board(BOARD).unwrap();
        let overrides = PinOverrides {
            backlight: Some("GPIO20".into()),
            ..Default::default()
        };
        let overridden = PinTable::resolve(&board, Some(&overrides)).unwrap();
        assert_eq!(overridden.get(PinRole::Backlight).unwrap().pin, "GPIO20");
        assert_eq!(
            overridden.get(PinRole::Backlight).unwrap().source,
            PinSource::ProjectOverride
        );

        let reverted = PinTable::resolve(&board, None).unwrap();
        assert_eq!(reverted.get(PinRole::Backlight).unwrap().pin, "GPIO8");
        assert_eq!(
            reverted.get(PinRole::Backlight).unwrap().source,
            PinSource::BoardDefault(BOARD)
        );
    }
}
