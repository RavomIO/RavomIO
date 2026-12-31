//! Boot context, reset reason classification, and `key=value` boot report formatting/parsing.
//!
//! Designed for `#![no_std]` targets without heap allocation. Deliberately excludes any device
//! unique identifiers (MAC address, chip serial, or UUID) so boot logs remain safe to share.

use core::fmt;

/// High-level reset classification derived from MCU reset-reason registers.
///
/// Unknown vendor codes are preserved verbatim in [`ResetCategory::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ResetCategory {
    /// First/cold start (power-on, external reset pin, USB/JTAG/SDIO reset).
    ColdBoot,
    /// Abnormal restart (panic, software crash, watchdog, brownout).
    AbnormalRestart,
    /// Wakeup from low-power/deep-sleep state.
    LowPowerWake,
    /// Unrecognized raw register code preserved as-is.
    Unknown(u32),
}

impl ResetCategory {
    /// Maps an ESP-IDF `esp_reset_reason_t` numeric code (e.g. ESP32-C3) to a [`ResetCategory`].
    #[inline]
    pub const fn from_esp32_c3_raw(code: u32) -> Self {
        match code {
            // ESP_RST_POWERON (1), ESP_RST_EXT (2), ESP_RST_SDIO (10), ESP_RST_USB (11), ESP_RST_JTAG (12)
            1 | 2 | 10 | 11 | 12 => Self::ColdBoot,
            // ESP_RST_SW (3), ESP_RST_PANIC (4), ESP_RST_INT_WDT (5), ESP_RST_TASK_WDT (6),
            // ESP_RST_WDT (7), ESP_RST_BROWNOUT (9)
            3 | 4 | 5 | 6 | 7 | 9 => Self::AbnormalRestart,
            // ESP_RST_DEEPSLEEP (8)
            8 => Self::LowPowerWake,
            other => Self::Unknown(other),
        }
    }

    /// Returns `true` when the boot was caused by an abnormal restart.
    #[inline]
    pub const fn is_abnormal(self) -> bool {
        matches!(self, Self::AbnormalRestart)
    }

    /// Returns whether previously queued operations may be replayed after this reset.
    ///
    /// Abnormal restarts and unknown reset reasons never auto-replay prior operations.
    #[inline]
    pub const fn should_replay_pending_ops(self) -> bool {
        matches!(self, Self::LowPowerWake)
    }

    /// Returns the canonical short label used in structured boot reports.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ColdBoot => "cold",
            Self::AbnormalRestart => "abnormal",
            Self::LowPowerWake => "low_power",
            Self::Unknown(_) => "unknown",
        }
    }
}

/// Aggregated counters grouped by [`ResetCategory`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct BootStats {
    pub cold_boot: u32,
    pub abnormal_restart: u32,
    pub low_power_wake: u32,
    pub unknown: u32,
}

impl BootStats {
    /// Creates zero-initialized counters.
    #[inline]
    pub const fn new() -> Self {
        Self {
            cold_boot: 0,
            abnormal_restart: 0,
            low_power_wake: 0,
            unknown: 0,
        }
    }

    /// Increments the bucket matching `category`.
    #[inline]
    pub fn record(&mut self, category: ResetCategory) {
        match category {
            ResetCategory::ColdBoot => self.cold_boot = self.cold_boot.saturating_add(1),
            ResetCategory::AbnormalRestart => {
                self.abnormal_restart = self.abnormal_restart.saturating_add(1);
            }
            ResetCategory::LowPowerWake => {
                self.low_power_wake = self.low_power_wake.saturating_add(1);
            }
            ResetCategory::Unknown(_) => self.unknown = self.unknown.saturating_add(1),
        }
    }
}

/// Structured boot context record shared across firmware boot logs.
///
/// Optional fields may be omitted by older firmware; [`BootReport::parse_line`] still accepts them.
/// No device unique identifier is stored or emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootReport<'a> {
    pub reset_category: ResetCategory,
    pub raw_reset_code: Option<u32>,
    pub board: Option<&'a str>,
    pub firmware_version: Option<&'a str>,
    pub session_seq: Option<u32>,
}

impl<'a> BootReport<'a> {
    /// Creates a new [`BootReport`] from an ESP-IDF/ESP32-C3 raw reset reason code.
    #[inline]
    pub const fn from_esp32_c3(
        raw_reset_code: u32,
        board: Option<&'a str>,
        firmware_version: Option<&'a str>,
        session_seq: Option<u32>,
    ) -> Self {
        Self {
            reset_category: ResetCategory::from_esp32_c3_raw(raw_reset_code),
            raw_reset_code: Some(raw_reset_code),
            board,
            firmware_version,
            session_seq,
        }
    }

    /// Parses a whitespace-separated `key=value` boot record line.
    ///
    /// Legacy firmware records missing `board`, `fw`, `seq`, or `raw` are still parsed.
    pub fn parse_line(line: &'a str) -> Option<Self> {
        let mut reset_label: Option<&'a str> = None;
        let mut raw_reset_code: Option<u32> = None;
        let mut board: Option<&'a str> = None;
        let mut firmware_version: Option<&'a str> = None;
        let mut session_seq: Option<u32> = None;

        for token in line.split_whitespace() {
            let Some((key, val)) = token.split_once('=') else {
                continue;
            };
            match key {
                "reset" => reset_label = Some(val),
                "raw" => raw_reset_code = val.parse::<u32>().ok(),
                "board" if !val.is_empty() => board = Some(val),
                "fw" if !val.is_empty() => firmware_version = Some(val),
                "seq" => session_seq = val.parse::<u32>().ok(),
                // Intentionally ignore unknown keys (including any unexpected identifiers).
                _ => {}
            }
        }

        let label = reset_label?;
        let reset_category = match label {
            "cold" => ResetCategory::ColdBoot,
            "abnormal" => ResetCategory::AbnormalRestart,
            "low_power" => ResetCategory::LowPowerWake,
            "unknown" => ResetCategory::Unknown(raw_reset_code.unwrap_or(0)),
            _ => ResetCategory::Unknown(raw_reset_code.unwrap_or(0)),
        };

        Some(Self {
            reset_category,
            raw_reset_code,
            board,
            firmware_version,
            session_seq,
        })
    }
}

impl fmt::Display for BootReport<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "reset={}", self.reset_category.as_str())?;
        if let Some(raw) = self.raw_reset_code {
            write!(f, " raw={raw}")?;
        }
        if let Some(board) = self.board {
            write!(f, " board={board}")?;
        }
        if let Some(fw) = self.firmware_version {
            write!(f, " fw={fw}")?;
        }
        if let Some(seq) = self.session_seq {
            write!(f, " seq={seq}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esp32_c3_reset_mapping_and_stats() {
        let mut stats = BootStats::new();
        let samples = [
            (1, ResetCategory::ColdBoot),
            (2, ResetCategory::ColdBoot),
            (4, ResetCategory::AbnormalRestart),
            (6, ResetCategory::AbnormalRestart),
            (8, ResetCategory::LowPowerWake),
            (9, ResetCategory::AbnormalRestart),
            (0xFE, ResetCategory::Unknown(0xFE)),
        ];

        for (raw, expected) in samples {
            let cat = ResetCategory::from_esp32_c3_raw(raw);
            assert_eq!(cat, expected);
            stats.record(cat);
        }

        assert_eq!(stats.cold_boot, 2);
        assert_eq!(stats.abnormal_restart, 3);
        assert_eq!(stats.low_power_wake, 1);
        assert_eq!(stats.unknown, 1);
    }

    #[test]
    fn abnormal_restart_never_replays_pending_ops() {
        assert!(!ResetCategory::AbnormalRestart.should_replay_pending_ops());
        assert!(!ResetCategory::Unknown(99).should_replay_pending_ops());
        assert!(ResetCategory::LowPowerWake.should_replay_pending_ops());
        assert!(!ResetCategory::ColdBoot.should_replay_pending_ops());
    }

    #[test]
    fn parse_legacy_record_missing_optional_fields() {
        let report = BootReport::parse_line("reset=cold").expect("legacy record should parse");
        assert_eq!(report.reset_category, ResetCategory::ColdBoot);
        assert_eq!(report.raw_reset_code, None);
        assert_eq!(report.board, None);
        assert_eq!(report.firmware_version, None);
        assert_eq!(report.session_seq, None);
    }

    #[test]
    fn roundtrip_full_record_and_preserve_unknown_raw() {
        let line = "reset=unknown raw=42 board=esp32c3-mini fw=0.2.0 seq=7";
        let report = BootReport::parse_line(line).expect("full record should parse");
        assert_eq!(report.reset_category, ResetCategory::Unknown(42));
        assert_eq!(report.raw_reset_code, Some(42));
        assert_eq!(report.board, Some("esp32c3-mini"));
        assert_eq!(report.firmware_version, Some("0.2.0"));
        assert_eq!(report.session_seq, Some(7));

        let mut buf = [0u8; 128];
        let mut cursor = SliceWriter::new(&mut buf);
        use core::fmt::Write;
        write!(&mut cursor, "{report}").unwrap();
        assert_eq!(cursor.as_str(), line);
    }

    #[test]
    fn unknown_uid_field_is_ignored() {
        let line = "reset=abnormal raw=4 uid=AA:BB:CC:DD:EE:FF board=esp32c3 fw=0.2.0 seq=3";
        let report = BootReport::parse_line(line).expect("record should parse");
        assert_eq!(report.reset_category, ResetCategory::AbnormalRestart);
        assert!(report.reset_category.is_abnormal());
        assert!(!report.reset_category.should_replay_pending_ops());

        let mut buf = [0u8; 128];
        let mut cursor = SliceWriter::new(&mut buf);
        use core::fmt::Write;
        write!(&mut cursor, "{report}").unwrap();
        assert!(!cursor.as_str().contains("uid="));
        assert!(!cursor.as_str().contains("AA:BB:CC"));
    }

    struct SliceWriter<'a> {
        buf: &'a mut [u8],
        pos: usize,
    }

    impl<'a> SliceWriter<'a> {
        fn new(buf: &'a mut [u8]) -> Self {
            Self { buf, pos: 0 }
        }

        fn as_str(&self) -> &str {
            core::str::from_utf8(&self.buf[..self.pos]).unwrap()
        }
    }

    impl core::fmt::Write for SliceWriter<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let bytes = s.as_bytes();
            let end = self.pos + bytes.len();
            if end > self.buf.len() {
                return Err(core::fmt::Error);
            }
            self.buf[self.pos..end].copy_from_slice(bytes);
            self.pos = end;
            Ok(())
        }
    }
}
