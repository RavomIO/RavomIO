//! Optional interrupt-driven completion wait adapter for display DMA transfers.
//!
//! Short transfers below [`DMA_MIN_BYTES`] stay on the synchronous fast path.
//! Longer transfers on backends with interrupt notification can wait on a
//! generation-tagged [`FlushSignal`] instead of busy-polling, allowing the CPU
//! to sleep or do other work while the transfer is in flight.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::DMA_MIN_BYTES;

/// Strategy used to wait for a display transfer to complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitMode {
    /// Short-packet synchronous fast path (no IRQ/signal overhead).
    SyncFastPath,
    /// Legacy busy-poll loop spinning until completion.
    BusyPoll,
    /// Interrupt-driven completion signal wait.
    SignalWait,
}

/// Outcome metrics returned by a single wait operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitOutcome {
    /// Generation token of the waited frame/transfer.
    pub frame_gen: u32,
    /// Number of completion checks performed.
    pub polls: u32,
    /// Number of times the waiter yielded/slept awaiting a signal.
    pub sleeps: u32,
    /// True if the transfer had already completed before entering the wait.
    pub already_complete: bool,
}

/// Generation-tagged completion signal for display flush/DMA transfers.
///
/// Each transfer receives a monotonically increasing non-zero generation token
/// from [`FlushSignal::begin_transfer`]. Signals carrying a stale generation
/// from a previous transfer are ignored, and duplicate signals for the current
/// generation are idempotent.
#[derive(Debug)]
pub struct FlushSignal {
    active_gen: AtomicU32,
    completed_gen: AtomicU32,
    in_flight: AtomicBool,
}

impl Default for FlushSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl FlushSignal {
    /// Create a new idle [`FlushSignal`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active_gen: AtomicU32::new(0),
            completed_gen: AtomicU32::new(0),
            in_flight: AtomicBool::new(false),
        }
    }

    /// Begin a new transfer and return its unique non-zero generation token.
    ///
    /// Any previously unconsumed signal for an older generation will not match
    /// the returned token.
    pub fn begin_transfer(&self) -> u32 {
        let prev = self.active_gen.load(Ordering::Relaxed);
        let mut next = prev.wrapping_add(1);
        if next == 0 {
            next = 1;
        }
        self.active_gen.store(next, Ordering::Release);
        self.in_flight.store(true, Ordering::Release);
        next
    }

    /// Signal completion for `frame_gen` (safe to call from an ISR).
    ///
    /// Returns `true` if this call transitioned `frame_gen` to completed, or
    /// `false` if `frame_gen` is stale or was already signaled (duplicate).
    pub fn signal_complete(&self, frame_gen: u32) -> bool {
        if frame_gen == 0 {
            return false;
        }
        let active = self.active_gen.load(Ordering::Acquire);
        if frame_gen != active {
            return false;
        }
        let prev_completed = self.completed_gen.swap(frame_gen, Ordering::AcqRel);
        if prev_completed == frame_gen {
            // Duplicate signal for the current generation.
            return false;
        }
        self.in_flight.store(false, Ordering::Release);
        true
    }

    /// Returns `true` if `frame_gen` has already been signaled complete.
    #[inline]
    pub fn is_complete(&self, frame_gen: u32) -> bool {
        frame_gen != 0 && self.completed_gen.load(Ordering::Acquire) == frame_gen
    }

    /// Returns `true` while a transfer is currently in flight.
    #[inline]
    pub fn is_in_flight(&self) -> bool {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Wait for `frame_gen` using `mode`.
    ///
    /// - [`WaitMode::SyncFastPath`] returns immediately with zero sleeps.
    /// - [`WaitMode::BusyPoll`] spins calling `on_wait` until complete.
    /// - [`WaitMode::SignalWait`] checks completion first so a signal arriving
    ///   before wait entry is never lost, then invokes `on_wait` between checks.
    pub fn wait_for<F>(&self, frame_gen: u32, mode: WaitMode, mut on_wait: F) -> WaitOutcome
    where
        F: FnMut(),
    {
        if mode == WaitMode::SyncFastPath {
            return WaitOutcome {
                frame_gen,
                polls: 0,
                sleeps: 0,
                already_complete: true,
            };
        }

        let mut polls = 1u32;
        if self.is_complete(frame_gen) {
            return WaitOutcome {
                frame_gen,
                polls,
                sleeps: 0,
                already_complete: true,
            };
        }

        let mut sleeps = 0u32;
        while !self.is_complete(frame_gen) {
            if mode == WaitMode::SignalWait {
                sleeps = sleeps.saturating_add(1);
            }
            on_wait();
            polls = polls.saturating_add(1);
        }

        WaitOutcome {
            frame_gen,
            polls,
            sleeps,
            already_complete: false,
        }
    }
}

/// Helper that selects between the synchronous fast path, signal wait, and
/// busy-poll fallback based on transfer size and backend capability.
#[derive(Debug, Clone, Copy)]
pub struct FlushWaitPolicy {
    /// Byte threshold below which transfers stay on the synchronous fast path.
    pub dma_min_bytes: usize,
    /// Whether the display backend supports interrupt completion notifications.
    pub irq_notify_supported: bool,
}

impl Default for FlushWaitPolicy {
    fn default() -> Self {
        Self::new(DMA_MIN_BYTES, false)
    }
}

impl FlushWaitPolicy {
    /// Create a policy with the given short-packet threshold and IRQ support flag.
    #[must_use]
    pub const fn new(dma_min_bytes: usize, irq_notify_supported: bool) -> Self {
        Self {
            dma_min_bytes,
            irq_notify_supported,
        }
    }

    /// Select the wait mode for a transfer of `byte_len` bytes.
    #[inline]
    #[must_use]
    pub const fn select_mode(&self, byte_len: usize) -> WaitMode {
        if byte_len < self.dma_min_bytes {
            WaitMode::SyncFastPath
        } else if self.irq_notify_supported {
            WaitMode::SignalWait
        } else {
            WaitMode::BusyPoll
        }
    }
}

/// Aggregated wait-overhead statistics for comparing [`WaitMode::BusyPoll`] and
/// [`WaitMode::SignalWait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitComparisonStats {
    /// Mode measured.
    pub mode: WaitMode,
    /// Number of transfers completed.
    pub frames: u32,
    /// Total simulated wall ticks elapsed.
    pub total_ticks: u64,
    /// Ticks where the CPU was actively busy waiting.
    pub cpu_busy_ticks: u64,
    /// Worst-case wakeup latency in ticks.
    pub max_wakeup_latency_ticks: u64,
}

impl WaitComparisonStats {
    /// CPU busy occupancy in basis points (0..=10_000).
    #[must_use]
    pub const fn cpu_busy_bps(&self) -> u32 {
        if self.total_ticks == 0 {
            return 0;
        }
        ((self.cpu_busy_ticks * 10_000) / self.total_ticks) as u32
    }

    /// Throughput in frames per 1,000 ticks.
    #[must_use]
    pub const fn throughput_per_1k_ticks(&self) -> u64 {
        if self.total_ticks == 0 {
            return 0;
        }
        (self.frames as u64 * 1_000) / self.total_ticks
    }
}

/// Deterministically simulate a sequence of DMA transfer durations (in ticks)
/// under `mode`, with `irq_wakeup_latency` ticks applied for [`WaitMode::SignalWait`].
#[must_use]
pub fn simulate_wait_overhead(
    mode: WaitMode,
    transfer_ticks: &[u64],
    irq_wakeup_latency: u64,
) -> WaitComparisonStats {
    let signal = FlushSignal::new();
    let mut total_ticks = 0u64;
    let mut cpu_busy_ticks = 0u64;
    let mut max_wakeup_latency_ticks = 0u64;

    for &duration in transfer_ticks {
        let frame_gen = signal.begin_transfer();
        let mut elapsed = 0u64;
        let outcome = signal.wait_for(frame_gen, mode, || {
            elapsed = elapsed.saturating_add(1);
            if elapsed >= duration {
                let _ = signal.signal_complete(frame_gen);
            }
        });
        match mode {
            WaitMode::SyncFastPath => {
                total_ticks = total_ticks.saturating_add(duration);
                cpu_busy_ticks = cpu_busy_ticks.saturating_add(duration);
            }
            WaitMode::BusyPoll => {
                total_ticks = total_ticks.saturating_add(elapsed);
                cpu_busy_ticks = cpu_busy_ticks.saturating_add(elapsed);
                // Busy polling reacts within 1 poll step.
                max_wakeup_latency_ticks = max_wakeup_latency_ticks.max(1);
            }
            WaitMode::SignalWait => {
                let wake = if outcome.already_complete {
                    0
                } else {
                    irq_wakeup_latency
                };
                total_ticks = total_ticks.saturating_add(elapsed.saturating_add(wake));
                // CPU only runs for poll entry + wake check, not while sleeping.
                cpu_busy_ticks = cpu_busy_ticks.saturating_add(2);
                max_wakeup_latency_ticks = max_wakeup_latency_ticks.max(wake);
            }
        }
    }

    WaitComparisonStats {
        mode,
        frames: transfer_ticks.len() as u32,
        total_ticks,
        cpu_busy_ticks,
        max_wakeup_latency_ticks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_before_wait_does_not_lose_wakeup() {
        let signal = FlushSignal::new();
        let frame_gen = signal.begin_transfer();
        assert!(signal.is_in_flight());
        assert!(signal.signal_complete(frame_gen));
        assert!(!signal.is_in_flight());

        let outcome = signal.wait_for(frame_gen, WaitMode::SignalWait, || {
            panic!("must not sleep when already completed");
        });
        assert_eq!(outcome.frame_gen, frame_gen);
        assert!(outcome.already_complete);
        assert_eq!(outcome.sleeps, 0);
        assert_eq!(outcome.polls, 1);
    }

    #[test]
    fn normal_completion_wakes_on_signal() {
        let signal = FlushSignal::new();
        let frame_gen = signal.begin_transfer();
        let mut wake_calls = 0u32;

        let outcome = signal.wait_for(frame_gen, WaitMode::SignalWait, || {
            wake_calls += 1;
            if wake_calls == 2 {
                assert!(signal.signal_complete(frame_gen));
            }
        });

        assert!(!outcome.already_complete);
        assert_eq!(outcome.sleeps, 2);
        assert_eq!(outcome.polls, 3);
        assert!(!signal.is_in_flight());
    }

    #[test]
    fn duplicate_signal_is_idempotent() {
        let signal = FlushSignal::new();
        let frame_gen = signal.begin_transfer();
        assert!(signal.signal_complete(frame_gen));
        assert!(!signal.signal_complete(frame_gen));

        // Next frame must not reuse the duplicate signal.
        let next = signal.begin_transfer();
        assert_ne!(next, frame_gen);
        assert!(!signal.is_complete(next));
        assert!(signal.is_in_flight());
    }

    #[test]
    fn stale_previous_frame_signal_is_ignored() {
        let signal = FlushSignal::new();
        let prev = signal.begin_transfer();
        let curr = signal.begin_transfer();

        assert!(!signal.signal_complete(prev));
        assert!(!signal.is_complete(curr));
        assert!(signal.is_in_flight());

        assert!(signal.signal_complete(curr));
        assert!(signal.is_complete(curr));
    }

    #[test]
    fn short_packet_keeps_sync_fast_path() {
        let policy = FlushWaitPolicy::new(DMA_MIN_BYTES, true);
        assert_eq!(policy.select_mode(0), WaitMode::SyncFastPath);
        assert_eq!(policy.select_mode(DMA_MIN_BYTES - 1), WaitMode::SyncFastPath);
        assert_eq!(policy.select_mode(DMA_MIN_BYTES), WaitMode::SignalWait);

        let no_irq = FlushWaitPolicy::new(DMA_MIN_BYTES, false);
        assert_eq!(no_irq.select_mode(DMA_MIN_BYTES), WaitMode::BusyPoll);
    }

    #[test]
    fn compare_busy_poll_vs_signal_wait_overhead() {
        let transfers = [50u64, 60, 40, 50];
        let busy = simulate_wait_overhead(WaitMode::BusyPoll, &transfers, 0);
        let sig = simulate_wait_overhead(WaitMode::SignalWait, &transfers, 3);

        assert_eq!(busy.frames, 4);
        assert_eq!(sig.frames, 4);
        assert_eq!(busy.cpu_busy_bps(), 10_000);
        assert!(sig.cpu_busy_bps() < 1_000);
        assert!(sig.cpu_busy_ticks < busy.cpu_busy_ticks);
        assert_eq!(busy.max_wakeup_latency_ticks, 1);
        assert_eq!(sig.max_wakeup_latency_ticks, 3);
        assert!(busy.throughput_per_1k_ticks() >= sig.throughput_per_1k_ticks());
    }
}
