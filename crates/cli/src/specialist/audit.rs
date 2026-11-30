//! Every ask, kept on this machine: which specialist, what kind of context
//! went (sizes and file names, never contents), the person's answer, and
//! how it ended. One JSON object per line in
//! `$XDG_STATE_HOME/duet/specialists.log` (else `~/.local/state/duet/`),
//! rotated to `specialists.log.1` past 1 MiB.

use std::{
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

const MAX_BYTES: u64 = 1024 * 1024;

/// What the person said to sending it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Approval {
    Approved,
    Declined,
    /// Nobody answered, or nothing could ask.
    Nobody,
    /// Refused before asking: a secret, a bad file, too long.
    Refused,
}

#[derive(Debug, Serialize)]
pub(crate) struct Record {
    pub(crate) at: u64,
    pub(crate) specialist: String,
    pub(crate) question_chars: usize,
    pub(crate) files: Vec<FileRecord>,
    pub(crate) approval: Approval,
    /// How it ended: `answered`, `timed_out`, `failed`, `not_sent`,
    /// `cancelled`.
    pub(crate) outcome: &'static str,
    pub(crate) answer_chars: usize,
    /// What `injection::scan` flagged in the answer (labels only).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) injection: Vec<&'static str>,
    /// Guests that joined the specialist's read-only share.
    pub(crate) joined: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct FileRecord {
    pub(crate) path: String,
    pub(crate) bytes: usize,
}

impl Record {
    pub(crate) fn new(specialist: &str, question_chars: usize) -> Self {
        Self {
            at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs()),
            specialist: specialist.to_owned(),
            question_chars,
            files: Vec::new(),
            approval: Approval::Refused,
            outcome: "not_sent",
            answer_chars: 0,
            injection: Vec::new(),
            joined: 0,
        }
    }
}

/// A record kept exactly once: by [`Audited::keep`], or, when the ask is
/// dropped first (cancelled), as `cancelled` when it goes.
pub(crate) struct Audited {
    record: Record,
    kept: bool,
}

impl Audited {
    pub(crate) fn new(record: Record) -> Self {
        Self {
            record,
            kept: false,
        }
    }

    pub(crate) fn keep(&mut self) {
        if !std::mem::replace(&mut self.kept, true) {
            keep(&self.record);
        }
    }
}

impl std::ops::Deref for Audited {
    type Target = Record;
    fn deref(&self) -> &Record {
        &self.record
    }
}

impl std::ops::DerefMut for Audited {
    fn deref_mut(&mut self) -> &mut Record {
        &mut self.record
    }
}

impl Drop for Audited {
    fn drop(&mut self) {
        if !self.kept {
            self.record.outcome = "cancelled";
            self.keep();
        }
    }
}

/// Where records go.
pub(crate) fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| Path::new(&home).join(".local").join("state"))
        })?;
    Some(base.join("duet").join("specialists.log"))
}

/// Keep `record`, and log it. Failing to write is logged, not fatal: the
/// ask already happened.
pub(crate) fn keep(record: &Record) {
    tracing::info!(
        target: "duet::specialist",
        specialist = %record.specialist,
        approval = ?record.approval,
        outcome = record.outcome,
        files = record.files.len(),
        "specialist asked"
    );
    let Some(path) = path() else { return };
    if let Err(error) = append(&path, record) {
        tracing::warn!("could not write the specialist audit log: {error:#}");
    }
}

fn append(path: &Path, record: &Record) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        std::fs::rename(path, path.with_extension("log.1"))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    file.write_all(&line)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_lines_without_content_and_rotate() -> anyhow::Result<()> {
        let dir =
            std::env::temp_dir().join(format!("duet-specialist-audit-{}", std::process::id()));
        let path = dir.join("specialists.log");
        let mut record = Record::new("rust", 42);
        record.files.push(FileRecord {
            path: "src/lib.rs".into(),
            bytes: 10,
        });
        record.approval = Approval::Approved;
        record.outcome = "answered";
        append(&path, &record)?;
        append(&path, &record)?;
        let text = std::fs::read_to_string(&path)?;
        assert_eq!(text.lines().count(), 2);
        let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap_or("{}"))?;
        assert_eq!(line["specialist"], "rust");
        assert_eq!(line["approval"], "approved");
        assert_eq!(line["files"][0]["path"], "src/lib.rs");
        std::fs::write(&path, vec![b'x'; usize::try_from(MAX_BYTES)? + 1])?;
        append(&path, &record)?;
        assert_eq!(std::fs::read_to_string(&path)?.lines().count(), 1);
        assert!(dir.join("specialists.log.1").exists());
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
