//! `#![no_std]`, zero-heap device message channels with explicit delivery policies.
//!
//! Inspired by Zephyr zbus, device messages are separated by delivery semantics:
//! - [`DeliveryPolicy::LatestOnly`]: high-frequency telemetry (e.g. sensors) coalesces to the
//!   most recent value so fast producers never stall waiting for consumers.
//! - [`DeliveryPolicy::ReliableFifo`]: alerts and command acknowledgements are delivered in FIFO
//!   order and never silently overwrite unread entries; a full queue returns
//!   [`PublishError::QueueFull`] and increments [`ChannelStats::dropped`].
//!
//! Slow consumers (such as a logger) are isolated via separate per-consumer channels
//! (see [`IsolatedFanout`]), so a backed-up log queue never blocks the UI consumer.

/// Delivery policy declared for a device message channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DeliveryPolicy {
    /// Keep only the newest value; publishing over an unread value coalesces it.
    LatestOnly,
    /// Preserve every message in FIFO order; reject new publishes when full instead of overwriting.
    ReliableFifo,
}

/// Outcome of a successful [`MessageChannel::publish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PublishOutcome {
    /// Message was stored without overwriting an unread entry.
    Queued,
    /// Message replaced an unread entry in a [`DeliveryPolicy::LatestOnly`] channel.
    Coalesced,
}

/// Error returned when a message cannot be accepted without silent overwrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PublishError {
    /// [`DeliveryPolicy::ReliableFifo`] queue is at capacity; the message was dropped.
    QueueFull,
}

/// Per-channel delivery, coalescing, drop, and backlog statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ChannelStats {
    /// Total accepted messages (queued or coalesced).
    pub published: u64,
    /// Total messages retrieved by the consumer.
    pub delivered: u64,
    /// Number of unread values overwritten by newer values in `LatestOnly` mode.
    pub coalesced: u64,
    /// Number of messages rejected because a `ReliableFifo` queue was full.
    pub dropped: u64,
    /// Current number of unread messages in the channel.
    pub backlog: usize,
    /// Peak backlog observed since creation or last [`MessageChannel::reset_stats`].
    pub high_water_mark: usize,
}

/// Fixed-capacity `#![no_std]` message channel with an explicit [`DeliveryPolicy`].
#[derive(Debug, Clone)]
pub struct MessageChannel<T: Copy, const N: usize> {
    policy: DeliveryPolicy,
    buf: [Option<T>; N],
    head: usize,
    len: usize,
    stats: ChannelStats,
}

impl<T: Copy, const N: usize> MessageChannel<T, N> {
    /// Creates a [`DeliveryPolicy::LatestOnly`] channel for coalescing telemetry.
    pub const fn new_latest() -> Self {
        Self::new(DeliveryPolicy::LatestOnly)
    }

    /// Creates a [`DeliveryPolicy::ReliableFifo`] channel for alerts and acknowledgements.
    pub const fn new_reliable() -> Self {
        Self::new(DeliveryPolicy::ReliableFifo)
    }

    /// Creates a channel with the given [`DeliveryPolicy`].
    pub const fn new(policy: DeliveryPolicy) -> Self {
        Self {
            policy,
            buf: [None; N],
            head: 0,
            len: 0,
            stats: ChannelStats {
                published: 0,
                delivered: 0,
                coalesced: 0,
                dropped: 0,
                backlog: 0,
                high_water_mark: 0,
            },
        }
    }

    /// Returns the configured [`DeliveryPolicy`].
    #[inline]
    pub const fn policy(&self) -> DeliveryPolicy {
        self.policy
    }

    /// Returns `true` when there are no unread messages.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns a snapshot of the channel statistics.
    #[inline]
    pub const fn stats(&self) -> ChannelStats {
        self.stats
    }

    /// Resets cumulative counters while keeping current `backlog` accurate.
    pub fn reset_stats(&mut self) {
        self.stats = ChannelStats {
            published: 0,
            delivered: 0,
            coalesced: 0,
            dropped: 0,
            backlog: self.len,
            high_water_mark: self.len,
        };
    }

    /// Publishes a message according to the channel's [`DeliveryPolicy`].
    pub fn publish(&mut self, msg: T) -> Result<PublishOutcome, PublishError> {
        if N == 0 {
            self.stats.dropped = self.stats.dropped.saturating_add(1);
            return Err(PublishError::QueueFull);
        }

        match self.policy {
            DeliveryPolicy::LatestOnly => {
                let outcome = if self.len > 0 {
                    self.stats.coalesced = self.stats.coalesced.saturating_add(1);
                    PublishOutcome::Coalesced
                } else {
                    self.len = 1;
                    PublishOutcome::Queued
                };
                self.buf[0] = Some(msg);
                self.head = 0;
                self.stats.published = self.stats.published.saturating_add(1);
                self.stats.backlog = self.len;
                if self.len > self.stats.high_water_mark {
                    self.stats.high_water_mark = self.len;
                }
                Ok(outcome)
            }
            DeliveryPolicy::ReliableFifo => {
                if self.len == N {
                    self.stats.dropped = self.stats.dropped.saturating_add(1);
                    return Err(PublishError::QueueFull);
                }
                let tail = (self.head + self.len) % N;
                self.buf[tail] = Some(msg);
                self.len += 1;
                self.stats.published = self.stats.published.saturating_add(1);
                self.stats.backlog = self.len;
                if self.len > self.stats.high_water_mark {
                    self.stats.high_water_mark = self.len;
                }
                Ok(PublishOutcome::Queued)
            }
        }
    }

    /// Receives the next available message, or `None` if the channel is empty.
    pub fn recv(&mut self) -> Option<T> {
        if self.len == 0 || N == 0 {
            return None;
        }
        let msg = self.buf[self.head].take();
        if self.policy == DeliveryPolicy::ReliableFifo {
            self.head = (self.head + 1) % N;
        }
        self.len -= 1;
        self.stats.delivered = self.stats.delivered.saturating_add(1);
        self.stats.backlog = self.len;
        msg
    }
}

/// Fan-out helper isolating a fast primary consumer (e.g. UI) from a slow secondary consumer
/// (e.g. logger).
///
/// Publishing never blocks either consumer; a full secondary queue only increments its own
/// [`ChannelStats::dropped`] counter.
#[derive(Debug, Clone)]
pub struct IsolatedFanout<T: Copy, const P: usize, const S: usize> {
    /// Primary consumer channel (e.g. UI).
    pub primary: MessageChannel<T, P>,
    /// Secondary consumer channel (e.g. slow log sink).
    pub secondary: MessageChannel<T, S>,
}

impl<T: Copy, const P: usize, const S: usize> IsolatedFanout<T, P, S> {
    /// Creates an isolated fan-out pair with independent delivery policies.
    pub const fn new(primary_policy: DeliveryPolicy, secondary_policy: DeliveryPolicy) -> Self {
        Self {
            primary: MessageChannel::new(primary_policy),
            secondary: MessageChannel::new(secondary_policy),
        }
    }

    /// Publishes `msg` to both consumers independently without blocking either.
    pub fn publish(
        &mut self,
        msg: T,
    ) -> (
        Result<PublishOutcome, PublishError>,
        Result<PublishOutcome, PublishError>,
    ) {
        (self.primary.publish(msg), self.secondary.publish(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_only_coalesces_high_frequency_telemetry() {
        let mut ch: MessageChannel<u32, 1> = MessageChannel::new_latest();

        assert_eq!(ch.publish(10), Ok(PublishOutcome::Queued));
        assert_eq!(ch.publish(20), Ok(PublishOutcome::Coalesced));
        assert_eq!(ch.publish(30), Ok(PublishOutcome::Coalesced));

        let stats = ch.stats();
        assert_eq!(stats.published, 3);
        assert_eq!(stats.coalesced, 2);
        assert_eq!(stats.dropped, 0);
        assert_eq!(stats.backlog, 1);
        assert_eq!(stats.high_water_mark, 1);

        assert_eq!(ch.recv(), Some(30));
        assert_eq!(ch.recv(), None);

        let stats = ch.stats();
        assert_eq!(stats.delivered, 1);
        assert_eq!(stats.backlog, 0);
    }

    #[test]
    fn reliable_fifo_never_silently_overwrites_alerts_or_acks() {
        let mut ch: MessageChannel<u8, 2> = MessageChannel::new_reliable();

        assert_eq!(ch.publish(1), Ok(PublishOutcome::Queued));
        assert_eq!(ch.publish(2), Ok(PublishOutcome::Queued));
        assert_eq!(ch.publish(3), Err(PublishError::QueueFull));

        let stats = ch.stats();
        assert_eq!(stats.published, 2);
        assert_eq!(stats.coalesced, 0);
        assert_eq!(stats.dropped, 1);
        assert_eq!(stats.backlog, 2);
        assert_eq!(stats.high_water_mark, 2);

        assert_eq!(ch.recv(), Some(1));
        assert_eq!(ch.publish(4), Ok(PublishOutcome::Queued));
        assert_eq!(ch.recv(), Some(2));
        assert_eq!(ch.recv(), Some(4));
        assert_eq!(ch.recv(), None);

        let stats = ch.stats();
        assert_eq!(stats.delivered, 3);
        assert_eq!(stats.backlog, 0);
    }

    #[test]
    fn slow_log_consumer_does_not_block_ui_consumer() {
        let mut fanout: IsolatedFanout<u16, 1, 2> =
            IsolatedFanout::new(DeliveryPolicy::LatestOnly, DeliveryPolicy::ReliableFifo);

        // Publish 4 updates while the log consumer never drains.
        assert_eq!(
            fanout.publish(100),
            (Ok(PublishOutcome::Queued), Ok(PublishOutcome::Queued))
        );
        assert_eq!(
            fanout.publish(101),
            (Ok(PublishOutcome::Coalesced), Ok(PublishOutcome::Queued))
        );
        assert_eq!(
            fanout.publish(102),
            (Ok(PublishOutcome::Coalesced), Err(PublishError::QueueFull))
        );
        assert_eq!(
            fanout.publish(103),
            (Ok(PublishOutcome::Coalesced), Err(PublishError::QueueFull))
        );

        // UI still receives the latest value without being blocked or losing drops.
        assert_eq!(fanout.primary.recv(), Some(103));
        assert_eq!(fanout.primary.stats().coalesced, 3);
        assert_eq!(fanout.primary.stats().dropped, 0);

        // Slow log queue reports its own drops and backlog.
        let log_stats = fanout.secondary.stats();
        assert_eq!(log_stats.dropped, 2);
        assert_eq!(log_stats.backlog, 2);
        assert_eq!(log_stats.high_water_mark, 2);
    }

    #[test]
    fn reset_stats_preserves_current_backlog() {
        let mut ch: MessageChannel<u8, 4> = MessageChannel::new_reliable();
        assert_eq!(ch.publish(7), Ok(PublishOutcome::Queued));
        ch.reset_stats();
        let stats = ch.stats();
        assert_eq!(stats.published, 0);
        assert_eq!(stats.delivered, 0);
        assert_eq!(stats.dropped, 0);
        assert_eq!(stats.coalesced, 0);
        assert_eq!(stats.backlog, 1);
        assert_eq!(stats.high_water_mark, 1);
    }
}
