//! Host-side discrete-event simulation for evaluating a 3-buffer strip submission queue
//! versus a 2-buffer strip queue under transport jitter.
//!
//! **NOTE:** This is a **host simulation evaluation (主机仿真评估，非板端实测)** and does
//! not represent measurements from physical MCU/SPI hardware. It models parallel CPU strip
//! rendering, FIFO buffer queueing, and DMA/bus transfer to bound the potential upside of a
//! third strip buffer (distinct from full-frame history in #32).

/// Buffer sizing policy when comparing 2-buffer vs 3-buffer strip queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetMode {
    /// Total SRAM is fixed; 3 buffers split the same budget into smaller strips.
    FixedSram { total_sram_bytes: usize },
    /// Each strip buffer has the same byte size; 3 buffers use 1.5x peak SRAM.
    FixedStripSize { strip_bytes: usize },
}

/// Workload profile covering the three scenarios required by Issue #146.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkloadProfile {
    /// Rendering is fast; bus transfer is the bottleneck (渲染快).
    RenderFast,
    /// Bus transfer is fast; rendering is the bottleneck (总线快).
    BusFast,
    /// Alternating normal transfers and periodic burst stalls (突发阻塞).
    BurstStall {
        stall_every_n_strips: usize,
        stall_duration_us: u64,
    },
}

/// Simulation parameters for a strip queue run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimConfig {
    pub total_frame_bytes: usize,
    pub frame_count: usize,
    pub budget_mode: BudgetMode,
    pub profile: WorkloadProfile,
    /// CPU render time per KiB (in microseconds).
    pub render_us_per_kib: u64,
    /// Fixed per-strip render overhead (in microseconds).
    pub render_overhead_us: u64,
    /// Bus transfer time per KiB (in microseconds).
    pub bus_us_per_kib: u64,
    /// Fixed per-strip bus command overhead (in microseconds).
    pub bus_overhead_us: u64,
}

impl SimConfig {
    /// Preset for fast rendering / slow bus (渲染快).
    pub fn render_fast(budget_mode: BudgetMode) -> Self {
        Self {
            total_frame_bytes: 32 * 1024,
            frame_count: 8,
            budget_mode,
            profile: WorkloadProfile::RenderFast,
            render_us_per_kib: 40,
            render_overhead_us: 10,
            bus_us_per_kib: 200,
            bus_overhead_us: 30,
        }
    }

    /// Preset for fast bus / slow rendering (总线快).
    pub fn bus_fast(budget_mode: BudgetMode) -> Self {
        Self {
            total_frame_bytes: 32 * 1024,
            frame_count: 8,
            budget_mode,
            profile: WorkloadProfile::BusFast,
            render_us_per_kib: 200,
            render_overhead_us: 20,
            bus_us_per_kib: 40,
            bus_overhead_us: 10,
        }
    }

    /// Preset for balanced pipeline with periodic burst stalls (突发阻塞).
    pub fn burst_stall(budget_mode: BudgetMode) -> Self {
        Self {
            total_frame_bytes: 32 * 1024,
            frame_count: 8,
            budget_mode,
            profile: WorkloadProfile::BurstStall {
                stall_every_n_strips: 4,
                stall_duration_us: 1_200,
            },
            render_us_per_kib: 100,
            render_overhead_us: 15,
            bus_us_per_kib: 110,
            bus_overhead_us: 20,
        }
    }
}

/// Metrics produced by a single host simulation run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SimMetrics {
    pub buffer_count: usize,
    pub strip_bytes: usize,
    pub peak_sram_bytes: usize,
    pub strips_completed: usize,
    pub total_time_us: u64,
    pub avg_queue_wait_us: f64,
    pub avg_end_to_end_us: f64,
    pub throughput_strips_per_sec: f64,
    pub throughput_bytes_per_sec: f64,
}

/// Recommendation derived from comparing 2-buffer and 3-buffer metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferRecommendation {
    KeepDouble,
    UseTriple,
}

fn scaled_us(bytes: usize, us_per_kib: u64, overhead_us: u64) -> u64 {
    let payload = ((bytes as u64) * us_per_kib).div_ceil(1024);
    overhead_us + payload
}

fn strip_bytes_for(buffer_count: usize, budget_mode: BudgetMode) -> usize {
    match budget_mode {
        BudgetMode::FixedSram { total_sram_bytes } => (total_sram_bytes / buffer_count).max(1),
        BudgetMode::FixedStripSize { strip_bytes } => strip_bytes.max(1),
    }
}

/// Runs a discrete-event strip-queue simulation for `buffer_count` buffers (must be >= 1).
pub fn simulate_strip_queue(config: &SimConfig, buffer_count: usize) -> SimMetrics {
    let buffer_count = buffer_count.max(1);
    let strip_bytes = strip_bytes_for(buffer_count, config.budget_mode);
    let peak_sram_bytes = buffer_count * strip_bytes;

    let strips_per_frame = config.total_frame_bytes.div_ceil(strip_bytes).max(1);
    let total_strips = strips_per_frame * config.frame_count.max(1);

    let mut buffer_free_at = vec![0u64; buffer_count];
    let mut cpu_free_at = 0u64;
    let mut bus_free_at = 0u64;

    let mut sum_queue_wait_us = 0u64;
    let mut sum_end_to_end_us = 0u64;
    let mut total_bytes_transferred = 0usize;

    for i in 0..total_strips {
        let frame_rem = config.total_frame_bytes - (i % strips_per_frame) * strip_bytes;
        let bytes = frame_rem.min(strip_bytes);
        total_bytes_transferred += bytes;

        let slot = i % buffer_count;
        let buf_ready = buffer_free_at[slot];
        let render_start = cpu_free_at.max(buf_ready);
        let queue_wait = render_start.saturating_sub(cpu_free_at);
        let render_dur = scaled_us(bytes, config.render_us_per_kib, config.render_overhead_us);
        let render_end = render_start + render_dur;
        cpu_free_at = render_end;

        let stall = match config.profile {
            WorkloadProfile::BurstStall {
                stall_every_n_strips,
                stall_duration_us,
            } if stall_every_n_strips > 0 && (i + 1) % stall_every_n_strips == 0 => {
                stall_duration_us
            }
            _ => 0,
        };

        let bus_start = bus_free_at.max(render_end);
        let bus_dur = scaled_us(bytes, config.bus_us_per_kib, config.bus_overhead_us) + stall;
        let bus_end = bus_start + bus_dur;

        bus_free_at = bus_end;
        buffer_free_at[slot] = bus_end;

        sum_queue_wait_us += queue_wait;
        sum_end_to_end_us += bus_end - render_start;
    }

    let total_time_us = bus_free_at.max(1);
    let total_time_sec = total_time_us as f64 / 1_000_000.0;

    SimMetrics {
        buffer_count,
        strip_bytes,
        peak_sram_bytes,
        strips_completed: total_strips,
        total_time_us,
        avg_queue_wait_us: sum_queue_wait_us as f64 / total_strips as f64,
        avg_end_to_end_us: sum_end_to_end_us as f64 / total_strips as f64,
        throughput_strips_per_sec: total_strips as f64 / total_time_sec,
        throughput_bytes_per_sec: total_bytes_transferred as f64 / total_time_sec,
    }
}

/// Recommends keeping double buffering unless triple buffering achieves at least
/// `min_throughput_gain_ratio` (e.g. `0.05` for +5%) byte-throughput improvement.
pub fn recommend_buffer_count(
    double: &SimMetrics,
    triple: &SimMetrics,
    min_throughput_gain_ratio: f64,
) -> BufferRecommendation {
    if double.throughput_bytes_per_sec <= 0.0 {
        return BufferRecommendation::KeepDouble;
    }
    let gain = (triple.throughput_bytes_per_sec - double.throughput_bytes_per_sec)
        / double.throughput_bytes_per_sec;
    if gain >= min_throughput_gain_ratio {
        BufferRecommendation::UseTriple
    } else {
        BufferRecommendation::KeepDouble
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_sram_keeps_peak_budget_bounded_for_both_counts() {
        let budget = BudgetMode::FixedSram {
            total_sram_bytes: 12 * 1024,
        };
        let cfg = SimConfig::render_fast(budget);
        let double = simulate_strip_queue(&cfg, 2);
        let triple = simulate_strip_queue(&cfg, 3);

        assert_eq!(double.peak_sram_bytes, 12 * 1024);
        assert_eq!(triple.peak_sram_bytes, 12 * 1024);
        assert_eq!(double.strip_bytes, 6 * 1024);
        assert_eq!(triple.strip_bytes, 4 * 1024);
        // Smaller strips add per-strip overhead; render-fast (bus-bound) does not beat double.
        assert_eq!(
            recommend_buffer_count(&double, &triple, 0.05),
            BufferRecommendation::KeepDouble
        );
    }

    #[test]
    fn fixed_strip_size_reports_sram_cost_and_covers_all_three_profiles() {
        let budget = BudgetMode::FixedStripSize {
            strip_bytes: 4 * 1024,
        };

        let render_fast = SimConfig::render_fast(budget);
        let bus_fast = SimConfig::bus_fast(budget);
        let burst_stall = SimConfig::burst_stall(budget);

        for cfg in [render_fast, bus_fast, burst_stall] {
            let double = simulate_strip_queue(&cfg, 2);
            let triple = simulate_strip_queue(&cfg, 3);

            assert_eq!(double.peak_sram_bytes, 8 * 1024);
            assert_eq!(triple.peak_sram_bytes, 12 * 1024);
            assert_eq!(double.strips_completed, triple.strips_completed);
            assert!(double.total_time_us > 0);
            assert!(triple.total_time_us > 0);
            assert!(double.avg_end_to_end_us > 0.0);
            assert!(triple.avg_end_to_end_us > 0.0);
            assert!(double.throughput_bytes_per_sec > 0.0);
            assert!(triple.throughput_bytes_per_sec > 0.0);
        }
    }

    #[test]
    fn bus_fast_has_no_gain_from_third_buffer_and_keeps_double() {
        let cfg = SimConfig::bus_fast(BudgetMode::FixedStripSize {
            strip_bytes: 4 * 1024,
        });
        let double = simulate_strip_queue(&cfg, 2);
        let triple = simulate_strip_queue(&cfg, 3);

        assert_eq!(double.avg_queue_wait_us, 0.0);
        assert_eq!(triple.avg_queue_wait_us, 0.0);
        assert_eq!(double.total_time_us, triple.total_time_us);
        assert_eq!(
            recommend_buffer_count(&double, &triple, 0.02),
            BufferRecommendation::KeepDouble
        );
    }

    #[test]
    fn burst_stall_reduces_queue_wait_with_third_buffer() {
        let cfg = SimConfig::burst_stall(BudgetMode::FixedStripSize {
            strip_bytes: 4 * 1024,
        });
        let double = simulate_strip_queue(&cfg, 2);
        let triple = simulate_strip_queue(&cfg, 3);

        assert!(
            triple.avg_queue_wait_us <= double.avg_queue_wait_us,
            "expected triple queue wait ({}) <= double ({})",
            triple.avg_queue_wait_us,
            double.avg_queue_wait_us
        );
        assert!(
            triple.throughput_bytes_per_sec >= double.throughput_bytes_per_sec,
            "expected triple throughput ({}) >= double ({})",
            triple.throughput_bytes_per_sec,
            double.throughput_bytes_per_sec
        );
    }
}
