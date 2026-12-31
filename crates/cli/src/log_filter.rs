//! Module-based log filtering with cross-chunk line assembly and bounded backpressure.
//!
//! When enabled via `mio monitor --filter <modules>`, device output is assembled into
//! lines, filtered by module tag without reordering, and buffered in a bounded queue
//! so a slow terminal cannot cause unbounded memory growth. Dropped lines are reported
//! explicitly with `[mio] dropped <N> lines (queue=<cap>)`.

use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    sync::{Arc, Condvar, Mutex},
    thread,
};

/// Default maximum number of filtered lines buffered before dropping older lines.
pub const DEFAULT_MAX_QUEUE: usize = 256;

/// Default maximum bytes kept in the incomplete-line buffer before forcing a flush.
pub const DEFAULT_MAX_LINE_BYTES: usize = 4096;

/// Parses a comma-separated list of module names into normalized lowercase tokens.
pub fn parse_modules(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let name = part.trim().to_ascii_lowercase();
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Extracts a module name from common embedded log line prefixes:
/// - `[render] frame=1` -> `Some("render")`
/// - `input: key=ok` -> `Some("input")`
/// - `INFO [render] draw` -> `Some("render")`
/// - `WARN input: bounce` -> `Some("input")`
pub fn classify_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = match trimmed.split_once(' ') {
        Some((head, tail))
            if matches!(
                head.to_ascii_uppercase().as_str(),
                "TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR"
            ) =>
        {
            tail.trim_start()
        }
        _ => trimmed,
    };

    if let Some(after_open) = rest.strip_prefix('[') {
        let (module, _) = after_open.split_once(']')?;
        let module = module.trim();
        return (!module.is_empty()).then_some(module);
    }

    if let Some((head, _)) = rest.split_once(':') {
        let head = head.trim();
        if !head.is_empty()
            && !head.contains(' ')
            && head
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Some(head);
        }
    }

    None
}

/// Line filter matching normalized module names. An empty module list matches all lines.
#[derive(Debug, Clone)]
pub struct LineFilter {
    modules: Vec<String>,
}

impl LineFilter {
    pub fn new(modules: Vec<String>) -> Self {
        Self { modules }
    }

    pub fn from_csv(raw: &str) -> Self {
        Self::new(parse_modules(raw))
    }

    pub fn matches(&self, line: &str) -> bool {
        if self.modules.is_empty() {
            return true;
        }
        let Some(module) = classify_line(line) else {
            return false;
        };
        let lower = module.to_ascii_lowercase();
        self.modules.iter().any(|m| m == &lower)
    }
}

/// Reassembles complete lines across arbitrary byte chunks with a bounded partial buffer.
#[derive(Debug)]
pub struct LineAssembler {
    buf: Vec<u8>,
    max_line_bytes: usize,
}

impl LineAssembler {
    pub fn new(max_line_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_line_bytes: max_line_bytes.max(1),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for &byte in chunk {
            if byte == b'\n' {
                lines.push(self.take_line());
            } else {
                self.buf.push(byte);
                if self.buf.len() >= self.max_line_bytes {
                    lines.push(self.take_line());
                }
            }
        }
        lines
    }

    pub fn flush(&mut self) -> Option<String> {
        if self.buf.is_empty() {
            None
        } else {
            Some(self.take_line())
        }
    }

    fn take_line(&mut self) -> String {
        if self.buf.last() == Some(&b'\r') {
            self.buf.pop();
        }
        let s = String::from_utf8_lossy(&self.buf).into_owned();
        self.buf.clear();
        s
    }
}

struct QueueState {
    items: VecDeque<String>,
    dropped: u64,
    closed: bool,
}

/// Statistics returned after draining a filtered stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilterStats {
    pub emitted: u64,
    pub dropped: u64,
}

/// Reads from `reader`, filters lines by `filter`, and writes matching lines to `writer`
/// using a bounded queue of capacity `max_queue`.
///
/// When the queue is full, the oldest queued line is evicted to preserve newest telemetry
/// while maintaining original relative order, and `[mio] dropped <N> lines (queue=<cap>)`
/// is emitted before the next retained line (and before exit if any drops remain).
pub fn run_filtered_stream<R, W>(
    mut reader: R,
    mut writer: W,
    filter: LineFilter,
    max_queue: usize,
) -> io::Result<FilterStats>
where
    R: Read + Send + 'static,
    W: Write,
{
    let cap = max_queue.max(1);
    let shared = Arc::new((
        Mutex::new(QueueState {
            items: VecDeque::with_capacity(cap.min(1024)),
            dropped: 0,
            closed: false,
        }),
        Condvar::new(),
    ));

    let producer_shared = Arc::clone(&shared);
    let producer = thread::spawn(move || -> io::Result<()> {
        let mut assembler = LineAssembler::new(DEFAULT_MAX_LINE_BYTES);
        let mut raw = [0u8; 4096];
        let push_line = |line: String| {
            if !filter.matches(&line) {
                return;
            }
            let (lock, cvar) = &*producer_shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            if state.items.len() >= cap {
                state.items.pop_front();
                state.dropped += 1;
            }
            state.items.push_back(line);
            cvar.notify_one();
        };

        let read_res = loop {
            match reader.read(&mut raw) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    for line in assembler.push(&raw[..n]) {
                        push_line(line);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            }
        };

        if let Some(tail) = assembler.flush() {
            push_line(tail);
        }

        let (lock, cvar) = &*producer_shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        cvar.notify_one();

        read_res
    });

    let mut emitted = 0u64;
    let mut total_dropped = 0u64;

    loop {
        let (pending_dropped, batch, done) = {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            while state.items.is_empty() && state.dropped == 0 && !state.closed {
                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            let pending_dropped = std::mem::take(&mut state.dropped);
            let batch: Vec<String> = state.items.drain(..).collect();
            let done = state.closed && state.items.is_empty() && state.dropped == 0;
            (pending_dropped, batch, done)
        };

        if pending_dropped > 0 {
            total_dropped += pending_dropped;
            writeln!(writer, "[mio] dropped {pending_dropped} lines (queue={cap})")?;
        }
        for line in batch {
            writeln!(writer, "{line}")?;
            emitted += 1;
        }
        if done {
            break;
        }
    }

    writer.flush()?;
    producer
        .join()
        .map_err(|_| io::Error::other("log filter producer thread panicked"))??;

    Ok(FilterStats {
        emitted,
        dropped: total_dropped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn parse_modules_normalizes_and_dedups() {
        assert_eq!(
            parse_modules(" Render, INPUT ,render,, app "),
            vec!["render", "input", "app"]
        );
        assert!(parse_modules(" , ").is_empty());
    }

    #[test]
    fn classify_line_supports_bracket_colon_and_level_prefixes() {
        assert_eq!(classify_line("[render] frame=12"), Some("render"));
        assert_eq!(classify_line("input: key=ok"), Some("input"));
        assert_eq!(classify_line("INFO [render] draw=3ms"), Some("render"));
        assert_eq!(classify_line("WARN app: low mem"), Some("app"));
        assert_eq!(classify_line("plain boot log"), None);
    }

    #[test]
    fn line_filter_matches_configured_modules_only() {
        let filter = LineFilter::from_csv("render,input");
        assert!(filter.matches("[render] frame=1"));
        assert!(filter.matches("INFO input: press"));
        assert!(!filter.matches("[app] tick=2"));
        assert!(!filter.matches("untagged line"));

        let allow_all = LineFilter::from_csv("");
        assert!(allow_all.matches("anything"));
    }

    #[test]
    fn line_assembler_handles_cross_chunk_and_crlf() {
        let mut asm = LineAssembler::new(64);
        assert!(asm.push(b"[ren").is_empty());
        assert_eq!(asm.push(b"der] 1\r\n[in"), vec!["[render] 1"]);
        assert_eq!(asm.push(b"put] 2\n[app"), vec!["[input] 2"]);
        assert_eq!(asm.flush().as_deref(), Some("[app"));
        assert_eq!(asm.flush(), None);
    }

    #[test]
    fn line_assembler_bounds_oversized_line() {
        let mut asm = LineAssembler::new(8);
        let lines = asm.push(b"1234567890");
        assert_eq!(lines, vec!["12345678"]);
        assert_eq!(asm.flush().as_deref(), Some("90"));
    }

    struct SlowWriter {
        buf: Vec<u8>,
        delay: Duration,
    }

    impl Write for SlowWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            thread::sleep(self.delay);
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn filtered_stream_drops_under_backpressure_and_preserves_order() {
        let mut input = String::new();
        for i in 0..80 {
            input.push_str(&format!("[render] seq={i}\n[app] skip={i}\n"));
        }
        let reader = io::Cursor::new(input.into_bytes());
        let mut writer = SlowWriter {
            buf: Vec::new(),
            delay: Duration::from_millis(2),
        };

        let stats =
            run_filtered_stream(reader, &mut writer, LineFilter::from_csv("render"), 4).unwrap();
        let output = String::from_utf8(writer.buf).unwrap();

        assert!(stats.dropped > 0, "expected drops under slow writer");
        assert!(output.contains("[mio] dropped "), "expected drop notice");
        assert!(!output.contains("[app]"), "non-matching module leaked");

        let seqs: Vec<usize> = output
            .lines()
            .filter_map(|line| line.strip_prefix("[render] seq="))
            .map(|n| n.parse::<usize>().unwrap())
            .collect();
        assert_eq!(seqs.len() as u64, stats.emitted);
        assert_eq!(stats.emitted + stats.dropped, 80);
        for pair in seqs.windows(2) {
            assert!(pair[0] < pair[1], "order violated: {pair:?}");
        }
    }
}
