//! Host-side semantic UI test driver for role/name lookup, clicking, and bounded `settle`.
//!
//! Keeps MCU paths (`ravomio-ui`) `no_std` and zero-heap by living purely in `ravomio-host`.
//! Distinguishes immediate redraw requests from future timers (such as a delayed spinner),
//! and reports offending control names when `settle` hits its virtual frame or time limit.

use std::fmt;

use ravomio_ui::IRect;
use ravomio_ui::pal::PalEvent;

use crate::OsPal;

/// Semantic role of a control in an accessibility snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlRole {
    Button,
    Toggle,
    Slider,
    ListItem,
    Spinner,
    Label,
}

/// Snapshot entry for a single control produced after a frame render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlNode {
    pub role: ControlRole,
    pub name: String,
    pub bounds: IRect,
    pub enabled: bool,
    pub visible: bool,
}

impl ControlNode {
    pub fn new(role: ControlRole, name: impl Into<String>, bounds: IRect) -> Self {
        Self {
            role,
            name: name.into(),
            bounds,
            enabled: true,
            visible: true,
        }
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    /// Center point of the control bounds.
    pub fn center(&self) -> (i32, i32) {
        (
            self.bounds.x0 + self.bounds.width() / 2,
            self.bounds.y0 + self.bounds.height() / 2,
        )
    }
}

/// Per-frame output reported by an app running under [`A11yDriver`].
#[derive(Debug, Clone, Default)]
pub struct FrameReport {
    /// Controls exposed by this frame.
    pub nodes: Vec<ControlNode>,
    /// True when the UI requests an immediate next frame (e.g. active finite or infinite animation).
    pub request_redraw: bool,
    /// Optional delay in virtual milliseconds until the next timer/spinner tick.
    /// Does not block [`A11yDriver::settle`].
    pub next_timer_ms: Option<u32>,
    /// Names of controls still requesting immediate redraws (used for diagnostics on timeout).
    pub active_controls: Vec<String>,
}

/// Diagnostic error returned when finding or clicking a control fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindError {
    NotFound {
        role: ControlRole,
        name: String,
    },
    Ambiguous {
        role: ControlRole,
        name: String,
        count: usize,
    },
    Hidden {
        role: ControlRole,
        name: String,
    },
    Disabled {
        role: ControlRole,
        name: String,
    },
}

impl fmt::Display for FindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FindError::NotFound { role, name } => {
                write!(f, "control not found: role={role:?} name={name:?}")
            }
            FindError::Ambiguous { role, name, count } => {
                write!(
                    f,
                    "ambiguous control: role={role:?} name={name:?} matched {count} visible controls"
                )
            }
            FindError::Hidden { role, name } => {
                write!(f, "control is hidden: role={role:?} name={name:?}")
            }
            FindError::Disabled { role, name } => {
                write!(f, "control is disabled: role={role:?} name={name:?}")
            }
        }
    }
}

impl std::error::Error for FindError {}

/// Outcome of a successful [`A11yDriver::settle`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleSummary {
    pub frames: u32,
    pub elapsed_ms: u32,
    pub next_timer_ms: Option<u32>,
}

/// Error returned when [`A11yDriver::settle`] exceeds its virtual frame or time limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleError {
    LimitExceeded {
        frames: u32,
        elapsed_ms: u32,
        active_controls: Vec<String>,
    },
}

impl fmt::Display for SettleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettleError::LimitExceeded {
                frames,
                elapsed_ms,
                active_controls,
            } => write!(
                f,
                "settle exceeded limit after {frames} frames ({elapsed_ms} ms); active controls: {active_controls:?}"
            ),
        }
    }
}

impl std::error::Error for SettleError {}

/// Configuration for bounded virtual-time settling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleConfig {
    /// Virtual step size in milliseconds per immediate frame.
    pub step_ms: u32,
    /// Maximum immediate frames to run before aborting.
    pub max_frames: u32,
    /// Maximum virtual milliseconds to advance before aborting.
    pub max_elapsed_ms: u32,
}

impl Default for SettleConfig {
    fn default() -> Self {
        Self {
            step_ms: 16,
            max_frames: 120,
            max_elapsed_ms: 2_000,
        }
    }
}

/// Deterministic host driver that operates an [`OsPal`] via semantic role/name queries.
pub struct A11yDriver {
    pal: OsPal,
    last_report: FrameReport,
}

impl A11yDriver {
    /// Creates a new driver backed by a deterministic virtual-clock [`OsPal`].
    pub fn new(width: i32, height: i32, initial_ms: u32) -> Self {
        Self {
            pal: OsPal::new_virtual(width, height, initial_ms),
            last_report: FrameReport::default(),
        }
    }

    pub fn pal(&self) -> &OsPal {
        &self.pal
    }

    pub fn pal_mut(&mut self) -> &mut OsPal {
        &mut self.pal
    }

    pub fn last_report(&self) -> &FrameReport {
        &self.last_report
    }

    /// Runs a single frame callback and stores the resulting accessibility snapshot.
    pub fn frame<F>(&mut self, mut render: F) -> &FrameReport
    where
        F: FnMut(&mut OsPal) -> FrameReport,
    {
        self.last_report = render(&mut self.pal);
        &self.last_report
    }

    /// Advances the virtual clock by `delta_ms` without running a frame.
    pub fn advance(&mut self, delta_ms: u32) {
        self.pal.advance_ms(delta_ms);
    }

    /// Finds a unique, visible, enabled control by role and exact name.
    pub fn find(&self, role: ControlRole, name: &str) -> Result<&ControlNode, FindError> {
        let mut all_matches = 0usize;
        let mut visible_matches: Vec<&ControlNode> = Vec::new();
        let mut hidden_matches = 0usize;

        for node in &self.last_report.nodes {
            if node.role == role && node.name == name {
                all_matches += 1;
                if node.visible && !node.bounds.is_empty() {
                    visible_matches.push(node);
                } else {
                    hidden_matches += 1;
                }
            }
        }

        if all_matches == 0 {
            return Err(FindError::NotFound {
                role,
                name: name.to_string(),
            });
        }
        if visible_matches.is_empty() && hidden_matches > 0 {
            return Err(FindError::Hidden {
                role,
                name: name.to_string(),
            });
        }
        if visible_matches.len() > 1 {
            return Err(FindError::Ambiguous {
                role,
                name: name.to_string(),
                count: visible_matches.len(),
            });
        }
        let target = visible_matches[0];
        if !target.enabled {
            return Err(FindError::Disabled {
                role,
                name: name.to_string(),
            });
        }
        Ok(target)
    }

    /// Looks up a control by `(role, name)` and queues a pointer click (`PointerDown` + `PointerUp`) at its center.
    pub fn click(&mut self, role: ControlRole, name: &str) -> Result<(i32, i32), FindError> {
        let center = self.find(role, name)?.center();
        self.pal.push_event(PalEvent::PointerDown {
            x: center.0,
            y: center.1,
        });
        self.pal.push_event(PalEvent::PointerUp {
            x: center.0,
            y: center.1,
        });
        Ok(center)
    }

    /// Runs immediate frames until `request_redraw == false` or `config` limits are exceeded.
    ///
    /// Future timers (`next_timer_ms: Some(_)`) do not prevent settling.
    pub fn settle<F>(
        &mut self,
        config: SettleConfig,
        mut render: F,
    ) -> Result<SettleSummary, SettleError>
    where
        F: FnMut(&mut OsPal) -> FrameReport,
    {
        let mut frames = 0u32;
        let mut elapsed_ms = 0u32;

        loop {
            let report = render(&mut self.pal);
            let request_redraw = report.request_redraw;
            let next_timer_ms = report.next_timer_ms;
            let active_controls = report.active_controls.clone();
            self.last_report = report;
            frames += 1;

            if !request_redraw {
                return Ok(SettleSummary {
                    frames,
                    elapsed_ms,
                    next_timer_ms,
                });
            }

            if frames >= config.max_frames
                || elapsed_ms.saturating_add(config.step_ms) > config.max_elapsed_ms
            {
                return Err(SettleError::LimitExceeded {
                    frames,
                    elapsed_ms,
                    active_controls,
                });
            }

            self.pal.advance_ms(config.step_ms);
            elapsed_ms = elapsed_ms.saturating_add(config.step_ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravomio_ui::pal::Pal;

    fn run_settings_script(width: i32, height: i32) -> bool {
        let mut driver = A11yDriver::new(width, height, 0);
        let mut dark_mode = false;

        let render = |pal: &mut OsPal, dark_mode: &mut bool| -> FrameReport {
            let bounds = pal.screen_bounds();
            let btn_rect = IRect::new(8, bounds.height() / 2 - 12, bounds.width() - 16, 24);
            while let Ok(Some(ev)) = pal.poll_event() {
                if let PalEvent::PointerUp { x, y } = ev
                    && btn_rect.contains(x, y)
                {
                    *dark_mode = !*dark_mode;
                }
            }
            FrameReport {
                nodes: vec![ControlNode::new(
                    ControlRole::Toggle,
                    "Dark Mode",
                    btn_rect,
                )],
                request_redraw: false,
                next_timer_ms: None,
                active_controls: Vec::new(),
            }
        };

        driver.frame(|pal| render(pal, &mut dark_mode));
        driver.click(ControlRole::Toggle, "Dark Mode").unwrap();
        driver
            .settle(SettleConfig::default(), |pal| render(pal, &mut dark_mode))
            .unwrap();
        dark_mode
    }

    #[test]
    fn same_script_works_across_two_screen_sizes() {
        assert!(run_settings_script(128, 64));
        assert!(run_settings_script(320, 240));
    }

    #[test]
    fn diagnostics_for_missing_duplicate_hidden_and_disabled() {
        let mut driver = A11yDriver::new(128, 64, 0);
        driver.frame(|_| FrameReport {
            nodes: vec![
                ControlNode::new(ControlRole::Button, "Dup", IRect::new(0, 0, 20, 10)),
                ControlNode::new(ControlRole::Button, "Dup", IRect::new(30, 0, 20, 10)),
                ControlNode::new(ControlRole::Button, "Hidden", IRect::new(0, 20, 20, 10))
                    .with_visible(false),
                ControlNode::new(ControlRole::Button, "Disabled", IRect::new(0, 40, 20, 10))
                    .with_enabled(false),
            ],
            ..FrameReport::default()
        });

        assert!(matches!(
            driver.find(ControlRole::Button, "Nope"),
            Err(FindError::NotFound { .. })
        ));
        assert!(matches!(
            driver.find(ControlRole::Button, "Dup"),
            Err(FindError::Ambiguous { count: 2, .. })
        ));
        assert!(matches!(
            driver.find(ControlRole::Button, "Hidden"),
            Err(FindError::Hidden { .. })
        ));
        assert!(matches!(
            driver.find(ControlRole::Button, "Disabled"),
            Err(FindError::Disabled { .. })
        ));
    }

    #[test]
    fn settle_finishes_finite_animation_and_ignores_future_timer() {
        let mut driver = A11yDriver::new(128, 64, 0);
        let mut remaining_frames = 3u32;

        let summary = driver
            .settle(
                SettleConfig {
                    step_ms: 20,
                    max_frames: 10,
                    max_elapsed_ms: 500,
                },
                |_| {
                    let request_redraw = remaining_frames > 0;
                    remaining_frames = remaining_frames.saturating_sub(1);
                    FrameReport {
                        nodes: vec![ControlNode::new(
                            ControlRole::Spinner,
                            "Sync",
                            IRect::new(0, 0, 16, 16),
                        )],
                        request_redraw,
                        next_timer_ms: Some(100),
                        active_controls: if request_redraw {
                            vec!["FadePanel".to_string()]
                        } else {
                            Vec::new()
                        },
                    }
                },
            )
            .unwrap();

        assert_eq!(summary.frames, 4);
        assert_eq!(summary.elapsed_ms, 60);
        assert_eq!(summary.next_timer_ms, Some(100));
    }

    #[test]
    fn settle_aborts_infinite_redraw_and_reports_active_controls() {
        let mut driver = A11yDriver::new(128, 64, 0);
        let err = driver
            .settle(
                SettleConfig {
                    step_ms: 25,
                    max_frames: 10,
                    max_elapsed_ms: 100,
                },
                |_| FrameReport {
                    request_redraw: true,
                    active_controls: vec!["InfiniteMarquee".to_string()],
                    ..FrameReport::default()
                },
            )
            .unwrap_err();

        match err {
            SettleError::LimitExceeded {
                frames,
                elapsed_ms,
                active_controls,
            } => {
                assert_eq!(frames, 5);
                assert_eq!(elapsed_ms, 100);
                assert_eq!(active_controls, vec!["InfiniteMarquee".to_string()]);
            }
        }
    }
}
