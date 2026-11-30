//! Reading a JSONL file as it grows, with bounded memory: only its end is
//! read at first, each poll reads a bounded chunk, and lines too long to
//! be a message are skipped.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use serde_json::Value;

/// How much of an existing transcript is read when following starts.
const INITIAL_BYTES: u64 = 4 << 20;

/// Bytes read per poll, so a large backlog cannot stall a poll.
const CHUNK_BYTES: u64 = 4 << 20;

/// Longest line kept; longer records (request dumps) are skipped.
const MAX_LINE_BYTES: usize = 2 << 20;

pub(super) struct Tail {
    path: PathBuf,
    offset: Option<u64>,
    partial: Vec<u8>,
    /// Dropping bytes up to the next line break.
    skipping: bool,
}

impl Tail {
    pub(super) fn open(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            offset: None,
            partial: Vec::new(),
            skipping: false,
        }
    }

    /// The complete JSON records written since the last read.
    pub(super) fn read(&mut self) -> Vec<Value> {
        let Ok(mut file) = File::open(&self.path) else {
            return Vec::new();
        };
        let Ok(len) = file.metadata().map(|meta| meta.len()) else {
            return Vec::new();
        };
        let offset = match self.offset {
            Some(offset) if offset <= len => offset,
            // First read, or the file was truncated or replaced.
            _ => {
                let start = len.saturating_sub(INITIAL_BYTES);
                self.partial.clear();
                self.skipping = start > 0;
                start
            },
        };
        let mut buf = Vec::new();
        let read = file
            .seek(SeekFrom::Start(offset))
            .and_then(|_| file.take(CHUNK_BYTES).read_to_end(&mut buf));
        if read.is_err() {
            return Vec::new();
        }
        self.offset = Some(offset + buf.len() as u64);
        self.lines(&buf)
    }

    fn lines(&mut self, mut buf: &[u8]) -> Vec<Value> {
        let mut records = Vec::new();
        while !buf.is_empty() {
            let (piece, rest, ended) = match buf.iter().position(|&b| b == b'\n') {
                Some(at) => (&buf[..at], &buf[at + 1..], true),
                None => (buf, &[][..], false),
            };
            buf = rest;
            if !self.skipping {
                self.partial.extend_from_slice(piece);
                if self.partial.len() > MAX_LINE_BYTES {
                    self.partial.clear();
                    self.skipping = true;
                }
            }
            if ended {
                if !self.skipping
                    && let Ok(record) = serde_json::from_slice(&self.partial)
                {
                    records.push(record);
                }
                self.partial.clear();
                self.skipping = false;
            }
        }
        records
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn temp_file(name: &str) -> std::io::Result<(PathBuf, File)> {
        let path = std::env::temp_dir().join(format!("duet-tail-{}-{name}", std::process::id()));
        let file = File::create(&path)?;
        Ok((path, file))
    }

    #[test]
    fn reads_complete_lines_as_they_arrive() -> std::io::Result<()> {
        let (path, mut file) = temp_file("grow")?;
        let mut tail = Tail::open(&path);
        file.write_all(b"{\"n\":1}\nnot json\n{\"n\":")?;
        let first = tail.read();
        assert_eq!(first, vec![serde_json::json!({ "n": 1 })]);
        file.write_all(b"2}\n")?;
        assert_eq!(tail.read(), vec![serde_json::json!({ "n": 2 })]);
        assert!(tail.read().is_empty());
        std::fs::remove_file(path)
    }

    #[test]
    fn skips_overlong_lines_and_restarts_after_truncation() -> std::io::Result<()> {
        let (path, mut file) = temp_file("long")?;
        let mut tail = Tail::open(&path);
        let long = format!("{{\"x\":\"{}\"}}\n", "a".repeat(MAX_LINE_BYTES));
        file.write_all(long.as_bytes())?;
        file.write_all(b"{\"n\":3}\n")?;
        let mut records = Vec::new();
        while records.is_empty() {
            records = tail.read();
        }
        assert_eq!(records, vec![serde_json::json!({ "n": 3 })]);
        drop(file);
        let mut file = File::create(&path)?;
        file.write_all(b"{\"n\":4}\n")?;
        assert_eq!(tail.read(), vec![serde_json::json!({ "n": 4 })]);
        std::fs::remove_file(path)
    }
}
