//! Code the host's agent asks to send along (`include_code`): only files
//! git tracks in this working tree, never ignored ones, never ones named or
//! shaped like secrets, text only, and bounded.

use std::path::{Path, PathBuf};

use super::secrets::{find_secret, secret_path};

pub(crate) const MAX_FILES: usize = 8;
pub(crate) const MAX_FILE_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_TOTAL_BYTES: usize = 128 * 1024;

/// A file to send, as the specialist will see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Attached {
    /// Relative to the repository root, `/`-separated.
    pub(crate) path: String,
    pub(crate) text: String,
}

/// Read `paths` (relative to `cwd`) for a specialist, or say why not. One
/// file refused refuses them all: the agent then asks again without it.
pub(crate) async fn gather(cwd: &Path, paths: &[String]) -> Result<Vec<Attached>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    if paths.len() > MAX_FILES {
        return Err(format!("at most {MAX_FILES} files go to a specialist"));
    }
    let root = repository_root(cwd).await?;
    let mut attached: Vec<Attached> = Vec::new();
    let mut total = 0;
    for asked in paths {
        let file = one(&root, cwd, asked).await?;
        if attached.iter().any(|seen| seen.path == file.path) {
            continue;
        }
        total += file.text.len();
        if total > MAX_TOTAL_BYTES {
            return Err(format!(
                "the files come to more than {} KiB; send fewer",
                MAX_TOTAL_BYTES / 1024
            ));
        }
        attached.push(file);
    }
    Ok(attached)
}

async fn one(root: &Path, cwd: &Path, asked: &str) -> Result<Attached, String> {
    let shown = asked.escape_default().to_string();
    let full = cwd
        .join(asked)
        .canonicalize()
        .map_err(|_| format!("`{shown}`: no such file"))?;
    let Ok(relative) = full.strip_prefix(root) else {
        return Err(format!("`{shown}` is outside this repository"));
    };
    let relative = relative.to_path_buf();
    if let Some(why) = secret_path(&relative) {
        return Err(format!("`{shown}` is never sent: {why}"));
    }
    let meta = tokio::fs::metadata(&full)
        .await
        .map_err(|_| format!("`{shown}`: cannot read it"))?;
    if !meta.is_file() {
        return Err(format!("`{shown}` is not a file"));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("`{shown}` is over {} KiB", MAX_FILE_BYTES / 1024));
    }
    let name = relative.to_string_lossy().replace('\\', "/");
    if !git_ok(
        root,
        &[
            "--literal-pathspecs",
            "ls-files",
            "--error-unmatch",
            "--",
            &name,
        ],
    )
    .await
    {
        return Err(format!(
            "`{shown}` is not tracked by git: only tracked files are sent"
        ));
    }
    // `check-ignore` takes paths, not pathspecs. 0 is ignored, 1 is not;
    // anything else is an error, and refuses.
    match git_status(root, &["check-ignore", "--no-index", "-q", "--", &name]).await {
        Some(1) => {},
        Some(0) => return Err(format!("`{shown}` is ignored by git: it is never sent")),
        _ => {
            return Err(format!(
                "`{shown}`: git could not say whether it is ignored"
            ));
        },
    }
    let bytes = tokio::fs::read(&full)
        .await
        .map_err(|_| format!("`{shown}`: cannot read it"))?;
    let Ok(text) = String::from_utf8(bytes) else {
        return Err(format!("`{shown}` is not UTF-8 text"));
    };
    if text.contains('\0') {
        return Err(format!("`{shown}` is not text"));
    }
    if let Some(what) = find_secret(&text) {
        return Err(format!("`{shown}` seems to hold {what}: it is never sent"));
    }
    Ok(Attached { path: name, text })
}

/// The top of the git working tree `cwd` is in.
async fn repository_root(cwd: &Path) -> Result<PathBuf, String> {
    let output = tokio::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .map_err(|_| "git is needed to send code".to_owned())?;
    if !output.status.success() {
        return Err("code is only sent from a git repository".into());
    }
    let root = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    PathBuf::from(root)
        .canonicalize()
        .map_err(|_| "cannot find this repository".into())
}

async fn git_ok(root: &Path, args: &[&str]) -> bool {
    git_status(root, args).await == Some(0)
}

/// The exit code of `git <args>` in `root`, if it ran.
async fn git_status(root: &Path, args: &[&str]) -> Option<i32> {
    tokio::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .ok()?
        .code()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn git(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
        let status = tokio::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await?;
        anyhow::ensure!(status.success(), "git {args:?}");
        Ok(())
    }

    #[tokio::test]
    async fn only_tracked_clean_text_files_go() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("duet-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src"))?;
        git(&dir, &["init", "-q"]).await?;
        std::fs::write(dir.join("src/lib.rs"), "pub fn add() {}\n")?;
        std::fs::write(dir.join(".gitignore"), "target/\n*.log\n")?;
        std::fs::write(dir.join("debug.log"), "noise\n")?;
        std::fs::write(dir.join("untracked.rs"), "fn x() {}\n")?;
        // Named like a pathspec that matches a tracked file: still untracked.
        std::fs::write(dir.join("src/*.rs"), "fn glob() {}\n")?;
        std::fs::write(dir.join(".env"), "A=b\n")?;
        let token = format!("const T: &str = \"ghp_{}\";\n", "z9".repeat(18));
        std::fs::write(dir.join("src/leak.rs"), token)?;
        std::fs::write(dir.join("big.txt"), "x".repeat(70 * 1024))?;
        git(
            &dir,
            &[
                "add",
                "-f",
                "src/lib.rs",
                ".gitignore",
                ".env",
                "src/leak.rs",
                "big.txt",
            ],
        )
        .await?;
        // Tracked although ignored: still never sent.
        git(&dir, &["add", "-f", "debug.log"]).await?;

        let ok = gather(&dir.join("src"), &["lib.rs".into(), "./lib.rs".into()]).await;
        assert_eq!(
            ok,
            Ok(vec![Attached {
                path: "src/lib.rs".into(),
                text: "pub fn add() {}\n".into()
            }]),
            "relative to where the agent runs, and once each"
        );
        let refused = |path: &'static str| {
            let dir = dir.clone();
            async move { gather(&dir, &[path.into()]).await.err().unwrap_or_default() }
        };
        assert!(refused("untracked.rs").await.contains("not tracked"));
        assert!(refused("src/*.rs").await.contains("not tracked"));
        assert!(refused("debug.log").await.contains("ignored"));
        assert!(refused(".env").await.contains("environment file"));
        assert!(refused("src/leak.rs").await.contains("a GitHub token"));
        assert!(refused("big.txt").await.contains("over 64 KiB"));
        assert!(
            refused("../etc/passwd").await.contains("outside")
                || refused("../etc/passwd").await.contains("no such")
        );
        assert!(refused("/etc/hosts").await.contains("outside"));
        assert!(refused("nope.rs").await.contains("no such file"));
        let many: Vec<String> = (0..=MAX_FILES).map(|_| "src/lib.rs".into()).collect();
        assert!(gather(&dir, &many).await.is_err());
        assert_eq!(gather(&dir, &[]).await, Ok(Vec::new()));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
