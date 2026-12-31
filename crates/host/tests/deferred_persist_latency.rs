//! Host-side virtual-clock replay evaluating [`DeferredPersist`] latency, coalescing,
//! and retry behavior under continuous edits, nonstop animations, and write failures.
//!
//! Run with:
//! `cargo test -p ravomio-host --test deferred_persist_latency --locked -- --nocapture`

use ravomio_hal::runtime::DeferredPersist;

#[derive(Debug, Default, PartialEq, Eq)]
struct ReplayStats {
    edits: usize,
    write_attempts: usize,
    write_successes: usize,
    retries: usize,
    last_edit_at_us: Option<u64>,
    last_saved_at_us: Option<u64>,
    last_saved_value: Option<i32>,
}

impl ReplayStats {
    fn max_persist_latency_us(&self) -> Option<u64> {
        Some(self.last_saved_at_us?.saturating_sub(self.last_edit_at_us?))
    }
}

struct VirtualPersistSim {
    persist: DeferredPersist,
    pending_value: i32,
    failures_remaining: usize,
    stats: ReplayStats,
}

impl VirtualPersistSim {
    fn new(idle_delay_us: u64, failures_before_ok: usize) -> Self {
        Self {
            persist: DeferredPersist::new(idle_delay_us),
            pending_value: 0,
            failures_remaining: failures_before_ok,
            stats: ReplayStats::default(),
        }
    }

    fn edit(&mut self, now_us: u64, value: i32) {
        self.pending_value = value;
        self.persist.mark_dirty(now_us);
        self.stats.edits += 1;
        self.stats.last_edit_at_us = Some(now_us);
    }

    fn try_flush(&mut self, now_us: u64) -> bool {
        self.stats.write_attempts += 1;
        if self.failures_remaining > 0 {
            self.failures_remaining -= 1;
            self.stats.retries += 1;
            return false;
        }
        self.persist.mark_clean();
        self.stats.write_successes += 1;
        self.stats.last_saved_at_us = Some(now_us);
        self.stats.last_saved_value = Some(self.pending_value);
        true
    }

    fn tick(&mut self, now_us: u64, animating: bool, input_active: bool) {
        if self.persist.should_flush(now_us, animating, input_active) {
            self.try_flush(now_us);
        }
    }

    fn sleep_handoff(&mut self, now_us: u64) {
        if self.persist.should_flush_before_sleep() {
            self.try_flush(now_us);
        }
    }
}

#[test]
fn continuous_edits_coalesce_to_single_write() {
    let debounce_us = 1_500_000;
    let mut sim = VirtualPersistSim::new(debounce_us, 0);

    // 10 edits spaced 100 ms apart (t = 0 ..= 900 ms)
    for i in 0..10 {
        let now_us = (i as u64) * 100_000;
        sim.edit(now_us, i + 1);
        sim.tick(now_us, false, false);
    }

    // Advance 16.6 ms frames up to 3.0 s with no animation
    let mut now_us = 900_000;
    while now_us <= 3_000_000 {
        now_us += 16_667;
        sim.tick(now_us, false, false);
    }

    // Coalesced: 10 edits -> 1 write (vs. 10 synchronous writes)
    assert_eq!(sim.stats.edits, 10);
    assert_eq!(sim.stats.write_attempts, 1);
    assert_eq!(sim.stats.write_successes, 1);
    assert_eq!(sim.stats.retries, 0);
    assert_eq!(sim.stats.last_saved_value, Some(10));
    assert!(!sim.persist.is_dirty());

    let latency_us = sim.stats.max_persist_latency_us().unwrap();
    assert!(
        latency_us >= debounce_us && latency_us < debounce_us + 20_000,
        "unexpected debounce latency: {latency_us} us"
    );
}

#[test]
fn nonstop_animation_defers_until_sleep_handoff() {
    let debounce_us = 1_500_000;
    let mut sim = VirtualPersistSim::new(debounce_us, 0);

    sim.edit(0, 42);
    // 5 seconds of nonstop 60 FPS animation: zero writes should occur mid-animation.
    let mut now_us = 0;
    for frame in 1..=300 {
        now_us = frame * 16_667;
        if frame % 30 == 0 {
            sim.edit(now_us, 42 + frame as i32);
        }
        sim.tick(now_us, true, false);
    }

    assert_eq!(sim.stats.write_attempts, 0);
    assert!(sim.persist.is_dirty());
    assert!(sim.persist.should_flush_before_sleep());

    // Entering sleep forces immediate persistence of the latest value.
    sim.sleep_handoff(now_us);
    assert_eq!(sim.stats.write_attempts, 1);
    assert_eq!(sim.stats.write_successes, 1);
    assert_eq!(sim.stats.last_saved_value, Some(42 + 300));
    assert!(!sim.persist.is_dirty());
}

#[test]
fn write_failure_keeps_dirty_and_retries_until_success() {
    let debounce_us = 1_500_000;
    let mut sim = VirtualPersistSim::new(debounce_us, 2);

    sim.edit(0, 99);
    // Advance until debounce window expires (t = 1_500_000) and then step 2 more frames.
    sim.tick(1_499_999, false, false);
    assert_eq!(sim.stats.write_attempts, 0);

    sim.tick(1_500_000, false, false); // fails (attempt 1)
    assert!(sim.persist.is_dirty());
    sim.tick(1_516_667, false, false); // fails (attempt 2)
    assert!(sim.persist.is_dirty());
    sim.tick(1_533_334, false, false); // succeeds (attempt 3)

    assert!(!sim.persist.is_dirty());
    assert_eq!(sim.stats.write_attempts, 3);
    assert_eq!(sim.stats.retries, 2);
    assert_eq!(sim.stats.write_successes, 1);
    assert_eq!(sim.stats.last_saved_value, Some(99));
    assert_eq!(sim.stats.max_persist_latency_us(), Some(1_533_334));
}
