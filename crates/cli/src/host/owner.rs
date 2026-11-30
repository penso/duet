//! The user's owner key for the relay `duet` starts on demand
//! (`duet_relay::owner`): kept in a file only this user can read, in a
//! directory of its own only this user can enter, so a relay that proves
//! it holds the key was started by this user.

use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::OwnedFd,
        unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use duet_relay::owner::OwnerKey;
use rustix::fs::{AtFlags, Mode, OFlags};

const FILE: &str = "relay.key";
/// Longest key file read; a key is 64 hex characters.
const MAX_KEY: u64 = 4096;

/// The owner key under `$XDG_STATE_HOME/duet`, else `~/.local/state/duet`
/// (state, not config: dotfile repositories often hold `~/.config`), made
/// on first use, and its file, for the relay started on demand.
pub(super) fn key() -> anyhow::Result<(OwnerKey, PathBuf)> {
    let base = state_dir(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))?;
    key_in(&base.join("duet"))
}

/// The owner key if one was made already, without making one: for `duet
/// doctor`, which changes nothing.
pub(super) fn existing_key() -> anyhow::Result<Option<OwnerKey>> {
    let base = state_dir(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))?;
    existing_key_in(&base.join("duet"))
}

/// [`existing_key`] in `base/owner`.
fn existing_key_in(base: &Path) -> anyhow::Result<Option<OwnerKey>> {
    let dir = base.join("owner");
    if std::fs::symlink_metadata(&dir).is_err() {
        return Ok(None);
    }
    let dir = open_dir(&dir)?;
    match rustix::fs::openat(&dir, FILE, read_flags(), Mode::empty()) {
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error).context("could not read the relay's owner key"),
        Ok(file) => Ok(Some(read_key(file, FILE)?)),
    }
}

/// Where state goes: `$XDG_STATE_HOME`, else `$HOME/.local/state`. Only
/// absolute paths count (a relative `XDG_STATE_HOME` is invalid, says the
/// XDG spec): an empty `HOME` must not put the key under whatever
/// directory duet runs in.
fn state_dir(
    xdg: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> anyhow::Result<PathBuf> {
    if let Some(dir) = xdg.map(PathBuf::from).filter(|dir| dir.is_absolute()) {
        return Ok(dir);
    }
    home.map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".local/state"))
        .context("no home directory for the relay's owner key (HOME is not an absolute path)")
}

/// The owner key in `base/owner`, made on first use. That directory and
/// the file must be this user's and closed to others. Both are opened once
/// and checked through what was opened, never looked up by path again, so
/// swapping a path between the check and the read (`base` may be a link,
/// or open to the user's group) gets a key nobody else knows or nothing.
pub(super) fn key_in(base: &Path) -> anyhow::Result<(OwnerKey, PathBuf)> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .create(base)
        .with_context(|| format!("could not create {}", base.display()))?;
    let dir_path = base.join("owner");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir_path) {
        Ok(()) => {},
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {},
        Err(error) => {
            return Err(error).with_context(|| format!("could not create {}", dir_path.display()));
        },
    }
    let dir = open_dir(&dir_path)?;
    let path = dir_path.join(FILE);
    let file = match rustix::fs::openat(&dir, FILE, read_flags(), Mode::empty()) {
        Err(rustix::io::Errno::NOENT) => {
            create(&dir).with_context(|| format!("could not create {}", path.display()))?;
            rustix::fs::openat(&dir, FILE, read_flags(), Mode::empty())
        },
        opened => opened,
    }
    .with_context(|| {
        format!(
            "{} is not a file only you can read: remove it, and duet makes a new one",
            path.display()
        )
    })?;
    Ok((read_key(file, &path.display().to_string())?, path))
}

/// The key's directory, opened without following a link, and checked to
/// be this user's through the open handle; closed to others if it was
/// open.
fn open_dir(path: &Path) -> anyhow::Result<OwnedFd> {
    let refused = || {
        format!(
            "{} is not your own directory: the relay's owner key cannot be kept there",
            path.display()
        )
    };
    let dir = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .with_context(refused)?;
    let handle = File::from(dir);
    let meta = handle.metadata()?;
    if !meta.is_dir() || meta.uid() != rustix::process::getuid().as_raw() {
        bail!(refused());
    }
    // Ours, so nobody else made it: close it if something opened it.
    if meta.mode() & 0o077 != 0 {
        handle.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(OwnedFd::from(handle))
}

fn read_flags() -> OFlags {
    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NOCTTY
}

/// The key in an opened file, which must be a regular file of this
/// user's, closed to others, with no other name (a hard link from
/// elsewhere is not a key this directory made).
fn read_key(file: OwnedFd, name: &str) -> anyhow::Result<OwnerKey> {
    let file = File::from(file);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::getuid().as_raw()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        bail!("{name} is not a file only you can read: remove it, and duet makes a new one");
    }
    let mut key = Vec::new();
    file.take(MAX_KEY)
        .read_to_end(&mut key)
        .with_context(|| format!("could not read {name}"))?;
    if key.len() < 32 {
        bail!("{name} is too short: remove it, and duet makes a new one");
    }
    Ok(OwnerKey::new(key))
}

/// Write a new key whole under another name, then link it in place: two
/// first runs at once never read a half-written key, and the first one
/// linked wins. All relative to the checked directory.
fn create(dir: &OwnedFd) -> anyhow::Result<()> {
    let mut random = [0_u8; 32];
    getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    let draft = format!("{FILE}.{}.new", hex::encode(&random[..8]));
    let mut key = [0_u8; 32];
    getrandom::fill(&mut key).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    let file = rustix::fs::openat(
        dir,
        &draft,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?;
    let written = File::from(file)
        .write_all(hex::encode(key).as_bytes())
        .map_err(anyhow::Error::from)
        .and_then(
            |()| match rustix::fs::linkat(dir, &draft, dir, FILE, AtFlags::empty()) {
                Err(rustix::io::Errno::EXIST) | Ok(()) => Ok(()),
                Err(error) => Err(error.into()),
            },
        );
    let _ = rustix::fs::unlinkat(dir, &draft, AtFlags::empty());
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_made_once_and_kept_private() -> anyhow::Result<()> {
        let base = std::env::temp_dir().join(format!("duet-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (key, path) = key_in(&base)?;
        let (again, _) = key_in(&base)?;
        let at = std::net::SocketAddr::from(([127, 0, 0, 1], 7878));
        let proof = key.proof(at, "n").context("no proof")?;
        assert!(
            again.verifies(at, "n", &proof),
            "a second run reads the same key"
        );
        assert_eq!(std::fs::metadata(&path)?.mode() & 0o777, 0o600);
        let dir = base.join("owner");
        // A base open to the group, or a directory of ours left open, is
        // fine: the key's own directory is closed again.
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o775))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777))?;
        key_in(&base)?;
        assert_eq!(std::fs::metadata(&dir)?.mode() & 0o777, 0o700);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        assert!(
            key_in(&base).is_err(),
            "a key others can read proves nothing"
        );
        std::fs::remove_dir_all(&base)?;
        Ok(())
    }

    /// A key directory that is a link (another account's, say) is never
    /// used.
    #[test]
    fn a_linked_key_directory_is_refused() -> anyhow::Result<()> {
        let base = std::env::temp_dir().join(format!("duet-owner-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("elsewhere"))?;
        std::os::unix::fs::symlink(base.join("elsewhere"), base.join("owner"))?;
        assert!(key_in(&base).is_err());
        std::fs::remove_dir_all(&base)?;
        Ok(())
    }

    /// The key file is checked through the handle it is read from: a
    /// link to another file, or a second name for one (a hard link from
    /// elsewhere), is never taken for the key.
    #[test]
    fn a_linked_key_file_is_refused() -> anyhow::Result<()> {
        let base = std::env::temp_dir().join(format!("duet-owner-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (_, path) = key_in(&base)?;
        let known = base.join("known");
        std::fs::write(&known, "k".repeat(64))?;
        std::fs::set_permissions(&known, std::fs::Permissions::from_mode(0o600))?;
        std::fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&known, &path)?;
        assert!(key_in(&base).is_err(), "a symbolic link");
        std::fs::remove_file(&path)?;
        std::fs::hard_link(&known, &path)?;
        assert!(key_in(&base).is_err(), "a hard link");
        std::fs::remove_file(&path)?;
        key_in(&base)?;
        assert!(existing_key_in(&base)?.is_some());
        std::fs::remove_dir_all(&base)?;
        assert!(existing_key_in(&base)?.is_none(), "doctor makes none");
        assert!(!base.exists());
        Ok(())
    }

    /// Only absolute state directories count: an empty `HOME` or a
    /// relative `XDG_STATE_HOME` never puts the key under the working
    /// directory.
    #[test]
    fn the_key_never_lands_in_the_working_directory() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            state_dir(xdg.map(Into::into), home.map(Into::into)).ok()
        };
        assert_eq!(
            dir(Some("/x/state"), Some("/home/a")),
            Some(PathBuf::from("/x/state"))
        );
        assert_eq!(
            dir(Some("state"), Some("/home/a")),
            Some(PathBuf::from("/home/a/.local/state"))
        );
        assert_eq!(
            dir(Some(""), Some("/home/a")),
            Some(PathBuf::from("/home/a/.local/state"))
        );
        assert_eq!(dir(None, Some("")), None);
        assert_eq!(dir(Some("state"), Some("home")), None);
        assert_eq!(dir(None, None), None);
    }
}
