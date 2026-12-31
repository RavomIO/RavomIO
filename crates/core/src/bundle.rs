//! Independent resource bundle compatibility validation and startup fallback.
//!
//! # Integrity note
//! The embedded CRC32 checksum is **only** intended to detect accidental
//! corruption (bit flips, partial writes, or mismatched updates). It is not a
//! cryptographic signature and does not protect against intentional tampering.

use std::fmt;

/// Magic bytes identifying a RavomIO resource bundle.
pub const BUNDLE_MAGIC: [u8; 4] = *b"RMBD";
/// Currently supported major bundle format version.
pub const BUNDLE_VERSION_MAJOR: u16 = 1;
/// Currently supported maximum minor bundle format version.
pub const BUNDLE_VERSION_MINOR: u16 = 0;

/// Fixed size of the bundle header in bytes.
///
/// Layout (little-endian):
/// - `0..4`: magic (`RMBD`)
/// - `4..6`: major version (`u16`)
/// - `6..8`: minor version (`u16`)
/// - `8..10`: entry count (`u16`)
/// - `10..12`: reserved (`u16`, must be 0)
/// - `12..16`: total bundle length in bytes (`u32`)
/// - `16..20`: CRC32 checksum over the bundle with bytes `16..20` zeroed (`u32`)
pub const HEADER_SIZE: usize = 20;

/// Fixed size of each index entry in bytes.
///
/// Layout (little-endian):
/// - `0..4`: resource id (`u32`)
/// - `4..8`: byte offset from start of bundle (`u32`)
/// - `8..12`: byte length (`u32`)
pub const ENTRY_SIZE: usize = 12;

/// Built-in minimal fallback error message displayed when a bundle is rejected.
pub const FALLBACK_ERROR_SCREEN: &str = "ASSET BUNDLE INCOMPATIBLE - SAFE FALLBACK";

/// Validation errors returned when checking a resource bundle at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleError {
    /// Input is shorter than the header or the declared total length.
    Truncated { expected: usize, actual: usize },
    /// Magic header does not match [`BUNDLE_MAGIC`].
    BadMagic,
    /// Bundle major version is older than supported.
    VersionTooOld { found: u16, min_supported: u16 },
    /// Bundle major or minor version is newer than supported.
    VersionTooNew {
        found_major: u16,
        found_minor: u16,
        max_major: u16,
        max_minor: u16,
    },
    /// Input length is larger than the declared `total_len`.
    LengthMismatch { declared: usize, actual: usize },
    /// Entry table or entry payload range falls outside bundle bounds.
    IndexOutOfBounds { index: usize },
    /// CRC32 checksum does not match; indicates accidental corruption.
    ChecksumMismatch { expected: u32, actual: u32 },
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated { expected, actual } => {
                write!(f, "bundle truncated: expected {expected} bytes, got {actual}")
            }
            Self::BadMagic => write!(f, "bundle magic mismatch"),
            Self::VersionTooOld {
                found,
                min_supported,
            } => write!(
                f,
                "bundle version {found} is older than supported {min_supported}"
            ),
            Self::VersionTooNew {
                found_major,
                found_minor,
                max_major,
                max_minor,
            } => write!(
                f,
                "bundle version {found_major}.{found_minor} is newer than supported {max_major}.{max_minor}"
            ),
            Self::LengthMismatch { declared, actual } => {
                write!(f, "bundle length mismatch: declared {declared}, got {actual}")
            }
            Self::IndexOutOfBounds { index } => {
                write!(f, "bundle entry {index} out of bounds")
            }
            Self::ChecksumMismatch { expected, actual } => {
                write!(
                    f,
                    "bundle checksum mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
                )
            }
        }
    }
}

impl std::error::Error for BundleError {}

/// Parsed bundle header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleHeader {
    pub major: u16,
    pub minor: u16,
    pub entry_count: u16,
    pub total_len: u32,
    pub checksum: u32,
}

/// Parsed bundle index entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleEntry {
    pub id: u32,
    pub offset: u32,
    pub len: u32,
}

/// A validated view over an independent resource bundle buffer.
#[derive(Debug, Clone, Copy)]
pub struct ValidatedBundle<'a> {
    bytes: &'a [u8],
    header: BundleHeader,
}

impl<'a> ValidatedBundle<'a> {
    pub fn header(&self) -> BundleHeader {
        self.header
    }

    pub fn entry_count(&self) -> usize {
        self.header.entry_count as usize
    }

    pub fn entry(&self, index: usize) -> Option<BundleEntry> {
        if index >= self.entry_count() {
            return None;
        }
        let base = HEADER_SIZE + index * ENTRY_SIZE;
        Some(BundleEntry {
            id: read_u32(self.bytes, base),
            offset: read_u32(self.bytes, base + 4),
            len: read_u32(self.bytes, base + 8),
        })
    }

    pub fn entry_bytes(&self, index: usize) -> Option<&'a [u8]> {
        let entry = self.entry(index)?;
        let start = entry.offset as usize;
        let end = start.checked_add(entry.len as usize)?;
        self.bytes.get(start..end)
    }
}

/// Startup decision after inspecting an external resource bundle.
#[derive(Debug)]
pub enum StartupBundleState<'a> {
    /// Bundle passed version, bounds, and accidental-corruption checks.
    Ready(ValidatedBundle<'a>),
    /// Bundle was rejected; stay running with the built-in error screen.
    FallbackError {
        reason: BundleError,
        screen: &'static str,
    },
}

/// Computes an IEEE 802.3 CRC32 checksum.
///
/// Used solely to detect accidental corruption, not for cryptographic security.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Computes the CRC32 over `bytes` with the header checksum field (`16..20`) zeroed.
fn bundle_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for (idx, &byte) in bytes.iter().enumerate() {
        let b = if (16..20).contains(&idx) { 0 } else { byte };
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Encodes an independent resource bundle with header, index table, and CRC32.
pub fn encode_bundle(major: u16, minor: u16, entries: &[(u32, &[u8])]) -> Vec<u8> {
    let data_start = HEADER_SIZE + entries.len() * ENTRY_SIZE;
    let payload_len: usize = entries.iter().map(|(_, data)| data.len()).sum();
    let total_len = data_start + payload_len;

    let mut out = vec![0u8; total_len];
    out[0..4].copy_from_slice(&BUNDLE_MAGIC);
    out[4..6].copy_from_slice(&major.to_le_bytes());
    out[6..8].copy_from_slice(&minor.to_le_bytes());
    out[8..10].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    out[12..16].copy_from_slice(&(total_len as u32).to_le_bytes());

    let mut cursor = data_start;
    for (i, (id, data)) in entries.iter().enumerate() {
        let base = HEADER_SIZE + i * ENTRY_SIZE;
        out[base..base + 4].copy_from_slice(&id.to_le_bytes());
        out[base + 4..base + 8].copy_from_slice(&(cursor as u32).to_le_bytes());
        out[base + 8..base + 12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        out[cursor..cursor + data.len()].copy_from_slice(data);
        cursor += data.len();
    }

    let checksum = bundle_crc32(&out);
    out[16..20].copy_from_slice(&checksum.to_le_bytes());
    out
}

/// Validates a resource bundle header, version, bounds, and CRC32 checksum.
pub fn validate_bundle(
    bytes: &[u8],
    expected_major: u16,
    max_minor: u16,
) -> Result<ValidatedBundle<'_>, BundleError> {
    if bytes.len() < HEADER_SIZE {
        return Err(BundleError::Truncated {
            expected: HEADER_SIZE,
            actual: bytes.len(),
        });
    }
    if bytes[0..4] != BUNDLE_MAGIC {
        return Err(BundleError::BadMagic);
    }

    let major = read_u16(bytes, 4);
    let minor = read_u16(bytes, 6);
    if major < expected_major {
        return Err(BundleError::VersionTooOld {
            found: major,
            min_supported: expected_major,
        });
    }
    if major > expected_major || minor > max_minor {
        return Err(BundleError::VersionTooNew {
            found_major: major,
            found_minor: minor,
            max_major: expected_major,
            max_minor,
        });
    }

    let entry_count = read_u16(bytes, 8);
    let total_len = read_u32(bytes, 12);
    let checksum = read_u32(bytes, 16);
    let declared = total_len as usize;

    if bytes.len() < declared {
        return Err(BundleError::Truncated {
            expected: declared,
            actual: bytes.len(),
        });
    }
    if bytes.len() > declared {
        return Err(BundleError::LengthMismatch {
            declared,
            actual: bytes.len(),
        });
    }

    let table_len = (entry_count as usize)
        .checked_mul(ENTRY_SIZE)
        .ok_or(BundleError::IndexOutOfBounds { index: 0 })?;
    let data_start = HEADER_SIZE
        .checked_add(table_len)
        .ok_or(BundleError::IndexOutOfBounds { index: 0 })?;
    if data_start > declared {
        return Err(BundleError::IndexOutOfBounds { index: 0 });
    }

    for i in 0..entry_count as usize {
        let base = HEADER_SIZE + i * ENTRY_SIZE;
        let offset = read_u32(bytes, base + 4) as usize;
        let len = read_u32(bytes, base + 8) as usize;
        let end = offset
            .checked_add(len)
            .ok_or(BundleError::IndexOutOfBounds { index: i })?;
        if offset < data_start || end > declared {
            return Err(BundleError::IndexOutOfBounds { index: i });
        }
    }

    let actual_crc = bundle_crc32(bytes);
    if actual_crc != checksum {
        return Err(BundleError::ChecksumMismatch {
            expected: checksum,
            actual: actual_crc,
        });
    }

    Ok(ValidatedBundle {
        bytes,
        header: BundleHeader {
            major,
            minor,
            entry_count,
            total_len,
            checksum,
        },
    })
}

/// Validates a bundle at startup and falls back to the built-in error screen
/// on any incompatibility or accidental corruption instead of rebooting.
pub fn select_bundle_or_fallback(
    bytes: &[u8],
    expected_major: u16,
    max_minor: u16,
) -> StartupBundleState<'_> {
    match validate_bundle(bytes, expected_major, max_minor) {
        Ok(bundle) => StartupBundleState::Ready(bundle),
        Err(reason) => StartupBundleState::FallbackError {
            reason,
            screen: FALLBACK_ERROR_SCREEN,
        },
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn valid_bundle_round_trip() {
        let bundle = encode_bundle(
            BUNDLE_VERSION_MAJOR,
            BUNDLE_VERSION_MINOR,
            &[(1, b"font-a"), (2, b"icon-b")],
        );
        let validated =
            validate_bundle(&bundle, BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR).unwrap();
        assert_eq!(validated.entry_count(), 2);
        assert_eq!(validated.entry_bytes(0), Some(&b"font-a"[..]));
        assert_eq!(validated.entry_bytes(1), Some(&b"icon-b"[..]));
        assert_eq!(validated.entry_bytes(2), None);
    }

    #[test]
    fn rejects_old_bundle_version() {
        let old = encode_bundle(0, 9, &[(1, b"old")]);
        let err = validate_bundle(&old, BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR).unwrap_err();
        assert_eq!(
            err,
            BundleError::VersionTooOld {
                found: 0,
                min_supported: 1
            }
        );
    }

    #[test]
    fn rejects_future_bundle_version() {
        let future_major = encode_bundle(2, 0, &[(1, b"new")]);
        assert!(matches!(
            validate_bundle(&future_major, BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR),
            Err(BundleError::VersionTooNew {
                found_major: 2,
                found_minor: 0,
                ..
            })
        ));

        let future_minor = encode_bundle(1, 3, &[(1, b"new")]);
        assert!(matches!(
            validate_bundle(&future_minor, BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR),
            Err(BundleError::VersionTooNew {
                found_major: 1,
                found_minor: 3,
                ..
            })
        ));
    }

    #[test]
    fn rejects_truncated_header_and_payload() {
        assert!(matches!(
            validate_bundle(&[0u8; 4], BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR),
            Err(BundleError::Truncated {
                expected: HEADER_SIZE,
                actual: 4
            })
        ));

        let bundle = encode_bundle(BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR, &[(1, b"payload")]);
        let truncated = &bundle[..bundle.len() - 2];
        assert!(matches!(
            validate_bundle(truncated, BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR),
            Err(BundleError::Truncated { .. })
        ));
    }

    #[test]
    fn rejects_same_length_accidental_corruption() {
        let mut bundle = encode_bundle(
            BUNDLE_VERSION_MAJOR,
            BUNDLE_VERSION_MINOR,
            &[(1, b"important-glyphs")],
        );
        let last = bundle.len() - 1;
        bundle[last] ^= 0x01;
        let err = validate_bundle(&bundle, BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR).unwrap_err();
        assert!(matches!(err, BundleError::ChecksumMismatch { .. }));
    }

    #[test]
    fn rejects_out_of_bounds_entry_index() {
        let mut bundle = encode_bundle(BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR, &[(1, b"abc")]);
        let bad_len = (bundle.len() as u32) + 10;
        let len_offset = HEADER_SIZE + 8;
        bundle[len_offset..len_offset + 4].copy_from_slice(&bad_len.to_le_bytes());
        let crc = bundle_crc32(&bundle);
        bundle[16..20].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(
            validate_bundle(&bundle, BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR).unwrap_err(),
            BundleError::IndexOutOfBounds { index: 0 }
        );
    }

    #[test]
    fn fallback_displays_error_without_panic() {
        let mut bundle = encode_bundle(BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR, &[(1, b"data")]);
        bundle.pop();
        match select_bundle_or_fallback(&bundle, BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR) {
            StartupBundleState::Ready(_) => panic!("expected fallback error screen"),
            StartupBundleState::FallbackError { reason, screen } => {
                assert!(matches!(reason, BundleError::Truncated { .. }));
                assert_eq!(screen, FALLBACK_ERROR_SCREEN);
            }
        }
    }

    #[test]
    fn measures_validation_time_64k() {
        let payload = vec![0x5au8; 64 * 1024];
        let bundle = encode_bundle(
            BUNDLE_VERSION_MAJOR,
            BUNDLE_VERSION_MINOR,
            &[(42, &payload)],
        );
        let start = Instant::now();
        let validated =
            validate_bundle(&bundle, BUNDLE_VERSION_MAJOR, BUNDLE_VERSION_MINOR).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(validated.entry_bytes(0).unwrap().len(), 64 * 1024);
        eprintln!(
            "validate_bundle(64 KiB) elapsed: {} us",
            elapsed.as_micros()
        );
    }
}
