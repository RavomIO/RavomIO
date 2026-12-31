//! Replaceable trace transport interface and channel evaluation helpers.
//!
//! Used to compare existing UART tracing against dedicated debug channels
//! (such as ESP-IDF JTAG App Trace) using a fixed record stream.

/// Fixed-size frame trace record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceRecord {
    pub timestamp_us: u64,
    pub frame_id: u32,
    pub phase: u8,
    pub payload: u32,
}

impl TraceRecord {
    /// Serialized byte length (`8 + 4 + 1 + 4`).
    pub const ENCODED_LEN: usize = 17;

    /// Encodes the record into a fixed little-endian byte array.
    pub fn to_bytes(self) -> [u8; Self::ENCODED_LEN] {
        let mut buf = [0u8; Self::ENCODED_LEN];
        buf[0..8].copy_from_slice(&self.timestamp_us.to_le_bytes());
        buf[8..12].copy_from_slice(&self.frame_id.to_le_bytes());
        buf[12] = self.phase;
        buf[13..17].copy_from_slice(&self.payload.to_le_bytes());
        buf
    }
}

/// Kind of trace transport channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceChannelKind {
    /// Shared UART serial console.
    Uart,
    /// Dedicated JTAG App Trace debug channel (e.g. ESP32-C3).
    JtagAppTrace,
    /// Host-side simulated channel (not real hardware).
    Simulated,
}

/// Reason a trace record was dropped without blocking the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Receiver is disconnected; application continues running.
    Disconnected,
    /// Transport ring buffer is full.
    BufferFull,
}

/// Replaceable trace transport interface.
pub trait TraceTransport {
    /// Returns the transport channel kind.
    fn kind(&self) -> TraceChannelKind;

    /// Returns whether the transport runs on real hardware.
    fn is_hardware(&self) -> bool {
        false
    }

    /// Returns whether the receiver is currently connected.
    fn is_connected(&self) -> bool;

    /// Updates receiver connection state.
    fn set_connected(&mut self, connected: bool);

    /// Attempts to enqueue a single trace record without blocking.
    fn try_write(&mut self, record: &TraceRecord) -> Result<(), DropReason>;

    /// Drains queued bytes toward the receiver and returns bytes drained.
    fn drain(&mut self, max_bytes: usize) -> usize;

    /// Maximum blocking bound in microseconds for a write attempt.
    fn max_blocking_us(&self) -> u64 {
        0
    }
}

/// Aggregated statistics for a fixed trace record stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelStats {
    pub kind: TraceChannelKind,
    pub sent: u64,
    pub dropped_disconnected: u64,
    pub dropped_full: u64,
    pub bytes_sent: u64,
    pub max_blocking_us: u64,
    pub elapsed_us: u64,
    pub cpu_busy_us: u64,
    /// Explicitly `false` unless collected on real target hardware.
    pub measured_on_hardware: bool,
}

impl ChannelStats {
    /// Sustained throughput in bytes per second.
    pub fn throughput_bps(&self) -> f64 {
        if self.elapsed_us == 0 {
            return 0.0;
        }
        (self.bytes_sent as f64) * 1_000_000.0 / (self.elapsed_us as f64)
    }

    /// Fraction of submitted records that were dropped.
    pub fn drop_rate(&self) -> f64 {
        let total = self.sent + self.dropped_disconnected + self.dropped_full;
        if total == 0 {
            return 0.0;
        }
        (self.dropped_disconnected + self.dropped_full) as f64 / (total as f64)
    }
}

/// Non-blocking bounded ring-buffer transport for host-side evaluation.
pub struct RingTraceTransport {
    kind: TraceChannelKind,
    connected: bool,
    capacity_bytes: usize,
    buffered_bytes: usize,
    max_blocking_us: u64,
}

impl RingTraceTransport {
    /// Creates a new non-blocking ring-buffer transport.
    pub fn new(kind: TraceChannelKind, capacity_bytes: usize, max_blocking_us: u64) -> Self {
        Self {
            kind,
            connected: true,
            capacity_bytes,
            buffered_bytes: 0,
            max_blocking_us,
        }
    }

    /// Returns currently buffered bytes awaiting drain.
    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }
}

impl TraceTransport for RingTraceTransport {
    fn kind(&self) -> TraceChannelKind {
        self.kind
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
    }

    fn try_write(&mut self, record: &TraceRecord) -> Result<(), DropReason> {
        if !self.connected {
            return Err(DropReason::Disconnected);
        }
        let len = record.to_bytes().len();
        if self.buffered_bytes + len > self.capacity_bytes {
            return Err(DropReason::BufferFull);
        }
        self.buffered_bytes += len;
        Ok(())
    }

    fn drain(&mut self, max_bytes: usize) -> usize {
        let drained = self.buffered_bytes.min(max_bytes);
        self.buffered_bytes -= drained;
        drained
    }

    fn max_blocking_us(&self) -> u64 {
        self.max_blocking_us
    }
}

/// Runs a fixed record stream through a [`TraceTransport`] and collects comparable metrics.
pub fn evaluate_stream(
    transport: &mut dyn TraceTransport,
    records: &[TraceRecord],
    drain_bytes_per_step: usize,
    elapsed_us: u64,
    cpu_busy_us: u64,
) -> ChannelStats {
    let mut stats = ChannelStats {
        kind: transport.kind(),
        sent: 0,
        dropped_disconnected: 0,
        dropped_full: 0,
        bytes_sent: 0,
        max_blocking_us: transport.max_blocking_us(),
        elapsed_us,
        cpu_busy_us,
        measured_on_hardware: transport.is_hardware(),
    };

    for rec in records {
        match transport.try_write(rec) {
            Ok(()) => {
                stats.sent += 1;
                stats.bytes_sent += TraceRecord::ENCODED_LEN as u64;
            }
            Err(DropReason::Disconnected) => stats.dropped_disconnected += 1,
            Err(DropReason::BufferFull) => stats.dropped_full += 1,
        }
        if drain_bytes_per_step > 0 {
            transport.drain(drain_bytes_per_step);
        }
    }

    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stream(count: usize) -> Vec<TraceRecord> {
        (0..count)
            .map(|i| TraceRecord {
                timestamp_us: (i as u64) * 1000,
                frame_id: i as u32,
                phase: (i % 4) as u8,
                payload: (i * 17) as u32,
            })
            .collect()
    }

    #[test]
    fn evaluates_fixed_stream_with_drop_stats() {
        let records = sample_stream(10);
        let mut uart = RingTraceTransport::new(TraceChannelKind::Uart, 34, 500);
        let stats = evaluate_stream(&mut uart, &records, 0, 10_000, 1_200);

        assert_eq!(stats.kind, TraceChannelKind::Uart);
        assert_eq!(stats.sent, 2);
        assert_eq!(stats.dropped_full, 8);
        assert_eq!(stats.dropped_disconnected, 0);
        assert_eq!(stats.bytes_sent, 34);
        assert_eq!(stats.max_blocking_us, 500);
        assert!(!stats.measured_on_hardware);
        assert!((stats.drop_rate() - 0.8).abs() < 1e-6);
        assert!((stats.throughput_bps() - 3_400.0).abs() < 1e-3);
    }

    #[test]
    fn disconnected_receiver_drops_without_blocking() {
        let records = sample_stream(5);
        let mut ch = RingTraceTransport::new(TraceChannelKind::JtagAppTrace, 256, 100);
        ch.set_connected(false);

        let stats = evaluate_stream(&mut ch, &records, 17, 5_000, 200);
        assert_eq!(stats.sent, 0);
        assert_eq!(stats.dropped_disconnected, 5);
        assert_eq!(stats.dropped_full, 0);
        assert_eq!(ch.buffered_bytes(), 0);
        assert!(!stats.measured_on_hardware);
    }

    #[test]
    fn draining_allows_full_stream_delivery() {
        let records = sample_stream(6);
        let mut ch = RingTraceTransport::new(TraceChannelKind::Simulated, 34, 0);
        let stats = evaluate_stream(&mut ch, &records, TraceRecord::ENCODED_LEN, 6_000, 300);

        assert_eq!(stats.sent, 6);
        assert_eq!(stats.dropped_full, 0);
        assert_eq!(stats.bytes_sent, (6 * TraceRecord::ENCODED_LEN) as u64);
        assert_eq!(stats.drop_rate(), 0.0);
        assert!(!stats.measured_on_hardware);
    }
}
