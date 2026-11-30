//! The shared session's git repository, read-only and bounded: its diff,
//! its files, and one file at a time.
//!
//! Reads go through `git` itself, so they see exactly what the host's own
//! tools see: `.gitignore` and other excludes, worktrees, the index.
//!
//! Paths with a `filter` attribute (git-crypt, LFS, any clean/smudge
//! driver) are never read, listed, or diffed: their working tree copy may be
//! the decrypted form of a file the repository keeps encrypted, and diffing
//! one would run the driver's clean command. Every git call names
//! [`UNFILTERED`] as its pathspec, so git skips them before running
//! anything; external diff drivers, text conversion, and `core.fsmonitor`
//! are off as well. Submodules are compared by their recorded commit only
//! (`--ignore-submodules=dirty`, `--submodule=short`): their files fall
//! under none of these rules, and checking a submodule for local changes
//! would run its filters. With those, a read runs no program the
//! repository configures.

use std::{
    ffi::{OsStr, OsString},
    fmt::Write as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use duet_protocol::code::{DiffScope, MAX_CODE_PAGE};
use tokio::{io::AsyncReadExt, process::Command};

use super::paths::{self, Refused};

/// Longest a git command may run.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Most git output read for one call; the rest is left out, and said so.
const MAX_GIT_OUTPUT: usize = 8 << 20;

/// Largest file `read_file` opens.
pub(crate) const MAX_FILE: u64 = 4 << 20;

/// Entries in one `list_files` page.
const PAGE_ENTRIES: usize = 1_000;

/// New files named under a diff, at most.
const MAX_NEW_FILES: usize = 200;

/// The pathspec every read is limited to: paths whose `filter` attribute
/// is unspecified (git's `attr` magic, since 2.13).
const UNFILTERED: &str = ":(attr:!filter)";

/// Room a page keeps for its header.
const HEADER_ROOM: usize = 512;

/// What went wrong, worded for the guest.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadError {
    #[error("refused: {0}")]
    Refused(#[from] Refused),
    #[error("{0}")]
    Other(String),
}

fn other(message: impl Into<String>) -> ReadError {
    ReadError::Other(message.into())
}

/// A repository found from the shared session's working directory.
#[derive(Clone, Debug)]
pub(crate) struct Repo {
    /// Canonical root of the working tree.
    root: PathBuf,
}

/// Bounded output of one git command.
struct Output {
    bytes: Vec<u8>,
    /// More was written than [`MAX_GIT_OUTPUT`].
    cut: bool,
}

impl Repo {
    /// The repository `dir` is in, if any.
    pub(crate) async fn find(dir: &Path) -> Option<Self> {
        let out = git_in(dir, &["rev-parse", "--show-toplevel"]).await.ok()?;
        let top = String::from_utf8(out.bytes).ok()?;
        let root = PathBuf::from(top.trim_end_matches('\n'))
            .canonicalize()
            .ok()?;
        Some(Self { root })
    }

    /// The repository's canonical root.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The repository's directory name, for the person's question.
    pub(crate) fn name(&self) -> String {
        self.root
            .file_name()
            .map_or_else(|| "repo".into(), |name| name.to_string_lossy().into_owned())
    }

    async fn git<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Output, ReadError> {
        git_in(&self.root, args).await
    }

    /// Every path a guest may see: tracked files and new files git would
    /// add, never ignored ones, secret-looking ones, or `.git`. Sorted.
    pub(crate) async fn files(&self) -> Result<Vec<String>, ReadError> {
        let out = self
            .git(&[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
                UNFILTERED,
            ])
            .await?;
        let mut files: Vec<String> = out
            .bytes
            .split(|byte| *byte == 0)
            .filter_map(|path| std::str::from_utf8(path).ok())
            .filter(|path| !path.is_empty() && paths::shareable(path))
            .map(str::to_owned)
            .collect();
        files.sort();
        files.dedup();
        Ok(files)
    }

    pub(crate) async fn list(&self, under: Option<&str>, offset: u64) -> Result<String, ReadError> {
        let under = paths::normalize(under.unwrap_or_default())?;
        let files = self.files().await?;
        let prefix = format!("{under}/");
        let matching: Vec<&String> = files
            .iter()
            .filter(|path| under.is_empty() || path.starts_with(&prefix))
            .collect();
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(matching.len());
        let mut body = String::new();
        let mut end = start;
        for path in matching.iter().skip(start).take(PAGE_ENTRIES) {
            if body.len() + path.len() + 1 > MAX_CODE_PAGE - HEADER_ROOM {
                break;
            }
            body.push_str(path);
            body.push('\n');
            end += 1;
        }
        let place = if under.is_empty() {
            String::new()
        } else {
            format!(" under {under}")
        };
        let mut out = format!(
            "{} files{place} (secret-looking, filtered, and ignored files left out); entries {}-{}",
            matching.len(),
            start + usize::from(end > start),
            end,
        );
        if end < matching.len() {
            let _ = write!(out, "; next offset: {end}");
        }
        out.push_str("\n---\n");
        out.push_str(&body);
        Ok(out)
    }

    pub(crate) async fn read(
        &self,
        path: &str,
        start_line: Option<u64>,
        end_line: Option<u64>,
    ) -> Result<String, ReadError> {
        let path = paths::normalize(path)?;
        if path.is_empty() {
            return Err(Refused::Shape.into());
        }
        if duet_protocol::code::is_secret_path(&path) {
            return Err(Refused::Secret(path).into());
        }
        if self.filtered(&path).await? {
            return Err(Refused::Filtered(path).into());
        }
        if self.files().await?.binary_search(&path).is_err() {
            return Err(Refused::NotListed(path).into());
        }
        let full = paths::resolve(&self.root, &path)?;
        let meta = tokio::fs::metadata(&full)
            .await
            .map_err(|_| other(format!("`{path}` could not be read")))?;
        if !meta.is_file() {
            return Err(other(format!("`{path}` is not a file")));
        }
        if meta.len() > MAX_FILE {
            return Err(other(format!(
                "`{path}` is over {} MiB, too large to share",
                MAX_FILE >> 20
            )));
        }
        let bytes = tokio::fs::read(&full)
            .await
            .map_err(|_| other(format!("`{path}` could not be read")))?;
        let text = std::str::from_utf8(&bytes)
            .ok()
            .filter(|text| !text.contains('\0'))
            .ok_or_else(|| other(format!("`{path}` is binary, not text")))?;
        Ok(numbered(&path, text, start_line, end_line))
    }

    pub(crate) async fn diff(&self, scope: DiffScope, offset: u64) -> Result<String, ReadError> {
        let base = match scope {
            DiffScope::Working => None,
            DiffScope::Branch | DiffScope::All => Some(self.base().await?),
        };
        // What to compare: (old side, new side); no new side is the
        // working tree.
        let (from, to, against) = match (&base, scope) {
            (None, _) => ("HEAD".to_owned(), None, "HEAD".to_owned()),
            (Some((name, commit)), DiffScope::Branch) => (
                commit.clone(),
                Some("HEAD"),
                format!("{name} ({})", short(commit)),
            ),
            (Some((name, commit)), _) => {
                (commit.clone(), None, format!("{name} ({})", short(commit)))
            },
        };
        let mut revs = vec![from.as_str()];
        revs.extend(to);
        // Submodules: only their recorded commit is compared. Their own
        // files are outside every rule here (secret names, filters), and
        // checking whether one is dirty runs its filters.
        let mut names = vec![
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--ignore-submodules=dirty",
        ];
        names.extend(&revs);
        names.extend(["--", UNFILTERED]);
        let changed = self.git(&names).await?;
        let left_out = left_out(&changed.bytes)?;
        let (diff, dropped) = self.patch(&revs, &left_out).await?;
        let hidden = left_out.len() + dropped;
        let mut text = String::from_utf8_lossy(&diff.bytes).into_owned();
        if diff.cut {
            text.push_str("\n[the diff goes on; the rest is too large to share]\n");
        }
        if to.is_none() {
            let new = self.new_files().await?;
            if !new.is_empty() {
                let _ = writeln!(
                    text,
                    "\nNew files not added to git yet (read them with read_file):"
                );
                for path in new.iter().take(MAX_NEW_FILES) {
                    let _ = writeln!(text, "  {path}");
                }
                if new.len() > MAX_NEW_FILES {
                    let _ = writeln!(text, "  ... and {} more", new.len() - MAX_NEW_FILES);
                }
            }
        }
        let scope = match scope {
            DiffScope::Working => "uncommitted changes",
            DiffScope::Branch => "this branch's commits",
            DiffScope::All => "this branch's commits and uncommitted changes",
        };
        let mut header = format!("{scope}, against {against}");
        if hidden > 0 {
            let _ = write!(header, "; {hidden} secret-looking file(s) left out");
        }
        if text.trim().is_empty() {
            return Ok(format!("{header}\n---\nNo changes."));
        }
        Ok(page(&header, &text, offset))
    }

    /// The patch for `revs` without what a guest may not see, and how many
    /// of its files were dropped. `left_out` excludes what an earlier name
    /// list found; the repository may have changed since, so the rule is
    /// decided again on the patch itself.
    async fn patch(
        &self,
        revs: &[&str],
        left_out: &[OsString],
    ) -> Result<(Output, usize), ReadError> {
        let mut args: Vec<OsString> = [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            "--ignore-submodules=dirty",
            "--submodule=short",
            // Whatever `diff.noprefix` or `diff.mnemonicPrefix` say, so
            // that `shown` can read every section's header.
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ]
        .iter()
        .chain(revs)
        .chain(&["--", UNFILTERED])
        .map(OsString::from)
        .collect();
        args.extend(left_out.iter().cloned());
        let diff = self.git(&args).await?;
        let (bytes, dropped) = shown(&diff.bytes);
        Ok((
            Output {
                bytes,
                cut: diff.cut,
            },
            dropped,
        ))
    }

    /// Whether `path` has a `filter` attribute, set, unset, or valued.
    async fn filtered(&self, path: &str) -> Result<bool, ReadError> {
        let out = self
            .git(&["check-attr", "-z", "filter", "--", path])
            .await?;
        // `<path> NUL filter NUL <value> NUL`.
        let value = out.bytes.split(|byte| *byte == 0).nth(2);
        Ok(value != Some(b"unspecified".as_slice()))
    }

    /// Untracked files git would add, shareable ones only.
    async fn new_files(&self) -> Result<Vec<String>, ReadError> {
        let out = self
            .git(&[
                "ls-files",
                "-z",
                "--others",
                "--exclude-standard",
                "--",
                UNFILTERED,
            ])
            .await?;
        Ok(out
            .bytes
            .split(|byte| *byte == 0)
            .filter_map(|path| std::str::from_utf8(path).ok())
            .filter(|path| !path.is_empty() && paths::shareable(path))
            .map(str::to_owned)
            .collect())
    }

    /// The branch this one started from, and where it left it: the
    /// remote's default branch, else `main` or `master`.
    async fn base(&self) -> Result<(String, String), ReadError> {
        let mut candidates = Vec::new();
        if let Ok(out) = self
            .git(&[
                "symbolic-ref",
                "--quiet",
                "--short",
                "refs/remotes/origin/HEAD",
            ])
            .await
            && let Ok(name) = String::from_utf8(out.bytes)
        {
            candidates.push(name.trim().to_owned());
        }
        candidates.extend(["origin/main", "origin/master", "main", "master"].map(String::from));
        for name in candidates {
            let Ok(out) = self.git(&["merge-base", "HEAD", &name]).await else {
                continue;
            };
            let commit = String::from_utf8_lossy(&out.bytes).trim().to_owned();
            if !commit.is_empty() {
                return Ok((name, commit));
            }
        }
        Err(other(
            "no base branch found (origin's default, main, or master); try scope `working`",
        ))
    }
}

/// Exclude pathspecs for every changed path a guest may not see: secret
/// looking ones, `.git`, and names that are not UTF-8, which the secret
/// check cannot read as written. Built from git's raw bytes, so the
/// exclusion names exactly the file git listed.
fn left_out(names: &[u8]) -> Result<Vec<OsString>, ReadError> {
    names
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .filter(|path| std::str::from_utf8(path).map_or(true, |path| !paths::shareable(path)))
        .map(|path| {
            let mut spec = b":(exclude,literal)".to_vec();
            spec.extend_from_slice(path);
            raw_os_string(spec)
        })
        .collect()
}

/// A patch without the files a guest may not see, and how many were
/// dropped. A section is kept only when its header reads
/// `diff --git a/<path> b/<path>` with a UTF-8 path [`paths::shareable`]
/// accepts: a quoted or unreadable name, or any other header shape, drops
/// it too.
fn shown(patch: &[u8]) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(patch.len());
    let mut dropped = 0;
    let mut keep = true;
    for line in patch.split_inclusive(|byte| *byte == b'\n') {
        // Patch lines start with a space, `+`, `-`, `@`, or `\`, and
        // extended headers with a word other than `diff`: this is always
        // a section's first line.
        if line.starts_with(b"diff ") {
            keep = line
                .strip_prefix(b"diff --git ")
                .map(|header| header.strip_suffix(b"\n").unwrap_or(header))
                .and_then(header_path)
                .and_then(|path| std::str::from_utf8(path).ok())
                .is_some_and(paths::shareable);
            dropped += usize::from(!keep);
        }
        if keep {
            out.extend_from_slice(line);
        }
    }
    (out, dropped)
}

/// The path in `a/<path> b/<path>`: with renames off, both sides name the
/// same path, so a space in it cannot mislead.
fn header_path(header: &[u8]) -> Option<&[u8]> {
    let rest = header.strip_prefix(b"a/")?;
    let half = rest.len().checked_sub(3)? / 2;
    let (path, other) = rest.split_at_checked(half)?;
    (other.strip_prefix(b" b/") == Some(path)).then_some(path)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)]
fn raw_os_string(bytes: Vec<u8>) -> Result<OsString, ReadError> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes))
}

/// Without raw bytes for arguments, a name that is not UTF-8 cannot be
/// excluded: refuse the whole diff rather than show it.
#[cfg(not(unix))]
fn raw_os_string(bytes: Vec<u8>) -> Result<OsString, ReadError> {
    String::from_utf8(bytes)
        .map(OsString::from)
        .map_err(|_| other("a changed file's name is not UTF-8, so the diff is not shared"))
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// Run git in `dir`, reading at most [`MAX_GIT_OUTPUT`] of its output.
async fn git_in<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Output, ReadError> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        // Never run a filesystem monitor the repository names.
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotePath=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| other("git is not available on the host"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| other("git gave no output"))?;
    let run = async {
        let mut bytes = Vec::new();
        (&mut stdout)
            .take(MAX_GIT_OUTPUT as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| other("git output could not be read"))?;
        let cut = bytes.len() > MAX_GIT_OUTPUT;
        bytes.truncate(MAX_GIT_OUTPUT);
        if cut {
            // Stop it rather than read the rest.
            let _ = child.start_kill();
            return Ok(Output { bytes, cut });
        }
        let status = child
            .wait()
            .await
            .map_err(|_| other("git did not finish"))?;
        if !status.success() {
            return Err(other("git could not read the repository"));
        }
        Ok(Output { bytes, cut })
    };
    tokio::time::timeout(GIT_TIMEOUT, run)
        .await
        .map_err(|_| other("git took too long"))?
}

/// One page of `text` from byte `offset` (moved back to a line start), cut
/// at a line end, under a header saying where the next page starts.
pub(crate) fn page(header: &str, text: &str, offset: u64) -> String {
    let limit = MAX_CODE_PAGE - HEADER_ROOM;
    let mut start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(text.len());
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    start = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let rest = &text[start..];
    let mut end = rest.len();
    if end > limit {
        let mut cut = limit;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        // A line longer than a page is cut mid-line rather than never sent.
        end = rest[..cut].rfind('\n').map_or(cut, |at| at + 1);
    }
    let end_at = start + end;
    let place = if end_at < text.len() {
        format!("next_offset: {end_at}")
    } else {
        "end of diff".into()
    };
    format!(
        "{header}; bytes {start}-{end_at} of {}; {place}\n---\n{}",
        text.len(),
        &rest[..end]
    )
}

/// Lines `start..=end` of a file, numbered, as many as fit a page.
fn numbered(path: &str, text: &str, start: Option<u64>, end: Option<u64>) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let first = usize::try_from(start.unwrap_or(1).max(1)).unwrap_or(usize::MAX);
    let last = end
        .and_then(|end| usize::try_from(end).ok())
        .unwrap_or(total)
        .min(total);
    let mut body = String::new();
    let mut shown = first.saturating_sub(1);
    for (index, line) in lines.iter().enumerate().take(last).skip(first - 1) {
        let mut row = format!("{:>6}  {line}\n", index + 1);
        let room = MAX_CODE_PAGE - HEADER_ROOM;
        if body.len() + row.len() > room {
            if !body.is_empty() {
                break;
            }
            // One line longer than a page: show its start, and say so.
            let mut cut = room - 32;
            while !row.is_char_boundary(cut) {
                cut -= 1;
            }
            row.truncate(cut);
            row.push_str(" [line cut: too long]\n");
        }
        body.push_str(&row);
        shown = index + 1;
    }
    if first > total || shown < first {
        return format!("{path}: {total} lines; nothing at line {first}");
    }
    let mut out = format!("{path}: lines {first}-{shown} of {total}");
    if shown < last {
        let _ = write!(out, "; continue with start_line {}", shown + 1);
    }
    out.push_str("\n---\n");
    out.push_str(&body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_exclude_secret_and_unreadable_names_by_their_bytes() -> Result<(), ReadError> {
        let names = b"src/lib.rs\0.env\0bad\xffname.rs\0deploy/tls.pem\0";
        let left = left_out(names)?;
        let shown: Vec<String> = left
            .iter()
            .map(|spec| spec.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            shown,
            [
                ":(exclude,literal).env",
                ":(exclude,literal)bad\u{fffd}name.rs",
                ":(exclude,literal)deploy/tls.pem",
            ]
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(
                left[1].as_bytes().ends_with(b"bad\xffname.rs"),
                "raw bytes kept"
            );
        }
        Ok(())
    }

    #[test]
    fn patches_keep_only_sections_of_shareable_files() {
        let section =
            |header: &[u8]| [header, b"\n--- x\n+++ y\n@@ -1 +1 @@\n-old\n+new\n"].concat();
        let patch = [
            section(b"diff --git a/src/lib.rs b/src/lib.rs"),
            section(b"diff --git a/config/app-secrets.yml b/config/app-secrets.yml"),
            section(b"diff --git a/my file.rs b/my file.rs"),
            section(b"diff --git \"a/we\\\"ird.rs\" \"b/we\\\"ird.rs\""),
            section(b"diff --git a/bad\xffname.rs b/bad\xffname.rs"),
            section(b"diff --git a/x.rs b/.env"),
            section(b"diff --cc src/lib.rs"),
            section(b"diff --git src/lib.rs src/lib.rs"),
        ]
        .concat();
        let (kept, dropped) = shown(&patch);
        let kept = String::from_utf8_lossy(&kept);
        let headers: Vec<&str> = kept.lines().filter(|l| l.starts_with("diff ")).collect();
        assert_eq!(
            headers,
            [
                "diff --git a/src/lib.rs b/src/lib.rs",
                "diff --git a/my file.rs b/my file.rs"
            ]
        );
        assert_eq!(kept.matches("+new").count(), 2, "{kept}");
        assert_eq!(dropped, 6);
    }

    /// The name list is taken before the patch: a secret-looking file that
    /// changes in between is still kept out, decided on the patch itself,
    /// whatever the host's prefix settings.
    #[tokio::test]
    async fn a_file_changed_after_the_name_list_is_still_left_out() -> Result<(), ReadError> {
        let root =
            std::env::temp_dir().join(format!("duet-code-patch-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .map_err(|error| other(error.to_string()))
        };
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap_or(&root))
                .and_then(|()| std::fs::write(path, text))
                .map_err(|error| other(error.to_string()))
        };
        std::fs::create_dir_all(&root).map_err(|error| other(error.to_string()))?;
        run(&["init", "-q", "-b", "main"])?;
        write("src/lib.rs", "fn one() {}\n")?;
        write("config/app-secrets.yml", "a: 1\n")?;
        run(&["add", "-A"])?;
        run(&["commit", "-qm", "base"])?;
        run(&["config", "diff.noprefix", "true"])?;
        run(&["config", "diff.mnemonicPrefix", "true"])?;
        write("src/lib.rs", "fn one() {}\nfn two() {}\n")?;
        let repo = Repo::find(&root).await.ok_or_else(|| other("no repo"))?;
        // The name list saw only src/lib.rs; then the secret changes.
        write("config/app-secrets.yml", "a: 1\nMARKER=changed\n")?;
        let (patch, dropped) = repo.patch(&["HEAD"], &[]).await?;
        let patch = String::from_utf8_lossy(&patch.bytes).into_owned();
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            !patch.contains("MARKER") && !patch.contains("secrets"),
            "{patch}"
        );
        assert!(patch.contains("+fn two() {}"), "{patch}");
        assert_eq!(dropped, 1);
        Ok(())
    }

    #[test]
    fn pages_cut_at_line_ends_and_say_where_to_go_on() {
        let line = format!("{}\n", "x".repeat(99));
        let text = line.repeat(2_000);
        let first = page("diff", &text, 0);
        let next = first
            .split("next_offset: ")
            .nth(1)
            .and_then(|rest| rest.split('\n').next())
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or_default();
        assert!(next > 0 && next.is_multiple_of(100), "{next}");
        assert!(first.len() <= MAX_CODE_PAGE, "{}", first.len());
        // An offset mid-line starts at that line.
        let second = page("diff", &text, next as u64 + 5);
        assert!(second.contains(&format!("bytes {next}-")), "{second:.80}");
        let last = page("diff", &text, text.len() as u64 - 50);
        assert!(last.contains("end of diff"), "{last:.80}");
    }

    #[test]
    fn files_are_numbered_and_bounded() {
        let text = "a\nb\nc\n";
        assert_eq!(
            numbered("f", text, None, None),
            "f: lines 1-3 of 3\n---\n     1  a\n     2  b\n     3  c\n"
        );
        assert_eq!(
            numbered("f", text, Some(2), Some(2)),
            "f: lines 2-2 of 3\n---\n     2  b\n"
        );
        assert_eq!(
            numbered("f", text, Some(9), None),
            "f: 3 lines; nothing at line 9"
        );
        let long = numbered("f", &"z".repeat(100_000), None, None);
        assert!(long.contains("[line cut: too long]") && long.len() <= MAX_CODE_PAGE);
        let big = "y".repeat(200) + "\n";
        let big = big.repeat(1_000);
        let out = numbered("f", &big, None, None);
        assert!(out.len() <= MAX_CODE_PAGE);
        assert!(out.contains("continue with start_line"), "{:.80}", out);
    }
}
