//! Writing a recording while a share runs.
//!
//! Only what the host sends its guests is recorded (the `Link` calls this
//! where it sends), plus the guest events the supervisor is shown. A full
//! disk or the size limit stops the recording, never the share. Output
//! that reaches the limit stops output only: guest events have a reserve
//! of their own, so output cannot end the audit trail.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use duet_protocol::wire::{TermSize, View};
use serde_json::json;
use tokio::io::{AsyncWriteExt, BufWriter};

use super::{EVENT_RESERVE_BYTES, Kind, MAX_RECORDING_BYTES, Store};

/// Output is flushed at least this often; guest events at once.
const FLUSH_EVERY: Duration = Duration::from_secs(1);

/// Room kept below the limit for the marker saying the recording stopped.
const STOP_ROOM: u64 = 1_024;

/// Something to record.
pub(crate) enum Entry<'a> {
    /// Terminal output, as sent to guests.
    Output(&'a [u8]),
    Resize(TermSize),
    /// The whole conversation, as sent to guests.
    Conversation(&'a str),
    /// A guest event or a supervisor action, already safe to print.
    Event(&'a str),
}

pub(crate) struct Recorder {
    path: PathBuf,
    kind: Kind,
    file: Option<BufWriter<tokio::fs::File>>,
    started: Instant,
    /// When written lines last reached the disk.
    flushed: Instant,
    written: u64,
    /// Bytes output, resizes, and the conversation may fill.
    limit: u64,
    /// Bytes past `limit` kept for guest events.
    reserve: u64,
    /// Output reached `limit`: only events are recorded now.
    full: bool,
    /// The end of output cut inside a UTF-8 character, kept for the next
    /// chunk: cast output events are strings.
    partial: Vec<u8>,
    /// The conversation last recorded, so growth is recorded as appends.
    conversation: String,
    /// A write was cut short (its share stopped mid-line): the next line
    /// starts on a new one, so it still parses.
    torn: bool,
}

impl Recorder {
    /// Start a recording in `store`, removing old ones to make room.
    pub(crate) async fn create(
        store: &Store,
        label: &str,
        view: View,
        size: TermSize,
    ) -> anyhow::Result<Self> {
        let kind = match view {
            View::Screen => Kind::Screen,
            View::Conversation => Kind::Conversation,
        };
        let (path, file) = store.create(label, kind)?;
        let mut recorder = Self {
            path,
            kind,
            file: Some(BufWriter::new(tokio::fs::File::from_std(file))),
            started: Instant::now(),
            flushed: Instant::now(),
            written: 0,
            limit: MAX_RECORDING_BYTES,
            reserve: EVENT_RESERVE_BYTES,
            full: false,
            partial: Vec::new(),
            conversation: String::new(),
            torn: false,
        };
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let header = match kind {
            Kind::Screen => json!({
                "version": 2,
                "width": size.cols,
                "height": size.rows,
                "timestamp": timestamp,
                "title": format!("duet share: {label}"),
            }),
            Kind::Conversation => json!({
                "duet_recording": 1,
                "kind": "conversation",
                "timestamp": timestamp,
                "title": format!("duet share: {label}"),
            }),
        };
        if let Some(note) = recorder.line(header.to_string(), true).await {
            anyhow::bail!("{note}");
        }
        Ok(recorder)
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    #[cfg(test)]
    pub(crate) fn set_limit(&mut self, limit: u64, reserve: u64) {
        self.limit = limit;
        self.reserve = reserve;
    }

    /// Record `entry`. Returns a note for the supervisor when the
    /// recording just stopped; it then records nothing more.
    pub(crate) async fn write(&mut self, entry: Entry<'_>) -> Option<String> {
        self.file.as_ref()?;
        let t = self.elapsed();
        // Guest events reach the disk at once: they are the audit trail.
        let urgent = matches!(entry, Entry::Event(_));
        if self.full && !urgent {
            return None;
        }
        let line = match (self.kind, entry) {
            (Kind::Screen, Entry::Output(bytes)) => {
                let text = self.take_utf8(bytes);
                if text.is_empty() {
                    return None;
                }
                json!([t, "o", text])
            },
            (Kind::Screen, Entry::Resize(size)) => {
                json!([t, "r", format!("{}x{}", size.cols, size.rows)])
            },
            (Kind::Screen, Entry::Event(text)) => json!([t, "m", text]),
            (Kind::Conversation, Entry::Conversation(text)) => {
                if text == self.conversation {
                    return None;
                }
                let line = match common_prefix(&self.conversation, text) {
                    0 => json!({ "t": t, "conversation": text }),
                    keep if keep == self.conversation.len() => {
                        json!({ "t": t, "append": &text[keep..] })
                    },
                    // Changed near the end (a message re-rendered): keep
                    // what is the same, so the file grows by the change.
                    keep => json!({ "t": t, "keep": keep, "append": &text[keep..] }),
                };
                text.clone_into(&mut self.conversation);
                line
            },
            (Kind::Conversation, Entry::Event(text)) => json!({ "t": t, "event": text }),
            // A screen share sends no conversation, and the other way round.
            (Kind::Screen, Entry::Conversation(_))
            | (Kind::Conversation, Entry::Output(_) | Entry::Resize(_)) => return None,
        };
        let line = line.to_string();
        if urgent {
            self.event_line(line).await
        } else {
            self.output_line(line).await
        }
    }

    /// Remove a recording that never started: its share did not open.
    pub(crate) async fn discard(mut self) {
        self.file = None;
        let _ = tokio::fs::remove_file(&self.path).await;
    }

    /// Flush and close. Called when the share ends.
    pub(crate) async fn finish(&mut self) {
        if let Some(mut file) = self.file.take() {
            let _ = file.flush().await;
            // Close it now, lock included: tokio would close it later, on
            // its blocking pool.
            let file = file.into_inner().into_std().await;
            let _ = file.unlock();
        }
    }

    /// Output, a resize, or the conversation: up to `limit`, then a
    /// marker, and only events from then on.
    async fn output_line(&mut self, line: String) -> Option<String> {
        // The line, and its newline.
        let len = line.len() as u64 + 1;
        if self.written + len <= self.limit.saturating_sub(STOP_ROOM) {
            return self.line(line, false).await;
        }
        self.full = true;
        let mib = self.limit / (1024 * 1024);
        let note = format!(
            "recording output stopped: it reached its size limit ({mib} MiB); guest events \
             are still recorded"
        );
        let marker = self.marker(&note);
        self.line(marker, true)
            .await
            .or_else(|| Some(format!("{note}; the share goes on")))
    }

    /// A guest event: within `limit` and `reserve`, then a last marker.
    async fn event_line(&mut self, line: String) -> Option<String> {
        let end = (self.limit + self.reserve).saturating_sub(STOP_ROOM);
        let len = line.len() as u64 + 1;
        if self.written + len <= end {
            return self.line(line, true).await;
        }
        let note = "recording stopped: it reached its size limit, guest events included";
        let marker = self.marker(note);
        if let Some(stopped) = self.line(marker, true).await {
            return Some(stopped);
        }
        self.finish().await;
        Some(format!("{note}; the share goes on"))
    }

    fn marker(&self, note: &str) -> String {
        let t = self.elapsed();
        match self.kind {
            Kind::Screen => json!([t, "m", note]),
            Kind::Conversation => json!({ "t": t, "event": note }),
        }
        .to_string()
    }

    /// Write one line; flushed when `urgent` or a second has passed.
    async fn line(&mut self, mut line: String, urgent: bool) -> Option<String> {
        if self.torn {
            line.insert(0, '\n');
        }
        line.push('\n');
        let len = line.len() as u64;
        let flush = urgent || self.flushed.elapsed() >= FLUSH_EVERY;
        let file = self.file.as_mut()?;
        // Cleared only if this write is not dropped halfway.
        self.torn = true;
        let result = match file.write_all(line.as_bytes()).await {
            Ok(()) if flush => file.flush().await,
            other => other,
        };
        self.torn = false;
        if flush {
            self.flushed = Instant::now();
        }
        match result {
            Ok(()) => {
                self.written += len;
                None
            },
            Err(error) => {
                self.file = None;
                Some(format!(
                    "recording stopped: could not write {}: {error}; the share goes on",
                    self.path.display()
                ))
            },
        }
    }

    /// Seconds since the recording started, to the microsecond.
    fn elapsed(&self) -> f64 {
        (self.started.elapsed().as_secs_f64() * 1e6).round() / 1e6
    }

    /// The complete UTF-8 in what came so far; a character cut at the end
    /// waits for the next chunk, invalid bytes become U+FFFD.
    fn take_utf8(&mut self, bytes: &[u8]) -> String {
        self.partial.extend_from_slice(bytes);
        let mut out = String::new();
        let mut rest = self.partial.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    out.push_str(text);
                    rest = &[];
                    break;
                },
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    out.push_str(&String::from_utf8_lossy(valid));
                    match error.error_len() {
                        Some(bad) => {
                            out.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[bad..];
                        },
                        None => {
                            rest = after;
                            break;
                        },
                    }
                },
            }
        }
        self.partial = rest.to_vec();
        out
    }
}

/// Bytes `a` and `b` start with in common, at a character boundary.
pub(super) fn common_prefix(a: &str, b: &str) -> usize {
    let same = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    (0..=same)
        .rev()
        .find(|at| a.is_char_boundary(*at) && b.is_char_boundary(*at))
        .unwrap_or(0)
}
