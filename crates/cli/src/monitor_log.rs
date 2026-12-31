//! Rotating raw-byte serial log and incremental UTF-8 terminal decoder.
//!
//! Raw serial bytes are persisted untouched into size-bounded rotating files so
//! mixed non-UTF-8 bytes, split multibyte UTF-8 sequences, and overlong lines
//! remain byte-for-byte recoverable. Terminal display decoding is decoupled and
//! carries incomplete UTF-8 tails across read boundaries.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Default maximum bytes per log file (1 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 1024 * 1024;
/// Default number of rotated backup files retained alongside the active log.
pub const DEFAULT_MAX_FILES: usize = 5;

/// Returns the rotated backup path for `base` and 1-based `index` (e.g. `serial.log.1`).
pub fn rotated_path(base: &Path, index: usize) -> PathBuf {
    let mut name = base
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".{index}"));
    match base.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

/// Size-bounded rotating writer that persists exact raw bytes.
#[derive(Debug)]
pub struct RotatingRawLog {
    base_path: PathBuf,
    max_bytes: u64,
    max_files: usize,
    current_size: u64,
    file: File,
}

impl RotatingRawLog {
    pub fn new(base_path: PathBuf, max_bytes: u64, max_files: usize) -> io::Result<Self> {
        if max_bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_bytes must be greater than zero",
            ));
        }
        if let Some(parent) = base_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&base_path)?;
        let current_size = file.metadata()?.len();
        Ok(Self {
            base_path,
            max_bytes,
            max_files,
            current_size,
            file,
        })
    }

    pub fn write_raw(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            if self.current_size >= self.max_bytes {
                self.rotate()?;
            }
            let remaining_cap = (self.max_bytes - self.current_size) as usize;
            let chunk_len = data.len().min(remaining_cap);
            self.file.write_all(&data[..chunk_len])?;
            self.current_size += chunk_len as u64;
            data = &data[chunk_len..];
        }
        Ok(())
    }

    pub fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;
        if self.max_files == 0 {
            self.file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.base_path)?;
            self.current_size = 0;
            return Ok(());
        }

        let oldest = rotated_path(&self.base_path, self.max_files);
        if oldest.exists() {
            fs::remove_file(&oldest)?;
        }
        for idx in (1..self.max_files).rev() {
            let src = rotated_path(&self.base_path, idx);
            if src.exists() {
                let dst = rotated_path(&self.base_path, idx + 1);
                fs::rename(src, dst)?;
            }
        }
        if self.base_path.exists() {
            let first = rotated_path(&self.base_path, 1);
            fs::rename(&self.base_path, first)?;
        }
        self.file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.base_path)?;
        self.current_size = 0;
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }

    #[cfg(test)]
    pub fn current_size(&self) -> u64 {
        self.current_size
    }
}

/// Incremental UTF-8 decoder that buffers incomplete multibyte tails across chunks.
#[derive(Default)]
pub struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        let mut owned = Vec::new();
        let buf: &[u8] = if self.pending.is_empty() {
            bytes
        } else {
            owned.extend_from_slice(&self.pending);
            owned.extend_from_slice(bytes);
            self.pending.clear();
            &owned
        };

        let mut out = String::new();
        let mut rest = buf;
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        // SAFETY: guaranteed valid UTF-8 by `from_utf8`.
                        let valid = std::str::from_utf8(&rest[..valid_up_to]).unwrap();
                        out.push_str(valid);
                    }
                    if let Some(error_len) = err.error_len() {
                        out.push('\u{FFFD}');
                        rest = &rest[valid_up_to + error_len..];
                    } else {
                        self.pending.extend_from_slice(&rest[valid_up_to..]);
                        break;
                    }
                }
            }
        }
        out
    }

    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            String::new()
        } else {
            self.pending.clear();
            "\u{FFFD}".to_owned()
        }
    }
}

fn unix_timestamp_prefix() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("[{}.{:03}] ", dur.as_secs(), dur.subsec_millis())
}

/// Tees raw serial chunks to a rotating raw log and a separate terminal writer.
pub struct MonitorTee<W: Write> {
    raw_log: RotatingRawLog,
    decoder: Utf8StreamDecoder,
    terminal: W,
    timestamp: bool,
    at_line_start: bool,
}

impl<W: Write> MonitorTee<W> {
    pub fn new(raw_log: RotatingRawLog, terminal: W, timestamp: bool) -> Self {
        Self {
            raw_log,
            decoder: Utf8StreamDecoder::default(),
            terminal,
            timestamp,
            at_line_start: true,
        }
    }

    pub fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.raw_log.write_raw(bytes)?;
        let decoded = self.decoder.push(bytes);
        self.write_terminal(&decoded)
    }

    fn write_terminal(&mut self, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if !self.timestamp {
            return self.terminal.write_all(text.as_bytes());
        }
        for seg in text.split_inclusive('\n') {
            if self.at_line_start {
                let prefix = unix_timestamp_prefix();
                self.terminal.write_all(prefix.as_bytes())?;
            }
            self.terminal.write_all(seg.as_bytes())?;
            self.at_line_start = seg.ends_with('\n');
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        let tail = self.decoder.finish();
        self.write_terminal(&tail)?;
        self.terminal.flush()?;
        self.raw_log.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn read_chronological(base: &Path, max_files: usize) -> Vec<u8> {
        let mut all = Vec::new();
        for idx in (1..=max_files).rev() {
            let p = rotated_path(base, idx);
            if p.exists() {
                all.extend_from_slice(&fs::read(p).unwrap());
            }
        }
        if base.exists() {
            all.extend_from_slice(&fs::read(base).unwrap());
        }
        all
    }

    #[test]
    fn mixed_non_utf8_split_cjk_and_overlong_line_roundtrip() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("serial.log");
        let log = RotatingRawLog::new(base.clone(), 64, 16).unwrap();
        let mut term = Vec::new();
        let mut tee = MonitorTee::new(log, &mut term, false);

        // "你好" is 6 UTF-8 bytes: split across two chunks.
        let cjk = "你好".as_bytes();
        let mut expected_raw = Vec::new();
        let chunk1: Vec<u8> = [b"boot ".as_slice(), &cjk[..2]].concat();
        let chunk2: Vec<u8> = [&cjk[2..], b" \xff\xfe ".as_slice()].concat();
        let overlong = [b'A'; 150];
        let tail = b"end\xf0"; // incomplete 4-byte UTF-8 tail at exit

        for c in [&chunk1[..], &chunk2[..], &overlong[..], tail.as_slice()] {
            expected_raw.extend_from_slice(c);
            tee.write_chunk(c).unwrap();
        }
        tee.finish().unwrap();

        let restored = read_chronological(&base, 16);
        assert_eq!(restored, expected_raw, "raw bytes must be 100% recoverable");

        let term_text = String::from_utf8(term).expect("terminal output must be valid UTF-8");
        assert!(term_text.contains("boot 你好 "));
        assert!(term_text.contains('\u{FFFD}'));
        assert!(term_text.contains(&"A".repeat(150)));
        assert!(term_text.ends_with("end\u{FFFD}"));
    }

    #[test]
    fn rotation_bounds_file_size_and_history_count() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("gui.log");
        let mut log = RotatingRawLog::new(base.clone(), 10, 2).unwrap();

        for ch in *b"0123" {
            log.write_raw(&[ch; 10]).unwrap();
        }
        log.flush().unwrap();

        assert_eq!(fs::read(&base).unwrap(), vec![b'3'; 10]);
        assert_eq!(fs::read(rotated_path(&base, 1)).unwrap(), vec![b'2'; 10]);
        assert_eq!(fs::read(rotated_path(&base, 2)).unwrap(), vec![b'1'; 10]);
        assert!(!rotated_path(&base, 3).exists());
        assert_eq!(log.current_size(), 10);
    }

    #[test]
    fn zero_max_bytes_returns_error() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("bad.log");
        let err = RotatingRawLog::new(base, 0, 1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn disk_write_failure_is_propagated() {
        let dir = tempdir().unwrap();
        let dir_as_file = dir.path().join("is_a_dir");
        fs::create_dir(&dir_as_file).unwrap();
        let err = RotatingRawLog::new(dir_as_file, 16, 1).unwrap_err();
        assert!(err.kind() == io::ErrorKind::IsADirectory || err.raw_os_error().is_some());
    }

    #[test]
    fn timestamp_prefix_added_only_to_terminal() {
        let dir = tempdir().unwrap();
        let base = dir.path().join("ts.log");
        let log = RotatingRawLog::new(base.clone(), 1024, 2).unwrap();
        let mut term = Vec::new();
        let mut tee = MonitorTee::new(log, &mut term, true);
        tee.write_chunk(b"hello\nworld\n").unwrap();
        tee.finish().unwrap();

        assert_eq!(fs::read(&base).unwrap(), b"hello\nworld\n");
        let term_text = String::from_utf8(term).unwrap();
        let lines: Vec<&str> = term_text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with('[') && lines[0].ends_with("] hello"));
        assert!(lines[1].starts_with('[') && lines[1].ends_with("] world"));
    }
}
