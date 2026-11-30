//! Which repository paths a guest may name, checked on the host: the
//! relay and the guest are both untrusted.

use std::path::{Path, PathBuf};

use duet_protocol::code::is_secret_path;

/// Why a path was refused, worded for the guest.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Refused {
    #[error("paths are relative to the repository root, with no `..`, `.`, or empty parts")]
    Shape,
    #[error("`.git` is never shared")]
    GitDir,
    #[error("`{0}` looks like it holds a secret, so it is never shared")]
    Secret(String),
    #[error("`{0}` is not a file git tracks or would add (it may be ignored, or not exist)")]
    NotListed(String),
    #[error(
        "`{0}` has a git filter (such as git-crypt or LFS): its working copy may be a \
         decrypted secret, so it is never shared"
    )]
    Filtered(String),
    #[error("`{0}` is or goes through a symbolic link, which is never followed")]
    Symlink(String),
    #[error("`{0}` is outside the repository")]
    Outside(String),
}

/// A guest's path in the one form the host compares: `a/b/c`, relative,
/// no empty, `.`, or `..` parts. An empty path is the root.
pub(crate) fn normalize(path: &str) -> Result<String, Refused> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.starts_with('/') || trimmed.contains(['\\', '\0']) {
        return Err(Refused::Shape);
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.iter().any(|part| matches!(*part, "" | "." | "..")) {
        return Err(Refused::Shape);
    }
    if parts.iter().any(|part| part.eq_ignore_ascii_case(".git")) {
        return Err(Refused::GitDir);
    }
    Ok(parts.join("/"))
}

/// Whether a path git listed may be shown at all.
pub(crate) fn shareable(path: &str) -> bool {
    !is_secret_path(path)
        && !path
            .split('/')
            .any(|part| part.eq_ignore_ascii_case(".git"))
}

/// A file a guest may read: `path` (already normalized and listed by git)
/// under `root`, reached without following any symbolic link, and still
/// inside `root` once resolved.
pub(crate) fn resolve(root: &Path, path: &str) -> Result<PathBuf, Refused> {
    let mut at = root.to_path_buf();
    for part in path.split('/') {
        at.push(part);
        let is_link = std::fs::symlink_metadata(&at)
            .map(|meta| meta.file_type().is_symlink())
            .map_err(|_| Refused::NotListed(path.to_owned()))?;
        if is_link {
            return Err(Refused::Symlink(path.to_owned()));
        }
    }
    let resolved = at
        .canonicalize()
        .map_err(|_| Refused::NotListed(path.to_owned()))?;
    if !resolved.starts_with(root) {
        return Err(Refused::Outside(path.to_owned()));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_relative_and_plain() {
        assert_eq!(normalize("src/main.rs"), Ok("src/main.rs".into()));
        assert_eq!(normalize("src/"), Ok("src".into()));
        assert_eq!(normalize(""), Ok(String::new()));
        for bad in [
            "/etc/passwd",
            "../outside",
            "src/../../x",
            "./src",
            "src//x",
            "a\\..\\b",
            "a\0b",
        ] {
            assert_eq!(normalize(bad), Err(Refused::Shape), "{bad}");
        }
        assert_eq!(normalize(".git/config"), Err(Refused::GitDir));
        assert_eq!(normalize("sub/.GIT/HEAD"), Err(Refused::GitDir));
    }

    #[test]
    fn secrets_and_git_are_not_shareable() {
        assert!(shareable("src/main.rs"));
        assert!(!shareable(".env.local"));
        assert!(!shareable("deploy/server.pem"));
        assert!(!shareable("vendor/.git/config"));
    }
}
