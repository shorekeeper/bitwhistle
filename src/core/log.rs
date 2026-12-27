//! Bounded per-process session logging outside native callbacks.
//! Initialization creates one new file beside the selected configuration. Its name includes configuration stem, process ID and Unix milliseconds. create_new prevents an existing session log from being truncated. Failure to create the file leaves ordinary stderr logging available.
//! Records contain Unix time, elapsed process-log time, severity, Rust thread name and subsystem. Application messages retain their current display language; diagnostic field names remain stable ASCII. User payload text, image pixels and command arguments are not added by lifecycle diagnostics.
//! Each physical log line repeats the record prefix. Embedded carriage returns are replaced with spaces. A record is capped at sixteen KiB at a UTF-8 boundary; oversized diagnostic output cannot allocate retained history. Output is serialized by one mutex and has no background thread or channel.
//! File output stops at eight MiB without replacing another file. Stderr remains active after that limit or an I/O failure. File writes are buffered by the operating system; explicit flush is performed at normal application exit. This is diagnostic logging with ordinary buffered durability.
//! An independent memory tail retains the latest 256 physical lines, each at most 500 UTF-8 bytes. Readers obtain copied snapshots and never access file handles. Publication order follows the memory-tail mutex; concurrent file writes may have a different order. View clearing affects only its cursor.
//! Callers are application threads; native callbacks stay outside this module. Stream owners log only lifecycle events and infrequent counters. Decoder metrics are aggregated over seconds, rather than writing once per sample, spectrum bin or PCM block.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

struct State {
    file: Option<File>,
    bytes: usize,
}

struct Sink {
    path: PathBuf,
    started: Instant,
    state: Mutex<State>,
}

static SINK: OnceLock<Sink> = OnceLock::new();

const JOURNAL_LINES: usize = 256;
const JOURNAL_LINE_BYTES: usize = 500;

/// In-memory publication order is independent of wall-clock adjustments.
/// The tail remains available when file initialization fails or file output reaches its limit. Each entry owns one complete, bounded display line. Full diagnostic records remain in the session file when file output works.
struct JournalLine {
    sequence: u64,
    text: String,
}

#[derive(Default)]
struct JournalTail {
    sequence: u64,
    lines: std::collections::VecDeque<JournalLine>,
}

static JOURNAL: OnceLock<Mutex<JournalTail>> = OnceLock::new();

fn journal() -> &'static Mutex<JournalTail> {
    JOURNAL.get_or_init(|| Mutex::new(JournalTail::default()))
}

/// Immutable copies of lines published after the supplied cursor.
/// At most JOURNAL_LINES entries are returned. An absent interval means older entries were evicted from the bounded tail; file output is independent of it. GUI owners maintain their own smaller display history.
pub struct Snapshot {
    pub cursor: u64,
    pub lines: Vec<String>,
}

/// Returns recently published records from memory immediately. The mutex covers only bounded string copying.
pub fn recent(after: u64) -> Snapshot {
    let tail = journal().lock().unwrap_or_else(|error| error.into_inner());
    Snapshot {
        cursor: tail.sequence,
        lines: tail.lines.iter()
            .filter(|line| line.sequence > after)
            .map(|line| line.text.clone())
            .collect(),
    }
}

/// Current publication position, used to clear one viewer's local history.
/// Advancing a viewer to this position leaves the shared tail and file intact.
pub fn position() -> u64 {
    journal().lock().unwrap_or_else(|error| error.into_inner()).sequence
}

fn retain_record(record: &str) {
    let mut tail = journal().lock().unwrap_or_else(|error| error.into_inner());
    for line in record.lines() {
        let text = if line.len() <= JOURNAL_LINE_BYTES {
            line.to_string()
        } else {
            const SUFFIX: &str = " [truncated]";
            let mut end = JOURNAL_LINE_BYTES - SUFFIX.len();
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            let mut text = line[..end].to_string();
            text.push_str(SUFFIX);
            text
        };

        tail.sequence = tail.sequence.saturating_add(1);
        let sequence = tail.sequence;
        if tail.lines.len() == JOURNAL_LINES {
            tail.lines.pop_front();
        }
        tail.lines.push_back(JournalLine { sequence, text });
    }
}

fn unix_milliseconds() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

/// Creates one new session log using the selected configuration's directory.
/// A caller reports initialization failure through stderr and may continue. Initialization uses the existing directory and a new file name.
pub fn initialize(configuration: &Path) -> io::Result<()> {
    if SINK.get().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists, "session logger is already initialized",
        ));
    }

    let stem = configuration.file_stem()
        .unwrap_or_else(|| std::ffi::OsStr::new("bitwhistle"));
    let filename = format!(
        "{}-{}-{}.log",
        stem.to_string_lossy(), std::process::id(), unix_milliseconds(),
    );
    let path = configuration.with_file_name(filename);
    let file = OpenOptions::new().write(true).create_new(true).open(&path)?;
    let sink = Sink {
        path,
        started: Instant::now(),
        state: Mutex::new(State { file: Some(file), bytes: 0 }),
    };
    SINK.set(sink).map_err(|_| {
        io::Error::new(io::ErrorKind::AlreadyExists, "session logger initialization raced")
    })
}

pub fn path() -> Option<&'static Path> {
    SINK.get().map(|sink| sink.path.as_path())
}

/// Writes diagnostic output; logging failures stay inside this module. Formatting arguments are consumed during this call.
pub fn write(level: Level, target: &str, arguments: fmt::Arguments<'_>) {
    let mut message = fmt::format(arguments);
    if message.len() > MAX_RECORD_BYTES {
        let mut end = MAX_RECORD_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push_str(" [truncated]");
    }

    let timestamp = unix_milliseconds();
    let elapsed = SINK.get().map_or(0.0, |sink| sink.started.elapsed().as_secs_f64());
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("unnamed");
    let prefix = format!(
        "[{}.{:03}][+{:.3}][{}][{}][{}] ",
        timestamp / 1000, timestamp % 1000, elapsed, level.name(), name, target,
    );

    let mut record = String::with_capacity(message.len() + prefix.len());
    for line in message.lines() {
        record.push_str(&prefix);
        record.push_str(&line.replace('\r', " "));
        record.push('\n');
    }
    if record.is_empty() {
        record.push_str(&prefix);
        record.push('\n');
    }

    retain_record(&record);

    if let Some(sink) = SINK.get() {
        let mut state = sink.state.lock().unwrap_or_else(|error| error.into_inner());
        let _ = io::stderr().lock().write_all(record.as_bytes());

        if state.file.is_none() {
            return;
        }
        if state.bytes.saturating_add(record.len()) > MAX_FILE_BYTES {
            state.file.take();
            let _ = writeln!(
                io::stderr().lock(),
                "{}file limit reached; continuing on stderr",
                prefix,
            );
            return;
        }

        match state.file.as_mut().unwrap().write_all(record.as_bytes()) {
            Ok(()) => state.bytes += record.len(),
            Err(error) => {
                state.file.take();
                let _ = writeln!(
                    io::stderr().lock(),
                    "{}file output disabled: {}",
                    prefix, error,
                );
            }
        }
    } else {
        let _ = io::stderr().lock().write_all(record.as_bytes());
    }
}

/// Flushes the session file after finite application owners have stopped.
/// Logging errors are reported on stderr.
pub fn flush() {
    if let Some(sink) = SINK.get() {
        let mut state = sink.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(file) = &mut state.file {
            if let Err(error) = file.flush() {
                let _ = writeln!(io::stderr().lock(), "session log flush failed: {}", error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_names_are_stable_ascii() {
        assert_eq!(Level::Debug.name(), "DEBUG");
        assert_eq!(Level::Info.name(), "INFO");
        assert_eq!(Level::Warn.name(), "WARN");
        assert_eq!(Level::Error.name(), "ERROR");
    }

    #[test]
    fn session_names_are_beside_the_selected_configuration() {
        let configuration = Path::new("profiles/bitwhistle-rx.ini");
        let path = configuration.with_file_name("bitwhistle-rx-17-123.log");
        assert_eq!(path.parent(), configuration.parent());
        assert_ne!(path, configuration);
    }
}