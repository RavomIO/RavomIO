//! Policy-driven handling of periodic events missed during light sleep.
//!
//! Inspired by `esp_timer`'s skip-unhandled-events behavior, this module lets each
//! periodic task declare how accumulated periods across a sleep window should be
//! delivered on wake:
//! - [`MissedTickPolicy::CoalesceLatest`]: collapse all missed periods into a single
//!   latest-state delivery (ideal for UI refresh hints).
//! - [`MissedTickPolicy::CarryCount`]: deliver once with the exact count of elapsed
//!   periods (ideal for counters and accumulators).
//! - [`MissedTickPolicy::CatchUp`]: deliver at most `max_per_wake` ticks in one wake
//!   round and leave any remainder for subsequent rounds.
//!
//! This module is intentionally decoupled from animation interpolation and sleep-depth
//! selection.

/// Policy describing how a periodic task handles periods missed while asleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum MissedTickPolicy {
    /// Collapse missed periods into a single latest-state notification.
    CoalesceLatest,
    /// Deliver once while carrying the exact number of elapsed periods.
    CarryCount,
    /// Deliver at most `max_per_wake` periods per wake pass, deferring the rest.
    CatchUp {
        /// Maximum number of periods consumed in a single wake delivery.
        max_per_wake: u32,
    },
}

/// Dispatch priority used when ordering periodic wake deliveries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum TaskPriority {
    /// Input handling runs before periodic catch-up or background work.
    Input = 0,
    /// Standard periodic tasks (e.g. UI refresh or counters).
    Normal = 1,
    /// Low-priority background catch-up work.
    Background = 2,
}

/// Result of consuming pending periods from a [`PeriodicTask`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct TickDelivery {
    /// Number of periods represented by this delivery.
    ///
    /// - [`MissedTickPolicy::CoalesceLatest`]: always `1`.
    /// - [`MissedTickPolicy::CarryCount`]: total elapsed periods.
    /// - [`MissedTickPolicy::CatchUp`]: `min(pending, max_per_wake)`.
    pub count: u64,
    /// Number of superseded periods omitted from individual callbacks.
    pub missed: u64,
    /// Number of periods still queued for later wake passes.
    pub remaining: u64,
}

/// Periodic task state tracking missed periods across light sleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PeriodicTask {
    period_ms: u64,
    policy: MissedTickPolicy,
    priority: TaskPriority,
    next_due_ms: u64,
    pending_ticks: u64,
}

impl PeriodicTask {
    /// Creates a new periodic task starting at `next_due_ms = period_ms`.
    #[inline]
    pub const fn new(period_ms: u64, policy: MissedTickPolicy, priority: TaskPriority) -> Self {
        Self {
            period_ms,
            policy,
            priority,
            next_due_ms: period_ms,
            pending_ticks: 0,
        }
    }

    /// Creates a new periodic task with an explicit first deadline.
    #[inline]
    pub const fn with_start(
        period_ms: u64,
        first_due_ms: u64,
        policy: MissedTickPolicy,
        priority: TaskPriority,
    ) -> Self {
        Self {
            period_ms,
            policy,
            priority,
            next_due_ms: first_due_ms,
            pending_ticks: 0,
        }
    }

    /// Returns the configured period in milliseconds.
    #[inline]
    pub const fn period_ms(&self) -> u64 {
        self.period_ms
    }

    /// Returns the configured missed-tick policy.
    #[inline]
    pub const fn policy(&self) -> MissedTickPolicy {
        self.policy
    }

    /// Returns the configured dispatch priority.
    #[inline]
    pub const fn priority(&self) -> TaskPriority {
        self.priority
    }

    /// Returns the next scheduled deadline in milliseconds.
    #[inline]
    pub const fn next_due_ms(&self) -> u64 {
        self.next_due_ms
    }

    /// Returns the number of pending periods waiting for delivery.
    #[inline]
    pub const fn pending_ticks(&self) -> u64 {
        self.pending_ticks
    }

    /// Advances the task clock to `now_ms` and accumulates any elapsed periods.
    ///
    /// Returns the number of newly accumulated periods. If `period_ms == 0` or
    /// `now_ms < next_due_ms`, returns `0`.
    pub fn advance_to(&mut self, now_ms: u64) -> u64 {
        if self.period_ms == 0 || now_ms < self.next_due_ms {
            return 0;
        }
        let elapsed_periods = ((now_ms - self.next_due_ms) / self.period_ms) + 1;
        self.pending_ticks = self.pending_ticks.saturating_add(elapsed_periods);
        let step = elapsed_periods.saturating_mul(self.period_ms);
        self.next_due_ms = self.next_due_ms.saturating_add(step);
        elapsed_periods
    }

    /// Consumes pending periods according to [`MissedTickPolicy`].
    ///
    /// Returns `None` when no periods are pending or when a `CatchUp` policy has
    /// `max_per_wake == 0`.
    pub fn take_delivery(&mut self) -> Option<TickDelivery> {
        let pending = self.pending_ticks;
        if pending == 0 {
            return None;
        }

        match self.policy {
            MissedTickPolicy::CoalesceLatest => {
                self.pending_ticks = 0;
                Some(TickDelivery {
                    count: 1,
                    missed: pending - 1,
                    remaining: 0,
                })
            }
            MissedTickPolicy::CarryCount => {
                self.pending_ticks = 0;
                Some(TickDelivery {
                    count: pending,
                    missed: pending - 1,
                    remaining: 0,
                })
            }
            MissedTickPolicy::CatchUp { max_per_wake } => {
                let take = pending.min(u64::from(max_per_wake));
                if take == 0 {
                    return None;
                }
                let remaining = pending - take;
                self.pending_ticks = remaining;
                Some(TickDelivery {
                    count: take,
                    missed: 0,
                    remaining,
                })
            }
        }
    }
}

/// One scheduled delivery emitted by [`plan_wake_pass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ScheduledDelivery {
    /// Index into the `tasks` slice passed to [`plan_wake_pass`].
    pub task_index: usize,
    /// Priority of the dispatched task.
    pub priority: TaskPriority,
    /// Delivery payload for this wake pass.
    pub delivery: TickDelivery,
}

/// Summary of a single bounded wake pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct WakeSummary {
    /// Number of entries written to the output buffer.
    pub dispatched: usize,
    /// Number of work units consumed (bounded by `work_budget`).
    pub work_used: u32,
    /// Number of tasks that still have pending ticks after this pass.
    pub deferred_tasks: usize,
}

/// Advances all `tasks` to `now_ms` and schedules up to `work_budget` deliveries
/// in strict [`TaskPriority`] order (`Input` -> `Normal` -> `Background`).
pub fn plan_wake_pass(
    tasks: &mut [PeriodicTask],
    now_ms: u64,
    work_budget: u32,
    out: &mut [ScheduledDelivery],
) -> WakeSummary {
    for task in tasks.iter_mut() {
        task.advance_to(now_ms);
    }

    let mut dispatched = 0usize;
    let mut work_used = 0u32;

    for priority in [
        TaskPriority::Input,
        TaskPriority::Normal,
        TaskPriority::Background,
    ] {
        for (idx, task) in tasks.iter_mut().enumerate() {
            if work_used >= work_budget || dispatched >= out.len() {
                break;
            }
            if task.priority() != priority || task.pending_ticks() == 0 {
                continue;
            }
            if let Some(delivery) = task.take_delivery() {
                out[dispatched] = ScheduledDelivery {
                    task_index: idx,
                    priority,
                    delivery,
                };
                dispatched += 1;
                work_used = work_used.saturating_add(1);
            }
        }
    }

    let deferred_tasks = tasks.iter().filter(|t| t.pending_ticks() > 0).count();

    WakeSummary {
        dispatched,
        work_used,
        deferred_tasks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_across_1000_periods_coalesces_ui_and_preserves_counter() {
        let mut tasks = [
            // UI refresh: only draw latest state.
            PeriodicTask::new(10, MissedTickPolicy::CoalesceLatest, TaskPriority::Normal),
            // Accumulator: receive exact number of elapsed periods.
            PeriodicTask::new(10, MissedTickPolicy::CarryCount, TaskPriority::Normal),
        ];

        let mut out = [ScheduledDelivery {
            task_index: 0,
            priority: TaskPriority::Normal,
            delivery: TickDelivery {
                count: 0,
                missed: 0,
                remaining: 0,
            },
        }; 4];

        // Virtual light sleep across exactly 1000 periods of 10ms = 10_000ms.
        let summary = plan_wake_pass(&mut tasks, 10_000, 4, &mut out);
        assert_eq!(summary.dispatched, 2);
        assert_eq!(summary.work_used, 2);
        assert_eq!(summary.deferred_tasks, 0);

        // UI draws only latest state.
        assert_eq!(out[0].task_index, 0);
        assert_eq!(out[0].delivery.count, 1);
        assert_eq!(out[0].delivery.missed, 999);
        assert_eq!(out[0].delivery.remaining, 0);

        // Accumulator receives exact count.
        assert_eq!(out[1].task_index, 1);
        assert_eq!(out[1].delivery.count, 1000);
        assert_eq!(out[1].delivery.missed, 999);
        assert_eq!(out[1].delivery.remaining, 0);
    }

    #[test]
    fn wake_budget_limits_work_and_input_preempts_background_catchup() {
        let mut tasks = [
            // Low-priority background catch-up registered first.
            PeriodicTask::new(
                10,
                MissedTickPolicy::CatchUp { max_per_wake: 3 },
                TaskPriority::Background,
            ),
            // High-priority input task registered after background.
            PeriodicTask::new(10, MissedTickPolicy::CoalesceLatest, TaskPriority::Input),
        ];

        let mut out = [ScheduledDelivery {
            task_index: 0,
            priority: TaskPriority::Normal,
            delivery: TickDelivery {
                count: 0,
                missed: 0,
                remaining: 0,
            },
        }; 4];

        // First wake pass has budget = 1: Input must run before Background catch-up.
        let summary = plan_wake_pass(&mut tasks, 100, 1, &mut out);
        assert_eq!(summary.dispatched, 1);
        assert_eq!(summary.work_used, 1);
        assert_eq!(summary.deferred_tasks, 1);
        assert_eq!(out[0].task_index, 1);
        assert_eq!(out[0].priority, TaskPriority::Input);

        // Second wake pass dispatches bounded catch-up (max 3 of 10).
        let summary2 = plan_wake_pass(&mut tasks, 100, 1, &mut out);
        assert_eq!(summary2.dispatched, 1);
        assert_eq!(out[0].task_index, 0);
        assert_eq!(out[0].delivery.count, 3);
        assert_eq!(out[0].delivery.remaining, 7);
    }
}
