//! `#![no_std]`, zero-heap workqueue isolation primitives inspired by Zephyr workqueues.
//!
//! Long-running blocking peripheral work (slow Flash/SD reads, external image decoding) can
//! stall low-latency UI and input tasks when both share a single FIFO queue. This module
//! provides:
//! - [`WorkLane`]: separate execution lanes for [`WorkLane::Interactive`] and [`WorkLane::Blocking`] work.
//! - [`ResourceMask`]: bitmask declaring shared peripheral resources so conflicting jobs do not overlap.
//! - [`WorkPolicy`]: per-lane deadlines, fairness bound (`max_consecutive_interactive`), and declared
//!   extra stack budget for an isolated blocking worker thread.
//! - [`WorkQueue`]: fixed-capacity ring buffer with zero heap allocation.
//! - [`WorkScheduler`]: dual-lane dispatcher with fairness guarantees so continuous UI input
//!   never starves blocking jobs, plus [`MemoryReport`] reporting exact queue and stack overhead.

/// Execution lane for a work item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum WorkLane {
    /// Low-latency UI, input handling, and frame submission.
    Interactive,
    /// Slow storage I/O, external image reads, or other blocking peripheral work.
    Blocking,
}

/// Bitmask declaring shared peripheral resources occupied while a work item runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ResourceMask(pub u32);

impl ResourceMask {
    /// No shared resource required.
    pub const NONE: Self = Self(0);
    /// Internal or external Flash / NVS bus.
    pub const FLASH: Self = Self(1 << 0);
    /// Shared SPI bus.
    pub const SPI_BUS: Self = Self(1 << 1);
    /// SD / eMMC storage card.
    pub const STORAGE: Self = Self(1 << 2);

    /// Returns `true` if `self` and `other` share at least one resource bit.
    #[inline]
    pub const fn conflicts_with(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Marks all resources in `other` as occupied.
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Clears all resources in `other`.
    #[inline]
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// Scheduling policy, deadlines, fairness constraint, and declared stack budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct WorkPolicy {
    /// Target completion deadline for interactive items in caller-chosen monotonic ticks.
    pub interactive_deadline_ticks: u64,
    /// Target completion deadline for blocking items in caller-chosen monotonic ticks.
    pub blocking_deadline_ticks: u64,
    /// Maximum consecutive interactive dispatches before yielding one slot to pending blocking work.
    pub max_consecutive_interactive: u32,
    /// Declared extra stack bytes required if the blocking lane runs on a dedicated worker thread.
    pub blocking_stack_bytes: usize,
}

impl WorkPolicy {
    /// Default policy using millisecond-scale deadlines (16 ms interactive, 200 ms blocking),
    /// fairness yield after 4 consecutive interactive items, and a 2 KiB blocking worker stack.
    pub const fn default_ms() -> Self {
        Self {
            interactive_deadline_ticks: 16,
            blocking_deadline_ticks: 200,
            max_consecutive_interactive: 4,
            blocking_stack_bytes: 2048,
        }
    }
}

/// Metadata describing a queued work item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct WorkItem {
    /// Caller-assigned identifier.
    pub id: u32,
    /// Assigned execution lane.
    pub lane: WorkLane,
    /// Submission timestamp in monotonic ticks.
    pub submitted_at: u64,
    /// Expected or simulated execution duration in monotonic ticks.
    pub duration_ticks: u64,
    /// Maximum allowed latency from submission to completion in monotonic ticks.
    pub deadline_ticks: u64,
    /// Shared resources required while running.
    pub resources: ResourceMask,
}

impl WorkItem {
    /// Returns `true` if completing at `finished_at` missed this item's deadline.
    #[inline]
    pub const fn missed_deadline(&self, finished_at: u64) -> bool {
        finished_at.saturating_sub(self.submitted_at) > self.deadline_ticks
    }
}

/// Fixed-capacity `#![no_std]` FIFO ring buffer for [`WorkItem`]s.
#[derive(Debug, Clone, Copy)]
pub struct WorkQueue<const N: usize> {
    items: [Option<WorkItem>; N],
    head: usize,
    tail: usize,
    len: usize,
}

impl<const N: usize> WorkQueue<N> {
    /// Creates an empty queue.
    pub const fn new() -> Self {
        Self {
            items: [None; N],
            head: 0,
            tail: 0,
            len: 0,
        }
    }

    /// Number of queued items.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the queue contains no items.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` if the queue is at capacity.
    #[inline]
    pub const fn is_full(&self) -> bool {
        self.len == N
    }

    /// Static memory footprint of this queue in bytes.
    #[inline]
    pub const fn memory_bytes() -> usize {
        core::mem::size_of::<Self>()
    }

    /// Pushes an item onto the back of the queue, returning `Err(item)` if full.
    pub fn push(&mut self, item: WorkItem) -> Result<(), WorkItem> {
        if self.len == N {
            return Err(item);
        }
        self.items[self.tail] = Some(item);
        self.tail = (self.tail + 1) % N;
        self.len += 1;
        Ok(())
    }

    /// Peeks at the front item without removing it.
    pub fn peek(&self) -> Option<&WorkItem> {
        if self.len == 0 {
            return None;
        }
        self.items[self.head].as_ref()
    }

    /// Pops the front item if present.
    pub fn pop(&mut self) -> Option<WorkItem> {
        if self.len == 0 {
            return None;
        }
        let item = self.items[self.head].take();
        self.head = (self.head + 1) % N;
        self.len -= 1;
        item
    }
}

impl<const N: usize> Default for WorkQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Memory overhead report for isolating blocking work onto a separate queue and stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct MemoryReport {
    /// Bytes used by the dedicated blocking [`WorkQueue`].
    pub blocking_queue_bytes: usize,
    /// Declared stack bytes for the isolated blocking worker.
    pub declared_stack_bytes: usize,
    /// Sum of queue and stack overhead in bytes.
    pub total_extra_bytes: usize,
}

/// Dual-lane scheduler isolating blocking peripheral work from interactive UI tasks.
#[derive(Debug, Clone, Copy)]
pub struct WorkScheduler<const INTERACTIVE_CAP: usize, const BLOCKING_CAP: usize> {
    interactive: WorkQueue<INTERACTIVE_CAP>,
    blocking: WorkQueue<BLOCKING_CAP>,
    policy: WorkPolicy,
    in_flight_resources: ResourceMask,
    consecutive_interactive: u32,
    interactive_deadline_misses: u32,
    blocking_deadline_misses: u32,
}

impl<const INTERACTIVE_CAP: usize, const BLOCKING_CAP: usize>
    WorkScheduler<INTERACTIVE_CAP, BLOCKING_CAP>
{
    /// Creates a new scheduler with the given policy.
    pub const fn new(policy: WorkPolicy) -> Self {
        Self {
            interactive: WorkQueue::new(),
            blocking: WorkQueue::new(),
            policy,
            in_flight_resources: ResourceMask::NONE,
            consecutive_interactive: 0,
            interactive_deadline_misses: 0,
            blocking_deadline_misses: 0,
        }
    }

    /// Returns the active scheduling policy.
    #[inline]
    pub const fn policy(&self) -> &WorkPolicy {
        &self.policy
    }

    /// Submits an item to the queue matching its [`WorkLane`].
    pub fn submit(&mut self, item: WorkItem) -> Result<(), WorkItem> {
        match item.lane {
            WorkLane::Interactive => self.interactive.push(item),
            WorkLane::Blocking => self.blocking.push(item),
        }
    }

    /// Number of pending interactive items.
    #[inline]
    pub const fn interactive_len(&self) -> usize {
        self.interactive.len()
    }

    /// Number of pending blocking items.
    #[inline]
    pub const fn blocking_len(&self) -> usize {
        self.blocking.len()
    }

    /// Total interactive deadline misses recorded via [`Self::complete`].
    #[inline]
    pub const fn interactive_deadline_misses(&self) -> u32 {
        self.interactive_deadline_misses
    }

    /// Total blocking deadline misses recorded via [`Self::complete`].
    #[inline]
    pub const fn blocking_deadline_misses(&self) -> u32 {
        self.blocking_deadline_misses
    }

    /// Currently occupied shared resources.
    #[inline]
    pub const fn in_flight_resources(&self) -> ResourceMask {
        self.in_flight_resources
    }

    /// Extra memory required to isolate the blocking lane (queue buffer + declared worker stack).
    #[inline]
    pub const fn extra_memory_report(&self) -> MemoryReport {
        let blocking_queue_bytes = WorkQueue::<BLOCKING_CAP>::memory_bytes();
        let declared_stack_bytes = self.policy.blocking_stack_bytes;
        MemoryReport {
            blocking_queue_bytes,
            declared_stack_bytes,
            total_extra_bytes: blocking_queue_bytes + declared_stack_bytes,
        }
    }

    /// Picks the next runnable item honoring lane isolation, fairness, and resource conflicts.
    pub fn pop_next(&mut self) -> Option<WorkItem> {
        let interactive_ready = self
            .interactive
            .peek()
            .is_some_and(|item| !item.resources.conflicts_with(self.in_flight_resources));
        let blocking_ready = self
            .blocking
            .peek()
            .is_some_and(|item| !item.resources.conflicts_with(self.in_flight_resources));

        let yield_to_blocking =
            blocking_ready && self.consecutive_interactive >= self.policy.max_consecutive_interactive;

        if yield_to_blocking {
            let item = self.blocking.pop()?;
            self.consecutive_interactive = 0;
            self.in_flight_resources = self.in_flight_resources.union(item.resources);
            Some(item)
        } else if interactive_ready {
            let item = self.interactive.pop()?;
            self.consecutive_interactive = self.consecutive_interactive.saturating_add(1);
            self.in_flight_resources = self.in_flight_resources.union(item.resources);
            Some(item)
        } else if blocking_ready {
            let item = self.blocking.pop()?;
            self.consecutive_interactive = 0;
            self.in_flight_resources = self.in_flight_resources.union(item.resources);
            Some(item)
        } else {
            None
        }
    }

    /// Marks an item complete, releasing its resources and recording any deadline miss.
    pub fn complete(&mut self, item: WorkItem, finished_at: u64) {
        self.in_flight_resources = self.in_flight_resources.difference(item.resources);
        if item.missed_deadline(finished_at) {
            match item.lane {
                WorkLane::Interactive => {
                    self.interactive_deadline_misses =
                        self.interactive_deadline_misses.saturating_add(1);
                }
                WorkLane::Blocking => {
                    self.blocking_deadline_misses =
                        self.blocking_deadline_misses.saturating_add(1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn percentiles_ms(samples: &mut [u64]) -> (u64, u64, u64) {
        samples.sort_unstable();
        let n = samples.len();
        let at = |pct: usize| samples[(n - 1) * pct / 100];
        (at(50), at(95), at(99))
    }

    #[test]
    fn isolated_queue_reduces_input_latency_under_80ms_slow_read() {
        // Simulate 1 slow 80 ms read submitted at t=0 followed by 20 interactive inputs every 2 ms
        // (each taking 1 ms). Compare a single shared FIFO queue vs an isolated dual-lane scheduler.
        let slow_read = WorkItem {
            id: 1,
            lane: WorkLane::Blocking,
            submitted_at: 0,
            duration_ticks: 80,
            deadline_ticks: 200,
            resources: ResourceMask::STORAGE,
        };

        // Shared single FIFO queue: slow read blocks every subsequent interactive input.
        let mut shared = WorkQueue::<32>::new();
        shared.push(slow_read).unwrap();
        for i in 0..20u64 {
            shared
                .push(WorkItem {
                    id: 100 + i as u32,
                    lane: WorkLane::Interactive,
                    submitted_at: i * 2,
                    duration_ticks: 1,
                    deadline_ticks: 16,
                    resources: ResourceMask::NONE,
                })
                .unwrap();
        }
        let mut shared_now = 0u64;
        let mut shared_latencies = [0u64; 20];
        let mut shared_idx = 0usize;
        while let Some(item) = shared.pop() {
            shared_now = shared_now.max(item.submitted_at) + item.duration_ticks;
            if item.lane == WorkLane::Interactive {
                shared_latencies[shared_idx] = shared_now - item.submitted_at;
                shared_idx += 1;
            }
        }
        let (s_p50, s_p95, s_p99) = percentiles_ms(&mut shared_latencies);

        // Isolated dual-lane scheduler: slow read runs on the blocking lane without stalling
        // interactive items that do not share the STORAGE resource.
        let policy = WorkPolicy::default_ms();
        let mut sched = WorkScheduler::<32, 8>::new(policy);
        sched.submit(slow_read).unwrap();
        for i in 0..20u64 {
            sched
                .submit(WorkItem {
                    id: 100 + i as u32,
                    lane: WorkLane::Interactive,
                    submitted_at: i * 2,
                    duration_ticks: 1,
                    deadline_ticks: policy.interactive_deadline_ticks,
                    resources: ResourceMask::NONE,
                })
                .unwrap();
        }
        let mut iso_now = 0u64;
        let mut iso_latencies = [0u64; 20];
        let mut iso_idx = 0usize;
        let mut blocking_completed = false;
        while let Some(item) = sched.pop_next() {
            let finish = if item.lane == WorkLane::Interactive {
                iso_now = iso_now.max(item.submitted_at) + item.duration_ticks;
                iso_latencies[iso_idx] = iso_now - item.submitted_at;
                iso_idx += 1;
                iso_now
            } else {
                // Blocking lane runs concurrently on its isolated worker without stalling UI ticks.
                blocking_completed = true;
                item.submitted_at + item.duration_ticks
            };
            sched.complete(item, finish);
        }
        let (i_p50, i_p95, i_p99) = percentiles_ms(&mut iso_latencies);

        assert!(blocking_completed, "blocking slow read must still complete");
        assert!(i_p50 < s_p50, "isolated p50 ({i_p50}) < shared p50 ({s_p50})");
        assert!(i_p95 < s_p95, "isolated p95 ({i_p95}) < shared p95 ({s_p95})");
        assert!(i_p99 < s_p99, "isolated p99 ({i_p99}) < shared p99 ({s_p99})");
        assert_eq!(sched.interactive_deadline_misses(), 0);
        assert_eq!(sched.blocking_deadline_misses(), 0);
    }

    #[test]
    fn continuous_interaction_does_not_starve_blocking_work() {
        let policy = WorkPolicy {
            max_consecutive_interactive: 3,
            ..WorkPolicy::default_ms()
        };
        let mut sched = WorkScheduler::<8, 4>::new(policy);

        for i in 0..5u32 {
            sched
                .submit(WorkItem {
                    id: i,
                    lane: WorkLane::Interactive,
                    submitted_at: 0,
                    duration_ticks: 1,
                    deadline_ticks: 16,
                    resources: ResourceMask::NONE,
                })
                .unwrap();
        }
        sched
            .submit(WorkItem {
                id: 99,
                lane: WorkLane::Blocking,
                submitted_at: 0,
                duration_ticks: 10,
                deadline_ticks: 200,
                resources: ResourceMask::FLASH,
            })
            .unwrap();

        let mut order = [0u32; 6];
        for slot in &mut order {
            let item = sched.pop_next().unwrap();
            *slot = item.id;
            sched.complete(item, 1);
        }
        assert_eq!(order, [0, 1, 2, 99, 3, 4]);
    }

    #[test]
    fn resource_conflict_prevents_overlapping_access() {
        let mut sched = WorkScheduler::<4, 4>::new(WorkPolicy::default_ms());
        let a = WorkItem {
            id: 1,
            lane: WorkLane::Blocking,
            submitted_at: 0,
            duration_ticks: 80,
            deadline_ticks: 200,
            resources: ResourceMask::SPI_BUS,
        };
        let b = WorkItem {
            id: 2,
            lane: WorkLane::Interactive,
            submitted_at: 1,
            duration_ticks: 2,
            deadline_ticks: 16,
            resources: ResourceMask::SPI_BUS,
        };
        sched.submit(a).unwrap();
        assert_eq!(sched.pop_next().unwrap().id, 1);
        sched.submit(b).unwrap();
        assert!(sched.pop_next().is_none());

        sched.complete(a, 80);
        assert_eq!(sched.pop_next().unwrap().id, 2);
    }

    #[test]
    fn memory_report_accounts_for_queue_and_stack() {
        let sched = WorkScheduler::<8, 4>::new(WorkPolicy::default_ms());
        let report = sched.extra_memory_report();
        assert_eq!(report.blocking_queue_bytes, WorkQueue::<4>::memory_bytes());
        assert_eq!(report.declared_stack_bytes, 2048);
        assert_eq!(
            report.total_extra_bytes,
            report.blocking_queue_bytes + report.declared_stack_bytes
        );
    }
}
