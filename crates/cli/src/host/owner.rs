//! The user's owner key for the relay `duet` starts on demand
//! (`duet_relay::owner`): kept in a file only this user can read, in a
//! directory of its own only this user can enter, so a relay that proves
//! it holds the key was started by this user.

use std::{
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use duet_relay::owner::OwnerKey;

const FILE: &str = "relay.key";

/// The owner key under `$XDG_STATE_HOME/duet`, else `~/.local/state/duet`
/// (state, not config: dotfile repositories often hold `~/.config`), made
/// on first use, and its file, for the relay started on demand.
pub(super) fn key() -> anyhow::Result<(OwnerKey, PathBuf)> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
        .context("no home directory for the relay's owner key")?;
    key_in(&base.join("duet"))
}

/// The owner key in `base/owner`, made on first use. That directory and
/// the file must be this user's and closed to others; `base` itself may be
/// a link, or open to the user's group.
pub(super) fn key_in(base: &Path) -> anyhow::Result<(OwnerKey, PathBuf)> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .create(base)
        .with_context(|| format!("could not create {}", base.display()))?;
    let dir = base.join("owner");
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {},
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {},
        Err(error) => {
            return Err(error).with_context(|| format!("could not create {}", dir.display()));
        },
    }
    let uid = rustix::process::getuid().as_raw();
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != uid {
        bail!(
            "{} is not your own directory: the relay's owner key cannot be kept there",
            dir.display()
        );
    }
    // Ours, so nobody else made it: close it if something opened it.
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = dir.join(FILE);
    if std::fs::symlink_metadata(&path).is_err() {
        create(&dir, &path)?;
    }
    let meta = std::fs::symlink_metadata(&path)?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        bail!(
            "{} is not a file only you can read: remove it, and duet makes a new one",
            path.display()
        );
    }
    let key = std::fs::read(&path).with_context(|| format!("could not read {}", path.display()))?;
    if key.len() < 32 {
        bail!(
            "{} is too short: remove it, and duet makes a new one",
            path.display()
        );
    }
    Ok((OwnerKey::new(key), path))
}

/// Write a new key whole under another name, then link it in place: two
/// first runs at once never read a half-written key, and the first one
/// linked wins.
fn create(dir: &Path, path: &Path) -> anyhow::Result<()> {
    let mut random = [0_u8; 32];
    getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    let draft = dir.join(format!("{FILE}.{}.new", hex::encode(&random[..8])));
    let mut key = [0_u8; 32];
    getrandom::fill(&mut key).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&draft)
        .and_then(|mut file| file.write_all(hex::encode(key).as_bytes()))
        .and_then(|()| match std::fs::hard_link(&draft, path) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
            _ => Ok(()),
        });
    let _ = std::fs::remove_file(&draft);
    written.with_context(|| format!("could not create {}", path.display()))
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
        let proof = key.proof("n").context("no proof")?;
        assert!(
            again.verifies("n", &proof),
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
}
