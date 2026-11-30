//! `~/.config/duet/config.toml`: defaults for flags left out.
//!
//! ```toml
//! relay = "https://duet.example.com"
//! host_page = false   # no private host page (default: true)
//! ```

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;

/// The relay used when neither `--relay` nor `DUET_RELAY` names one and the
/// config file does not either: one on this machine, started on demand.
pub(crate) const DEFAULT_RELAY: &str = "http://127.0.0.1:7878";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    relay: Option<String>,
    host_page: Option<bool>,
}

/// `$XDG_CONFIG_HOME/duet`, else `~/.config/duet`.
pub(crate) fn dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")))?;
    Some(base.join("duet"))
}

/// `$XDG_CONFIG_HOME/duet/config.toml`, else `~/.config/duet/config.toml`.
fn path() -> Option<PathBuf> {
    Some(dir()?.join("config.toml"))
}

fn load(path: &Path) -> anyhow::Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text)
            .map_err(|error| anyhow::anyhow!("{}", parse_error(&text, &error)))
            .with_context(|| format!("invalid {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

/// Where a TOML file stops parsing, and nothing of its text: the parser
/// shows the line it stopped on and can quote a value of the wrong type,
/// and these files hold links (a relay's credentials, a specialist's
/// join link).
pub(crate) fn parse_error(text: &str, error: &toml::de::Error) -> String {
    let Some(before) = error.span().and_then(|span| text.get(..span.start)) else {
        return "not valid TOML (details withheld: the file may hold links)".into();
    };
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |last| last.chars().count())
        + 1;
    format!(
        "not valid TOML at line {line}, column {column} (details withheld: the file may hold \
         links)"
    )
}

/// The relay to use: `chosen` (`--relay` or `DUET_RELAY`), then the config
/// file's, then [`DEFAULT_RELAY`]; and whether it is [`DEFAULT_RELAY`]
/// because nothing chose one: that relay must prove it is this user's own
/// (`host::owner`).
pub(crate) fn relay_choice(chosen: Option<String>) -> anyhow::Result<(String, bool)> {
    if let Some(relay) = chosen {
        return Ok((relay, false));
    }
    let from_file = match path() {
        Some(path) => load(&path)?.relay,
        None => None,
    };
    Ok(match from_file {
        Some(relay) => (relay, false),
        None => (DEFAULT_RELAY.to_owned(), true),
    })
}

/// Whether relay shares get a private host page: yes unless the config
/// file says `host_page = false`.
pub(crate) fn host_page() -> anyhow::Result<bool> {
    let from_file = match path() {
        Some(path) => load(&path)?.host_page,
        None => None,
    };
    Ok(from_file.unwrap_or(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_relay_and_rejects_typos() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("duet-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let file = dir.join("config.toml");
        assert_eq!(load(&file)?.relay, None, "a missing file is no config");
        std::fs::write(&file, "relay = \"https://duet.example.com\"\n")?;
        assert_eq!(
            load(&file)?.relay.as_deref(),
            Some("https://duet.example.com")
        );
        std::fs::write(&file, "host_page = false\n")?;
        assert_eq!(load(&file)?.host_page, Some(false));
        std::fs::write(&file, "relya = \"https://duet.example.com\"\n")?;
        assert!(load(&file).is_err());
        std::fs::remove_dir_all(&dir)?;
        assert_eq!(
            relay_choice(Some("http://x".into()))?,
            ("http://x".into(), false)
        );
        Ok(())
    }

    /// A relay URL can carry credentials: a file that does not parse is
    /// reported by line and column, never by its text.
    #[test]
    fn a_config_that_does_not_parse_never_shows_its_text() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("duet-config-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let file = dir.join("config.toml");
        for (text, line) in [
            ("relay = https://user:sekrit-token@relay.example\n", 1),
            (
                "\nhost_page = \"https://user:sekrit-token@relay.example\"\n",
                2,
            ),
        ] {
            std::fs::write(&file, text)?;
            let Err(error) = load(&file) else {
                anyhow::bail!("parsed: {text}");
            };
            for shown in [format!("{error:#}"), format!("{error:?}")] {
                assert!(!shown.contains("sekrit"), "{shown}");
                assert!(shown.contains(&format!("at line {line}, ")), "{shown}");
            }
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
