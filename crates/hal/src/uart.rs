//! `#![no_std]`, zero-heap bounded UART record receiver with resynchronization after RX overflow
//! or oversized lines.
//!
//! When a hardware FIFO overflow or buffer overrun drops bytes mid-record, continuing to append
//! subsequent bytes onto the stale partial line can fuse two damaged fragments into a bogus
//! command. [`UartRecordReceiver`] discards the corrupted record, tracks counters in
//! [`UartRxStats`], and only resumes emitting records after the next complete line boundary
//! (`\r` or `\n`).

/// Cumulative counters for [`UartRecordReceiver`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct UartRxStats {
    /// Number of hardware FIFO overflow / dropped-byte notifications received.
    pub overflow_events: u64,
    /// Number of records discarded because they exceeded the fixed buffer capacity `N`.
    pub oversized_records: u64,
    /// Total number of corrupted or incomplete records discarded (overflow + oversized).
    pub dropped_records: u64,
    /// Number of complete, valid non-empty records delivered.
    pub valid_records: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RxState {
    Synced,
    Resyncing,
}

/// Bounded line-oriented UART command receiver that resynchronizes on record boundaries (`\r`/`\n`)
/// after RX overflow or oversized input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UartRecordReceiver<const N: usize> {
    buf: [u8; N],
    len: usize,
    state: RxState,
    stats: UartRxStats,
}

impl<const N: usize> Default for UartRecordReceiver<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> UartRecordReceiver<N> {
    /// Creates an empty, synchronized receiver with capacity `N` bytes per record.
    #[inline]
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
            state: RxState::Synced,
            stats: UartRxStats {
                overflow_events: 0,
                oversized_records: 0,
                dropped_records: 0,
                valid_records: 0,
            },
        }
    }

    /// Returns a snapshot of the receiver statistics.
    #[inline]
    pub const fn stats(&self) -> UartRxStats {
        self.stats
    }

    /// Returns `true` if the receiver is currently discarding bytes until the next line boundary.
    #[inline]
    pub const fn is_resyncing(&self) -> bool {
        matches!(self.state, RxState::Resyncing)
    }

    /// Notifies the receiver that the UART driver lost bytes (e.g. FIFO overflow).
    ///
    /// Discards any in-flight partial record and enters the resynchronizing state until the next
    /// `\r` or `\n` boundary is observed.
    #[inline]
    pub fn on_rx_overflow(&mut self) {
        self.stats.overflow_events = self.stats.overflow_events.saturating_add(1);
        if matches!(self.state, RxState::Synced) {
            self.len = 0;
            self.state = RxState::Resyncing;
            self.stats.dropped_records = self.stats.dropped_records.saturating_add(1);
        }
    }

    /// Feeds a single received byte into the state machine.
    ///
    /// Returns `Some(record)` when a complete, non-empty record terminates at `\r` or `\n` while
    /// synchronized. Empty lines (including the `\n` half of `\r\n`) return `None`.
    pub fn push_byte(&mut self, byte: u8) -> Option<&[u8]> {
        let is_boundary = byte == b'\n' || byte == b'\r';

        match self.state {
            RxState::Resyncing => {
                if is_boundary {
                    self.state = RxState::Synced;
                    self.len = 0;
                }
                None
            }
            RxState::Synced => {
                if is_boundary {
                    if self.len == 0 {
                        return None;
                    }
                    let record_len = self.len;
                    self.len = 0;
                    self.stats.valid_records = self.stats.valid_records.saturating_add(1);
                    Some(&self.buf[..record_len])
                } else if self.len < N {
                    self.buf[self.len] = byte;
                    self.len += 1;
                    None
                } else {
                    self.len = 0;
                    self.state = RxState::Resyncing;
                    self.stats.oversized_records = self.stats.oversized_records.saturating_add(1);
                    self.stats.dropped_records = self.stats.dropped_records.saturating_add(1);
                    None
                }
            }
        }
    }

    /// Feeds a slice of bytes into the receiver, invoking `on_record` once for each valid complete
    /// record discovered.
    pub fn push_chunk(&mut self, bytes: &[u8], mut on_record: impl FnMut(&[u8])) {
        for &byte in bytes {
            if let Some(record) = self.push_byte(byte) {
                on_record(record);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec::Vec;

    use super::*;

    #[test]
    fn resyncs_after_partial_command_and_overflow() {
        let mut rx = UartRecordReceiver::<16>::new();
        let mut records: Vec<Vec<u8>> = Vec::new();

        // Inject half a command, then simulate FIFO overflow.
        rx.push_chunk(b"set ", |r| records.push(r.to_vec()));
        rx.on_rx_overflow();
        assert!(rx.is_resyncing());
        assert!(records.is_empty());

        // Trailing fragment of the corrupted command ends with CRLF split across chunks.
        rx.push_chunk(b"fps 60\r", |r| records.push(r.to_vec()));
        assert!(!rx.is_resyncing());
        assert!(records.is_empty());

        // Second half of CRLF followed by a valid command.
        rx.push_chunk(b"\nping", |r| records.push(r.to_vec()));
        assert!(records.is_empty());
        rx.push_chunk(b"\n", |r| records.push(r.to_vec()));

        assert_eq!(records, std::vec![b"ping".to_vec()]);
        assert_eq!(
            rx.stats(),
            UartRxStats {
                overflow_events: 1,
                oversized_records: 0,
                dropped_records: 1,
                valid_records: 1,
            }
        );
    }

    #[test]
    fn drops_oversized_record_and_recovers_on_next_boundary() {
        let mut rx = UartRecordReceiver::<4>::new();
        let mut records: Vec<Vec<u8>> = Vec::new();

        // 5 bytes exceeds capacity 4 -> discarded until '\n'.
        rx.push_chunk(b"123456\nok\n", |r| records.push(r.to_vec()));

        assert_eq!(records, std::vec![b"ok".to_vec()]);
        assert_eq!(
            rx.stats(),
            UartRxStats {
                overflow_events: 0,
                oversized_records: 1,
                dropped_records: 1,
                valid_records: 1,
            }
        );
    }
}
