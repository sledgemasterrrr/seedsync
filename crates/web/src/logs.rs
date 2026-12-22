//! Keeps the most recent log lines in memory for the Logs page, and pushes
//! new ones to open browsers.

use serde::Serialize;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// One log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogLine {
    /// Increasing number, so the UI can ask for lines after the last it saw.
    pub id: u64,
    /// Unix milliseconds.
    pub at_ms: u64,
    /// `error`, `warn`, `info` or `debug`.
    pub level: &'static str,
    /// Where it came from (module path).
    pub target: String,
    /// The message and its fields.
    pub message: String,
}

#[derive(Debug)]
struct Inner {
    lines: VecDeque<LogLine>,
    next_id: u64,
}

/// A bounded in-memory log, shared by the tracing layer and the web API.
#[derive(Debug, Clone)]
pub struct LogBuffer {
    inner: Arc<Mutex<Inner>>,
    capacity: usize,
    tx: broadcast::Sender<LogLine>,
}

impl LogBuffer {
    /// A buffer that keeps the last `capacity` lines.
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(256);
        // Ids go on rising across restarts (microseconds since 1970, which
        // JavaScript numbers still hold exactly), so a page left open
        // doesn't mistake the new process's lines for ones it already has.
        let first_id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_micros() as u64);
        Self {
            inner: Arc::new(Mutex::new(Inner {
                lines: VecDeque::with_capacity(capacity.min(4096)),
                next_id: first_id,
            })),
            capacity: capacity.max(1),
            tx,
        }
    }

    /// Lines with an id greater than `after`, oldest first.
    pub fn since(&self, after: u64) -> Vec<LogLine> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .lines
            .iter()
            .filter(|l| l.id > after)
            .cloned()
            .collect()
    }

    /// New lines as they are logged.
    pub fn subscribe(&self) -> broadcast::Receiver<LogLine> {
        self.tx.subscribe()
    }

    /// Adds a line. Used by the layer; public for tests.
    pub fn push(&self, level: &'static str, target: &str, message: String) {
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let line = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let line = LogLine {
                id: inner.next_id,
                at_ms,
                level,
                target: target.to_owned(),
                message,
            };
            inner.next_id += 1;
            if inner.lines.len() >= self.capacity {
                inner.lines.pop_front();
            }
            inner.lines.push_back(line.clone());
            line
        };
        // No receivers is fine.
        let _ = self.tx.send(line);
    }

    /// A tracing layer that writes into this buffer.
    pub fn layer(&self) -> LogLayer {
        LogLayer {
            buffer: self.clone(),
        }
    }
}

type SetDebug = Arc<dyn Fn(bool) + Send + Sync>;

/// Turns debug log lines on or off while running. The default does nothing.
#[derive(Clone, Default)]
pub struct DebugSwitch(Option<SetDebug>);

impl DebugSwitch {
    /// A switch that calls `set`.
    pub fn new(set: impl Fn(bool) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(set)))
    }

    /// Switches debug lines on or off.
    pub fn set(&self, on: bool) {
        if let Some(set) = &self.0 {
            set(on);
        }
    }
}

impl std::fmt::Debug for DebugSwitch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DebugSwitch")
    }
}

/// The tracing layer half of [`LogBuffer`].
#[derive(Debug, Clone)]
pub struct LogLayer {
    buffer: LogBuffer,
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0.push_str(value);
        } else {
            let _ = write!(self.0, " {}={value}", field.name());
        }
    }
}

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let level = match *meta.level() {
            Level::ERROR => "error",
            Level::WARN => "warn",
            Level::INFO => "info",
            Level::DEBUG | Level::TRACE => "debug",
        };
        let mut v = MessageVisitor(String::new());
        event.record(&mut v);
        self.buffer
            .push(level, meta.target(), v.0.trim_start().to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn keeps_the_newest_lines_and_reads_after_an_id() {
        let buf = LogBuffer::new(3);
        for i in 0..5 {
            buf.push("info", "t", format!("line {i}"));
        }
        let all = buf.since(0);
        assert_eq!(
            all.iter().map(|l| l.message.as_str()).collect::<Vec<_>>(),
            ["line 2", "line 3", "line 4"]
        );
        assert_eq!(buf.since(all[1].id).len(), 1);
    }

    #[test]
    fn captures_tracing_events_with_fields() {
        let buf = LogBuffer::new(10);
        let subscriber = tracing_subscriber::registry().with(buf.layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(name = "a.mkv", attempts = 3, "download failed");
        });
        let lines = buf.since(0);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].level, "warn");
        assert_eq!(lines[0].message, "download failed name=a.mkv attempts=3");
    }
}
