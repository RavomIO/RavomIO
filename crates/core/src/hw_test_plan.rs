//! Read-only hardware test selection planner (Twister-inspired).
//!
//! Evaluates test scenarios against target board capabilities, attached fixtures,
//! and explicit authorization so missing hardware is never reported as passed.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Physical fixture or peripheral required by a bench/test scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fixture {
    TePin,
    OpticalSensor,
    SerialPort,
    DisplaySt7789,
    DisplayOled,
}

impl Fixture {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TePin => "te-pin",
            Self::OpticalSensor => "optical-sensor",
            Self::SerialPort => "serial-port",
            Self::DisplaySt7789 => "display-st7789",
            Self::DisplayOled => "display-oled",
        }
    }
}

/// Capabilities and attachment state for a target board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardProfile {
    pub board: String,
    pub fixtures: BTreeSet<Fixture>,
    /// Whether this board supports real hardware execution (false for emulator-only targets).
    pub supports_hw_run: bool,
    /// Whether the physical device is currently attached.
    pub device_present: bool,
    /// Whether real hardware execution has been explicitly authorized.
    pub authorized: bool,
}

impl BoardProfile {
    /// Returns the three reference board profiles used in RavomIO.
    pub fn known_three() -> Vec<Self> {
        vec![
            Self {
                board: crate::BOARD.to_owned(),
                fixtures: BTreeSet::from([
                    Fixture::SerialPort,
                    Fixture::DisplaySt7789,
                    Fixture::TePin,
                ]),
                supports_hw_run: true,
                device_present: false,
                authorized: false,
            },
            Self {
                board: "stm32c532-oled".to_owned(),
                fixtures: BTreeSet::from([Fixture::SerialPort, Fixture::DisplayOled]),
                supports_hw_run: true,
                device_present: false,
                authorized: false,
            },
            Self {
                board: "qemu-rv32".to_owned(),
                fixtures: BTreeSet::from([Fixture::SerialPort]),
                supports_hw_run: false,
                device_present: false,
                authorized: false,
            },
        ]
    }
}

/// Test or bench scenario with explicit fixture and board requirements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestScenario {
    pub id: String,
    pub requires_hw_run: bool,
    pub required_fixtures: BTreeSet<Fixture>,
    /// Empty means all boards can build this scenario.
    pub build_supported_boards: BTreeSet<String>,
}

/// Planner outcome for a `(board, scenario)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum PlanDecision {
    Runnable,
    BuildOnly,
    MissingFixture { missing: Vec<Fixture> },
    Unsupported,
}

/// Execution status in a read-only plan. Never marks a missing device as passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntryStatus {
    Planned,
    BuildOnly,
    Skipped,
}

/// Single evaluated entry in a read-only run plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub scenario_id: String,
    pub board: String,
    pub decision: PlanDecision,
    pub status: EntryStatus,
    pub reason: String,
}

/// Reproducible filter criteria exported alongside the generated plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterCriteria {
    pub boards: Vec<String>,
    pub scenarios: Vec<String>,
    pub required_fixtures: Vec<Fixture>,
    pub allow_hw_execution: bool,
}

impl FilterCriteria {
    /// Returns a normalized copy with sorted, deduplicated fields for reproducible output.
    pub fn normalized(&self) -> Self {
        let boards: BTreeSet<String> = self.boards.iter().cloned().collect();
        let scenarios: BTreeSet<String> = self.scenarios.iter().cloned().collect();
        let required_fixtures: BTreeSet<Fixture> = self.required_fixtures.iter().copied().collect();
        Self {
            boards: boards.into_iter().collect(),
            scenarios: scenarios.into_iter().collect(),
            required_fixtures: required_fixtures.into_iter().collect(),
            allow_hw_execution: self.allow_hw_execution,
        }
    }
}

/// Read-only run plan containing reproducible filter criteria and per-board decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPlan {
    pub read_only: bool,
    pub criteria: FilterCriteria,
    pub entries: Vec<PlanEntry>,
}

impl RunPlan {
    /// Serializes the plan as pretty TOML for reproducible inspection or archiving.
    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }
}

/// Evaluates `scenarios` against `boards` using `criteria` and returns a read-only plan.
pub fn build_plan(
    boards: &[BoardProfile],
    scenarios: &[TestScenario],
    criteria: &FilterCriteria,
) -> RunPlan {
    let norm = criteria.normalized();
    let board_filter: BTreeSet<&str> = norm.boards.iter().map(String::as_str).collect();
    let scenario_filter: BTreeSet<&str> = norm.scenarios.iter().map(String::as_str).collect();
    let extra_fixtures: BTreeSet<Fixture> = norm.required_fixtures.iter().copied().collect();

    let mut entries = Vec::new();
    for board in boards {
        if !board_filter.is_empty() && !board_filter.contains(board.board.as_str()) {
            continue;
        }
        for scenario in scenarios {
            if !scenario_filter.is_empty() && !scenario_filter.contains(scenario.id.as_str()) {
                continue;
            }
            entries.push(evaluate_pair(board, scenario, &extra_fixtures, &norm));
        }
    }

    RunPlan {
        read_only: true,
        criteria: norm,
        entries,
    }
}

fn evaluate_pair(
    board: &BoardProfile,
    scenario: &TestScenario,
    extra_fixtures: &BTreeSet<Fixture>,
    criteria: &FilterCriteria,
) -> PlanEntry {
    if !scenario.build_supported_boards.is_empty()
        && !scenario.build_supported_boards.contains(&board.board)
    {
        return PlanEntry {
            scenario_id: scenario.id.clone(),
            board: board.board.clone(),
            decision: PlanDecision::Unsupported,
            status: EntryStatus::Skipped,
            reason: format!("board `{}` is not supported by scenario `{}`", board.board, scenario.id),
        };
    }

    let missing: Vec<Fixture> = scenario
        .required_fixtures
        .union(extra_fixtures)
        .filter(|f| !board.fixtures.contains(f))
        .copied()
        .collect();
    if !missing.is_empty() {
        let names: Vec<&str> = missing.iter().map(|f| f.as_str()).collect();
        return PlanEntry {
            scenario_id: scenario.id.clone(),
            board: board.board.clone(),
            decision: PlanDecision::MissingFixture { missing },
            status: EntryStatus::Skipped,
            reason: format!(
                "missing required fixture(s): {} on board `{}`",
                names.join(", "),
                board.board
            ),
        };
    }

    if !scenario.requires_hw_run {
        return PlanEntry {
            scenario_id: scenario.id.clone(),
            board: board.board.clone(),
            decision: PlanDecision::BuildOnly,
            status: EntryStatus::BuildOnly,
            reason: format!("scenario `{}` is build-only", scenario.id),
        };
    }

    if !board.supports_hw_run {
        return PlanEntry {
            scenario_id: scenario.id.clone(),
            board: board.board.clone(),
            decision: PlanDecision::BuildOnly,
            status: EntryStatus::BuildOnly,
            reason: format!("board `{}` does not support real hardware execution", board.board),
        };
    }

    if !board.device_present {
        return PlanEntry {
            scenario_id: scenario.id.clone(),
            board: board.board.clone(),
            decision: PlanDecision::BuildOnly,
            status: EntryStatus::Skipped,
            reason: format!(
                "device `{}` is not attached; build-only (never marked passed)",
                board.board
            ),
        };
    }

    if !board.authorized || !criteria.allow_hw_execution {
        return PlanEntry {
            scenario_id: scenario.id.clone(),
            board: board.board.clone(),
            decision: PlanDecision::BuildOnly,
            status: EntryStatus::Skipped,
            reason: format!(
                "hardware execution on `{}` requires explicit authorization",
                board.board
            ),
        };
    }

    PlanEntry {
        scenario_id: scenario.id.clone(),
        board: board.board.clone(),
        decision: PlanDecision::Runnable,
        status: EntryStatus::Planned,
        reason: format!("board `{}` meets all fixtures and authorization", board.board),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_three_boards_with_distinct_reasons() {
        let mut boards = BoardProfile::known_three();
        // Attach and authorize esp32-c3-devkitm-1 only
        boards[0].device_present = true;
        boards[0].authorized = true;

        let scenarios = vec![TestScenario {
            id: "te-vsync-bench".to_owned(),
            requires_hw_run: true,
            required_fixtures: BTreeSet::from([Fixture::TePin, Fixture::SerialPort]),
            build_supported_boards: BTreeSet::from([
                crate::BOARD.to_owned(),
                "stm32c532-oled".to_owned(),
            ]),
        }];

        let criteria = FilterCriteria {
            allow_hw_execution: true,
            ..Default::default()
        };

        let plan = build_plan(&boards, &scenarios, &criteria);
        assert!(plan.read_only);
        assert_eq!(plan.entries.len(), 3);

        assert_eq!(plan.entries[0].decision, PlanDecision::Runnable);
        assert_eq!(plan.entries[0].status, EntryStatus::Planned);

        assert_eq!(
            plan.entries[1].decision,
            PlanDecision::MissingFixture {
                missing: vec![Fixture::TePin]
            }
        );
        assert_eq!(plan.entries[1].status, EntryStatus::Skipped);
        assert!(plan.entries[1].reason.contains("te-pin"));

        assert_eq!(plan.entries[2].decision, PlanDecision::Unsupported);
        assert_eq!(plan.entries[2].status, EntryStatus::Skipped);
    }

    #[test]
    fn missing_device_is_never_marked_passed_and_exports_reproducible_criteria() {
        let boards = BoardProfile::known_three();
        let scenarios = vec![TestScenario {
            id: "serial-smoke".to_owned(),
            requires_hw_run: true,
            required_fixtures: BTreeSet::from([Fixture::SerialPort]),
            build_supported_boards: BTreeSet::new(),
        }];

        let c1 = FilterCriteria {
            boards: vec!["stm32c532-oled".into(), crate::BOARD.into(), "stm32c532-oled".into()],
            scenarios: vec!["serial-smoke".into()],
            required_fixtures: vec![Fixture::SerialPort],
            allow_hw_execution: false,
        };
        let c2 = FilterCriteria {
            boards: vec![crate::BOARD.into(), "stm32c532-oled".into()],
            scenarios: vec!["serial-smoke".into()],
            required_fixtures: vec![Fixture::SerialPort, Fixture::SerialPort],
            allow_hw_execution: false,
        };

        let p1 = build_plan(&boards, &scenarios, &c1);
        let p2 = build_plan(&boards, &scenarios, &c2);

        assert_eq!(p1.to_toml().unwrap(), p2.to_toml().unwrap());
        for entry in &p1.entries {
            assert_eq!(entry.decision, PlanDecision::BuildOnly);
            assert_eq!(entry.status, EntryStatus::Skipped);
            assert!(entry.reason.contains("not attached"));
        }
    }
}
