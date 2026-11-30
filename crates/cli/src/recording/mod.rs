//! Recordings of shares: what the host shared, and what guests did.
//!
//! A screen share is recorded as an asciinema v2 `.cast` file (output,
//! resizes, and guest events as markers); a conversation share as
//! timestamped JSONL. Both live in [`Store::open`]'s directory, private to
//! the user, each bounded in size, the whole directory bounded by count and
//! size: once a recorded share opens, the oldest recordings go to make
//! room for it.

pub(crate) mod events;
mod player;
mod serve;
mod timeline;
mod writer;

use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, bail};

pub(crate) use self::{
    player::{ReplayArgs, replay},
    writer::{Entry, Recorder},
};

/// Most output, resizes, and conversation a recording holds; past it,
/// output stops being recorded, with a marker.
pub(crate) const MAX_RECORDING_BYTES: u64 = 64 * 1024 * 1024;

/// Room past [`MAX_RECORDING_BYTES`] kept for guest events, so output
/// cannot end the audit trail.
pub(crate) const EVENT_RESERVE_BYTES: u64 = 1024 * 1024;

/// Recordings kept, at most; the oldest go first.
pub(crate) const KEEP_COUNT: usize = 50;

/// Bytes the recordings directory holds, at most, counting a new
/// recording at its largest.
const KEEP_BYTES: u64 = 1024 * 1024 * 1024;

/// What a recording holds, by its extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Terminal output, an asciinema v2 `.cast` file.
    Screen,
    /// The conversation, as JSONL.
    Conversation,
}

impl Kind {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Screen => "cast",
            Self::Conversation => "jsonl",
        }
    }

    fn of(name: &str) -> Option<Self> {
        match Path::new(name).extension()?.to_str()? {
            "cast" => Some(Self::Screen),
            "jsonl" => Some(Self::Conversation),
            _ => None,
        }
    }
}

/// One recording in the store.
#[derive(Debug)]
pub(crate) struct Listed {
    pub(crate) name: String,
    pub(crate) kind: Kind,
    pub(crate) bytes: u64,
}

/// The recordings directory.
pub(crate) struct Store {
    dir: PathBuf,
}

impl Store {
    /// `$XDG_DATA_HOME/duet/recordings`, else `~/.local/share/duet/recordings`.
    pub(crate) fn open() -> anyhow::Result<Self> {
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/share")))
            .context("neither XDG_DATA_HOME nor HOME is set")?;
        Ok(Self::at(base.join("duet").join("recordings")))
    }

    pub(crate) fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Create the directory, private to the user.
    fn ensure(&self) -> anyhow::Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&self.dir)
            .with_context(|| format!("could not create {}", self.dir.display()))
    }

    /// Recordings, oldest first. Other files in the directory are not
    /// recordings and are never listed or deleted.
    pub(crate) fn list(&self) -> anyhow::Result<Vec<Listed>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not read {}", self.dir.display()));
            },
        };
        let mut listed: Vec<Listed> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let kind = Kind::of(&name).filter(|_| valid_name(&name))?;
                let meta = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
                Some(Listed {
                    name,
                    kind,
                    bytes: meta.len(),
                })
            })
            .collect();
        // Names start with their UTC start time, so they sort by age.
        listed.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(listed)
    }

    /// Delete one recording by name.
    pub(crate) fn delete(&self, name: &str) -> anyhow::Result<()> {
        if !valid_name(name) || Kind::of(name).is_none() {
            bail!("`{name}` is not a recording name (see `duet recordings`)");
        }
        let path = self.dir.join(name);
        if in_use(&path) {
            bail!("`{name}` is being recorded by a running share");
        }
        std::fs::remove_file(&path).with_context(|| format!("could not delete {}", path.display()))
    }

    /// Make room for `new`, a recording just started: remove the oldest
    /// others until fewer than [`KEEP_COUNT`] remain and `new` at its
    /// largest fits in [`KEEP_BYTES`]. Returns the names removed.
    pub(crate) fn make_room(&self, new: &Path) -> anyhow::Result<Vec<String>> {
        let new = new.file_name().and_then(|name| name.to_str());
        let listed: Vec<Listed> = self
            .list()?
            .into_iter()
            .filter(|entry| Some(entry.name.as_str()) != new)
            .collect();
        let mut count = listed.len();
        let mut bytes: u64 = listed.iter().map(|entry| entry.bytes).sum();
        let mut removed = Vec::new();
        for entry in &listed {
            if count < KEEP_COUNT && bytes + MAX_RECORDING_BYTES + EVENT_RESERVE_BYTES <= KEEP_BYTES
            {
                break;
            }
            // Another share's live recording, however quiet, stays.
            if in_use(&self.dir.join(&entry.name)) {
                continue;
            }
            if std::fs::remove_file(self.dir.join(&entry.name)).is_ok() {
                count -= 1;
                bytes = bytes.saturating_sub(entry.bytes);
                removed.push(entry.name.clone());
            }
        }
        Ok(removed)
    }

    /// A new, empty recording file, private to the user, named after
    /// when it starts and what it shares. It removes nothing: see
    /// [`Store::make_room`], once the share opened.
    fn create(&self, label: &str, kind: Kind) -> anyhow::Result<(PathBuf, std::fs::File)> {
        self.ensure()?;
        let now = SystemTime::now();
        let stem = format!("{}_{}", stamp(now), clean_label(label));
        for attempt in 1..100 {
            let name = match attempt {
                1 => format!("{stem}.{}", kind.extension()),
                n => format!("{stem}-{n}.{}", kind.extension()),
            };
            let path = self.dir.join(&name);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            match options.open(&path) {
                Ok(file) => {
                    // Held while the share records, so no other duet
                    // removes it (see `in_use`).
                    file.try_lock()
                        .with_context(|| format!("could not lock {}", path.display()))?;
                    return Ok((path, file));
                },
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {},
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("could not create {}", path.display()));
                },
            }
        }
        bail!(
            "could not pick a free recording name in {}",
            self.dir.display()
        )
    }

    /// A recording to play: a path to a file, else a name in the store.
    pub(crate) fn resolve(&self, target: &str) -> anyhow::Result<PathBuf> {
        let path = Path::new(target);
        if path.is_file() {
            return Ok(path.to_owned());
        }
        if valid_name(target) {
            let named = self.dir.join(target);
            if named.is_file() {
                return Ok(named);
            }
        }
        bail!("no recording `{target}` (see `duet recordings`)")
    }
}

/// Whether a running share holds this recording's lock.
fn in_use(path: &Path) -> bool {
    std::fs::File::open(path)
        .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
}

/// A plain file name: no separators, no leading dot, nothing to escape.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// What a share is of, as part of a file name.
fn clean_label(label: &str) -> String {
    let clean: String = label
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() || c == '-' => c,
            _ => '-',
        })
        .take(32)
        .collect();
    let clean = clean.trim_matches('-');
    if clean.is_empty() {
        "share".into()
    } else {
        clean.to_owned()
    }
}

/// `2026-11-28_14-03-22`, UTC.
fn stamp(at: SystemTime) -> String {
    let secs = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (year, month, day) = civil_from_days(secs / 86_400);
    let of_day = secs % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}_{:02}-{:02}-{:02}",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    )
}

/// The calendar date of a day count since 1970-01-01 (Howard Hinnant's
/// `civil_from_days`, for days after the epoch).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// `duet recordings`: list them, or delete some.
pub(crate) fn manage(delete: &[String], all: bool) -> anyhow::Result<()> {
    let store = Store::open()?;
    if all {
        let listed = store.list()?;
        for entry in &listed {
            store.delete(&entry.name)?;
        }
        println!("deleted {} recordings", listed.len());
        return Ok(());
    }
    if !delete.is_empty() {
        for name in delete {
            store.delete(name)?;
            println!("deleted {name}");
        }
        return Ok(());
    }
    let listed = store.list()?;
    if listed.is_empty() {
        println!("No recordings in {}.", store.dir().display());
        return Ok(());
    }
    println!("Recordings in {} (oldest first):", store.dir().display());
    for entry in &listed {
        let what = match entry.kind {
            Kind::Screen => "screen",
            Kind::Conversation => "conversation",
        };
        println!("  {}  {what}, {}", entry.name, size(entry.bytes));
    }
    println!("Play one with `duet replay <name>`; delete with `duet recordings --delete <name>`.");
    Ok(())
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1_024 => format!("{bytes} B"),
        1_024..1_048_576 => format!("{} KiB", bytes / 1_024),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

#[cfg(test)]
mod tests;
