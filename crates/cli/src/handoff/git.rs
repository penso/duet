//! Git, run as a subprocess with bounded output, for both ends of a
//! handoff: what the host's work looks like (`collect`), and the commands
//! `duet handoff apply` runs.
//!
//! The user's git configuration could change what a diff looks like
//! (prefixes, renames, external diff tools), so every diff states what it
//! needs. Ignored files are never read, and no hook ever runs.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, bail};
use duet_protocol::{
    handoff::{Base, Commit, GitState, MAX_COMMITS, MAX_PATCH_BYTES, MAX_WITHHELD, header_path},
    injection::untrusted_block,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

use super::secrets::{holds_secret, is_secret_path, unquoted};

/// Most untracked files a handoff reads.
const MAX_UNTRACKED: usize = 200;

/// Largest output of a command that is not a diff.
const MAX_LISTING: usize = 1 << 20;

/// What every diff is asked for, whatever the user's configuration says.
const DIFF: [&str; 7] = [
    "--binary",
    "--no-renames",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

/// A repository, by its top directory.
pub(crate) struct Git {
    dir: PathBuf,
}

/// What a git command did.
pub(crate) struct Ran {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
}

impl Ran {
    pub(crate) fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// Why `git <args>` failed. Git's message names the paths it worked
    /// on, which in a handoff are the host's text, so it comes framed as
    /// untrusted data: whoever reads it, the guest agent included, sees
    /// where duet's words end.
    pub(crate) fn failed(&self, args: &[&str]) -> anyhow::Error {
        anyhow::anyhow!(
            "`git {}` failed, saying:\n{}",
            args.join(" "),
            untrusted_block("handoff git error", &self.stderr)
        )
    }

    /// Its output as one trimmed line, if it succeeded.
    fn line(&self) -> Option<String> {
        let text = String::from_utf8_lossy(&self.stdout).trim().to_owned();
        (self.ok() && !text.is_empty()).then_some(text)
    }
}

impl Git {
    pub(crate) fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The repository `dir` is in, or `None` outside one.
    pub(crate) async fn find(dir: &Path) -> anyhow::Result<Option<Self>> {
        let ran = Self::new(dir)
            .run(&["rev-parse", "--show-toplevel"], None, MAX_LISTING)
            .await?;
        Ok(ran.line().map(Self::new))
    }

    /// Run `git <args>` in the repository, `input` on its stdin, and keep
    /// at most `limit` bytes of its output: more is an error.
    pub(crate) async fn run(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
        limit: usize,
    ) -> anyhow::Result<Ran> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args([
                "--no-pager",
                "--no-optional-locks",
                "-c",
                "core.quotepath=on",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "diff.relative=false",
                // Patches come from another machine: a repository whose
                // hooks live in a tracked directory would run what the
                // patch wrote there on commit or checkout. No hooks.
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_EXTERNAL_DIFF")
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("could not run git")?;
        if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
            stdin.write_all(input).await?;
        }
        let mut stdout = Vec::new();
        if let Some(pipe) = child.stdout.take() {
            pipe.take(limit as u64 + 1).read_to_end(&mut stdout).await?;
        }
        if stdout.len() > limit {
            let _ = child.kill().await;
            bail!("`git {}` printed more than {limit} bytes", args.join(" "));
        }
        let mut stderr = String::new();
        if let Some(pipe) = child.stderr.take() {
            let mut bytes = Vec::new();
            pipe.take(4_096).read_to_end(&mut bytes).await?;
            stderr = String::from_utf8_lossy(&bytes).trim().to_owned();
        }
        let status = child.wait().await?;
        Ok(Ran {
            code: status.code(),
            stdout,
            stderr,
        })
    }

    /// One line of output, or `None` when the command failed.
    pub(crate) async fn line(&self, args: &[&str]) -> anyhow::Result<Option<String>> {
        Ok(self.run(args, None, MAX_LISTING).await?.line())
    }

    /// Whether `rev` names a commit here.
    pub(crate) async fn has_commit(&self, rev: &str) -> anyhow::Result<bool> {
        let rev = format!("{rev}^{{commit}}");
        Ok(self
            .run(&["cat-file", "-e", &rev], None, MAX_LISTING)
            .await?
            .ok())
    }

    /// Run a command that must succeed, saying what git said, framed, if
    /// not.
    pub(crate) async fn must(&self, args: &[&str], input: Option<&[u8]>) -> anyhow::Result<()> {
        let ran = self.run(args, input, MAX_LISTING).await?;
        if !ran.ok() {
            return Err(ran.failed(args));
        }
        Ok(())
    }
}

/// Where the work in `dir` stands, or `None` outside a repository or in
/// one without commits.
pub(crate) async fn collect(dir: &Path) -> anyhow::Result<Option<GitState>> {
    let Some(git) = Git::find(dir).await? else {
        return Ok(None);
    };
    let Some(head) = git
        .line(&["rev-parse", "--verify", "-q", "HEAD^{commit}"])
        .await?
    else {
        return Ok(None);
    };
    let branch = git.line(&["symbolic-ref", "--short", "-q", "HEAD"]).await?;
    let pushed = pushed(&git).await?;
    let base = base(&git).await?;
    let mut state = GitState {
        branch,
        head,
        pushed,
        base,
        ..GitState::default()
    };
    if let Some(base) = &state.base {
        state.commits = commits(&git, &base.commit).await?;
        if state.commits.len() > MAX_COMMITS {
            if state.pushed.is_none() {
                bail!(
                    "more than {MAX_COMMITS} commits are not on {}: push the branch, then hand \
                     off again",
                    base.name
                );
            }
            state.commits.truncate(MAX_COMMITS);
        }
    }
    let mut committed = Vec::new();
    let unpushed = state.pushed.is_none() && !state.commits.is_empty();
    if let Some(base) = state.base.as_ref().filter(|_| unpushed) {
        committed = diff(&git, &[base.commit.as_str(), "HEAD"]).await?;
    }
    let mut uncommitted = diff(&git, &["HEAD"]).await?;
    untracked(&git, &mut uncommitted, &mut state.withheld).await?;
    filtered(&git, &[&committed, &uncommitted], &mut state.withheld).await?;
    let kept = keep(&[&committed, &uncommitted], &mut state.withheld);
    [state.committed, state.uncommitted] = kept;
    state.withheld.truncate(MAX_WITHHELD);
    Ok(Some(state))
}

/// A remote branch that has `HEAD`, so the guest can fetch the commits.
async fn pushed(git: &Git) -> anyhow::Result<Option<String>> {
    let ran = git
        .run(
            &[
                "for-each-ref",
                "--contains",
                "HEAD",
                "--format=%(refname:short)",
                "refs/remotes",
            ],
            None,
            MAX_LISTING,
        )
        .await?;
    Ok(String::from_utf8_lossy(&ran.stdout)
        .lines()
        .find(|name| !name.ends_with("/HEAD") && !name.is_empty())
        .map(str::to_owned))
}

/// What the work branched from: the remote's default branch, else a
/// usual name, and where `HEAD` forked from it.
async fn base(git: &Git) -> anyhow::Result<Option<Base>> {
    let default = git
        .line(&["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"])
        .await?;
    let names = default
        .into_iter()
        .chain(["origin/main", "origin/master", "main", "master"].map(str::to_owned));
    for name in names {
        if let Some(commit) = git.line(&["merge-base", "HEAD", &name]).await? {
            return Ok(Some(Base { name, commit }));
        }
    }
    Ok(None)
}

async fn commits(git: &Git, base: &str) -> anyhow::Result<Vec<Commit>> {
    let range = format!("{base}..HEAD");
    let most = format!("-n{}", MAX_COMMITS + 1);
    let ran = git
        .run(&["log", &most, "--format=%H %s", &range], None, MAX_LISTING)
        .await?;
    Ok(String::from_utf8_lossy(&ran.stdout)
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(sha, subject)| Commit {
            sha: sha.to_owned(),
            subject: subject.to_owned(),
        })
        .collect())
}

/// `git diff <revs>` over tracked files, as git wrote it.
async fn diff(git: &Git, revs: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut args = vec!["diff", "--ignore-submodules=all"];
    args.extend(DIFF);
    args.extend(revs);
    args.push("--");
    let ran = git.run(&args, None, MAX_PATCH_BYTES).await.map_err(|_| {
        anyhow::anyhow!(
            "the changes are over the {MAX_PATCH_BYTES} bytes a handoff carries: commit and \
             push them, then hand off again"
        )
    })?;
    if !ran.ok() {
        bail!("git diff failed: {}", ran.stderr);
    }
    Ok(ran.stdout)
}

/// Untracked files that are not ignored, as new-file patches added to
/// `patch`; those that cannot be read are named in `withheld`.
async fn untracked(
    git: &Git,
    patch: &mut Vec<u8>,
    withheld: &mut Vec<String>,
) -> anyhow::Result<()> {
    let ran = git
        .run(
            &["ls-files", "--others", "--exclude-standard", "-z"],
            None,
            MAX_LISTING,
        )
        .await?;
    let paths: Vec<String> = ran
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    if paths.len() > MAX_UNTRACKED {
        bail!(
            "{} untracked files, over the {MAX_UNTRACKED} a handoff reads: commit or ignore \
             them, then hand off again",
            paths.len()
        );
    }
    for path in paths {
        if is_secret_path(&path) {
            withheld.push(path);
            continue;
        }
        let meta = tokio::fs::symlink_metadata(git.dir.join(&path)).await;
        let readable =
            meta.is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_PATCH_BYTES as u64);
        if !readable {
            withheld.push(path);
            continue;
        }
        let mut args = vec!["diff", "--no-index"];
        args.extend(DIFF);
        args.extend(["--", "/dev/null", path.as_str()]);
        let ran = git.run(&args, None, MAX_PATCH_BYTES * 2).await?;
        // `--no-index` answers 1 when the files differ, as a new one does.
        if ran.code != Some(1) {
            withheld.push(path);
            continue;
        }
        patch.extend_from_slice(&ran.stdout);
    }
    Ok(())
}

/// Files the patches touch that have a git filter (git-crypt, LFS): their
/// working copy may be a decrypted secret, so, as for code access (#18),
/// they are named in `withheld` and never leave.
async fn filtered(git: &Git, patches: &[&[u8]], withheld: &mut Vec<String>) -> anyhow::Result<()> {
    let paths: Vec<String> = patches
        .iter()
        .flat_map(|patch| chunks(patch))
        .map(|chunk| chunk_path(&String::from_utf8_lossy(chunk)))
        .filter(|path| !path.is_empty())
        .collect();
    if paths.is_empty() {
        return Ok(());
    }
    let input: Vec<u8> = paths
        .iter()
        .flat_map(|path| unquoted(path).into_bytes().into_iter().chain([0]))
        .collect();
    let ran = git
        .run(
            &["check-attr", "--stdin", "-z", "filter"],
            Some(&input),
            MAX_LISTING,
        )
        .await?;
    if !ran.ok() {
        bail!("git check-attr failed: {}", ran.stderr);
    }
    // `-z` answers `<path> NUL filter NUL <value> NUL`, in the order asked.
    let fields: Vec<&[u8]> = ran.stdout.split(|byte| *byte == 0).collect();
    for (path, answer) in paths.iter().zip(fields.chunks(3)) {
        let set = answer
            .get(2)
            .is_some_and(|value| !matches!(*value, b"unspecified" | b"unset"));
        if set && !withheld.contains(path) {
            withheld.push(path.clone());
        }
    }
    Ok(())
}

/// The patches minus every file that must not leave, decided per file
/// across all of them: a file withheld from one is left out of every one,
/// so what is kept still applies. The others are named in `withheld`:
/// secret names, keys on any line (added, removed, or context), binary
/// files, or bytes that are not UTF-8.
fn keep<const N: usize>(patches: &[&[u8]; N], withheld: &mut Vec<String>) -> [String; N] {
    for chunk in patches.iter().flat_map(|patch| chunks(patch)) {
        let text = String::from_utf8_lossy(chunk);
        let path = chunk_path(&text);
        // Binary content cannot be checked for keys, so it never leaves.
        let binary = text
            .lines()
            .any(|line| line == "GIT binary patch" || line.starts_with("Binary files "));
        let refused = std::str::from_utf8(chunk).is_err()
            || binary
            || is_secret_path(&path)
            || holds_secret(&text);
        if refused && !withheld.contains(&path) {
            withheld.push(path);
        }
    }
    patches.map(|patch| {
        chunks(patch)
            .into_iter()
            .filter_map(|chunk| std::str::from_utf8(chunk).ok())
            .filter(|text| !withheld.contains(&chunk_path(text)))
            .collect()
    })
}

/// A patch cut before each `diff --git` line.
fn chunks(patch: &[u8]) -> Vec<&[u8]> {
    const HEADER: &[u8] = b"diff --git ";
    let mut starts: Vec<usize> = (0..patch.len())
        .filter(|&at| (at == 0 || patch[at - 1] == b'\n') && patch[at..].starts_with(HEADER))
        .collect();
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    starts
        .iter()
        .zip(starts.iter().skip(1).chain([&patch.len()]))
        .map(|(&from, &to)| &patch[from..to])
        .filter(|chunk| !chunk.is_empty())
        .collect()
}

fn chunk_path(chunk: &str) -> String {
    chunk
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("diff --git "))
        .map(header_path)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(patch: &str, withheld: &mut Vec<String>) -> String {
        let [kept] = keep(&[patch.as_bytes()], withheld);
        kept
    }

    #[test]
    fn secret_files_and_keys_are_left_out_of_the_patch() {
        let patch = "diff --git a/src/a.rs b/src/a.rs\n+fn a() {}\n\
                     diff --git a/.env b/.env\n+KEY=1\n\
                     diff --git a/src/b.rs b/src/b.rs\n+const T: &str = \"ghp_123\";\n\
                     diff --git a/src/c.rs b/src/c.rs\n-gone\n";
        let mut withheld = Vec::new();
        assert_eq!(
            kept(patch, &mut withheld),
            "diff --git a/src/a.rs b/src/a.rs\n+fn a() {}\ndiff --git a/src/c.rs b/src/c.rs\n-gone\n"
        );
        assert_eq!(withheld, [".env", "src/b.rs"]);
    }

    #[test]
    fn a_file_withheld_from_one_patch_is_left_out_of_both() {
        // Committed with a key, then the key removed: neither patch may
        // carry it, and the uncommitted one alone would not apply.
        let committed = "diff --git a/cfg.rs b/cfg.rs\n+KEY = \"sk-ant-1\";\n\
                         diff --git a/a.rs b/a.rs\n+a\n";
        let uncommitted = "diff --git a/cfg.rs b/cfg.rs\n@@ -1 +1 @@\n-KEY = \"sk-ant-1\";\n+KEY = env();\n\
                           diff --git a/b.rs b/b.rs\n@@ -1,2 +1,2 @@\n token ghp_9\n-x\n+y\n";
        let mut withheld = Vec::new();
        let [committed, uncommitted] = keep(
            &[committed.as_bytes(), uncommitted.as_bytes()],
            &mut withheld,
        );
        assert_eq!(committed, "diff --git a/a.rs b/a.rs\n+a\n");
        assert_eq!(uncommitted, "");
        assert_eq!(
            withheld,
            ["cfg.rs", "b.rs"],
            "a key on a context line counts too"
        );
    }

    #[test]
    fn a_clean_chunk_of_a_withheld_file_is_left_out_too() {
        // Only the committed chunk holds the key; the uncommitted one is
        // clean, yet would not apply without the first.
        let committed = "diff --git a/cfg.rs b/cfg.rs\n+KEY = \"sk-ant-1\";\n+fn a() {}\n";
        let uncommitted = "diff --git a/cfg.rs b/cfg.rs\n@@ -2 +2 @@\n-fn a() {}\n+fn b() {}\n";
        let mut withheld = Vec::new();
        let [committed, uncommitted] = keep(
            &[committed.as_bytes(), uncommitted.as_bytes()],
            &mut withheld,
        );
        assert_eq!((committed.as_str(), uncommitted.as_str()), ("", ""));
        assert_eq!(withheld, ["cfg.rs"]);
    }

    /// A repository at `dir`, git run without the user's configuration.
    fn repo(dir: &Path, steps: &[&[&str]]) -> anyhow::Result<()> {
        for args in steps {
            let ran = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(*args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()?;
            anyhow::ensure!(ran.status.success(), "git {args:?}: {ran:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn files_with_a_git_filter_or_code_access_secret_names_are_withheld() -> anyhow::Result<()>
    {
        let dir = std::env::temp_dir().join(format!("duet-handoff-filter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join(".gitattributes"),
            "vault.txt filter=git-crypt diff=git-crypt\n",
        )?;
        std::fs::write(dir.join("vault.txt"), "old\n")?;
        std::fs::write(dir.join("lib.rs"), "fn a() {}\n")?;
        repo(
            &dir,
            &[
                &["init", "-q", "-b", "main"],
                &["add", "."],
                &["commit", "-qm", "init"],
            ],
        )?;
        // Decrypted in the working tree, as git-crypt leaves it.
        std::fs::write(dir.join("vault.txt"), "DECRYPTED_SECRET\n")?;
        std::fs::write(dir.join("lib.rs"), "fn a() {}\nfn b() {}\n")?;
        std::fs::write(dir.join("token.json"), "{}\n")?;
        let state = collect(&dir).await?.context("no repository")?;
        assert!(
            state.withheld.contains(&"vault.txt".to_owned()),
            "{:?}",
            state.withheld
        );
        assert!(
            state.withheld.contains(&"token.json".to_owned()),
            "{:?}",
            state.withheld
        );
        assert!(
            !state.uncommitted.contains("DECRYPTED_SECRET"),
            "{}",
            state.uncommitted
        );
        assert!(
            state.uncommitted.contains("+fn b() {}"),
            "{}",
            state.uncommitted
        );
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn files_that_are_not_utf8_are_withheld_whole() {
        let mut patch = b"diff --git a/latin1.txt b/latin1.txt\n+caf".to_vec();
        patch.extend([0xe9, b'\n']);
        let mut withheld = Vec::new();
        assert_eq!(keep(&[&patch], &mut withheld), [""]);
        assert_eq!(withheld, ["latin1.txt"]);
        assert_eq!(kept("", &mut withheld), "");
    }

    #[test]
    fn binary_files_are_withheld_since_they_cannot_be_checked() {
        let patch = "diff --git a/key.bin b/key.bin\nnew file mode 100644\nGIT binary patch\n\
                     literal 4\nLcmZ?wbYuVk0IC37\n\nliteral 0\nHcmV?d00001\n\n";
        let mut withheld = Vec::new();
        assert_eq!(kept(patch, &mut withheld), "");
        assert_eq!(withheld, ["key.bin"]);
    }
}
