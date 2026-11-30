//! The specialists this machine knows: `~/.config/duet/specialists.toml`.
//!
//! ```toml
//! [[specialist]]
//! name = "rust"
//! description = "Async Rust and borrow checker questions"
//! # Either a command started on this machine for each question …
//! command = ["claude", "-p", "--mcp-config", "{mcp_config}"]
//! # … or a duet link to a long-lived shared session of a specialist agent:
//! # link = "https://duet.example.com/j/<session>/<token>"
//! timeout_secs = 300
//! ```
//!
//! A link is a credential to someone's session, so the file is written
//! readable by its owner only and links are never printed.

use std::{
    fmt,
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, anyhow, bail};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};

use crate::join::Target;

/// How long a specialist has to answer by default, and the bounds of
/// `timeout_secs`.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
const MIN_TIMEOUT_SECS: u64 = 30;
const MAX_TIMEOUT_SECS: u64 = 30 * 60;

/// Specialists kept in the file, at most.
const MAX_SPECIALISTS: usize = 64;
const MAX_NAME: usize = 32;
const MAX_DESCRIPTION: usize = 200;

/// The file as written on disk.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default, rename = "specialist")]
    specialists: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entry")
            .field("name", &self.name)
            .field("link", &self.link.as_ref().map(|_| "[redacted]"))
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

/// How a specialist is reached.
#[derive(Clone)]
pub(crate) enum Reach {
    /// A program and its arguments, started for each question.
    Command(Vec<String>),
    /// A join link to a specialist's long-lived shared session.
    Link(SecretString),
}

impl fmt::Debug for Reach {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command(command) => f.debug_tuple("Command").field(command).finish(),
            Self::Link(_) => f.write_str("Link([redacted])"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Specialist {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) reach: Reach,
    pub(crate) timeout: Duration,
}

impl Specialist {
    pub(crate) fn new(
        name: &str,
        description: &str,
        reach: Reach,
        timeout_secs: Option<u64>,
    ) -> anyhow::Result<Self> {
        Entry {
            name: name.to_owned(),
            description: description.to_owned(),
            link: match &reach {
                Reach::Link(link) => Some(link.expose_secret().to_owned()),
                Reach::Command(_) => None,
            },
            command: match &reach {
                Reach::Command(command) => command.clone(),
                Reach::Link(_) => Vec::new(),
            },
            timeout_secs,
        }
        .check()
    }

    /// Where it is, for the person and the agent: the program, or the
    /// link's host, never the link itself.
    pub(crate) fn place(&self) -> String {
        match &self.reach {
            Reach::Command(command) => {
                let program = command.first().map(String::as_str).unwrap_or_default();
                let program = Path::new(program)
                    .file_name()
                    .map_or_else(|| program.into(), |name| name.to_string_lossy());
                format!("a command on this machine (`{program}`)")
            },
            Reach::Link(link) => match Target::parse(link.expose_secret()) {
                Ok(Target::Http { mcp_url }) => url::Url::parse(&mcp_url)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_owned))
                    .map_or_else(
                        || "a shared session".into(),
                        |host| format!("a shared session on {host}"),
                    ),
                _ => "an end-to-end shared session".into(),
            },
        }
    }

    fn entry(&self) -> Entry {
        let (link, command) = match &self.reach {
            Reach::Link(link) => (Some(link.expose_secret().to_owned()), Vec::new()),
            Reach::Command(command) => (None, command.clone()),
        };
        Entry {
            name: self.name.clone(),
            description: self.description.clone(),
            link,
            command,
            timeout_secs: (self.timeout != DEFAULT_TIMEOUT).then_some(self.timeout.as_secs()),
        }
    }
}

impl Entry {
    fn check(self) -> anyhow::Result<Specialist> {
        // Not quoted back: a link put under `name` by mistake would be.
        if !valid_name(&self.name) {
            bail!("a specialist's name must be 1 to {MAX_NAME} letters, digits, or -_.");
        }
        let description = self.description.trim();
        if description.is_empty()
            || description.chars().count() > MAX_DESCRIPTION
            || description.chars().any(char::is_control)
        {
            bail!(
                "specialist `{}` needs a one-line description of at most {MAX_DESCRIPTION} \
                 characters",
                self.name
            );
        }
        let reach = match (self.link, self.command.is_empty()) {
            (Some(link), true) => {
                Target::parse(&link)
                    .with_context(|| format!("specialist `{}` has a bad link", self.name))?;
                Reach::Link(SecretString::from(link.trim().to_owned()))
            },
            (None, false) => {
                if self.command[0].trim().is_empty() {
                    bail!("specialist `{}` has an empty command", self.name);
                }
                // A link as the program would be shown by `place`; it
                // belongs under `link`.
                if self.command[0].contains("://") {
                    bail!(
                        "specialist `{}`'s command is a link, not a program: put a link under \
                         `link`",
                        self.name
                    );
                }
                Reach::Command(self.command)
            },
            _ => bail!(
                "specialist `{}` needs either a link or a command, not both",
                self.name
            ),
        };
        let timeout = self.timeout_secs.map_or(DEFAULT_TIMEOUT, |secs| {
            Duration::from_secs(secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS))
        });
        Ok(Specialist {
            name: self.name,
            description: description.to_owned(),
            reach,
            timeout,
        })
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Every specialist in the file, in its order.
#[derive(Debug, Default)]
pub(crate) struct Directory {
    pub(crate) specialists: Vec<Specialist>,
}

impl Directory {
    /// The specialist named `name`, ignoring case.
    pub(crate) fn find(&self, name: &str) -> Option<&Specialist> {
        self.specialists
            .iter()
            .find(|specialist| specialist.name.eq_ignore_ascii_case(name.trim()))
    }

    pub(crate) fn add(&mut self, specialist: Specialist) -> anyhow::Result<()> {
        if self.find(&specialist.name).is_some() {
            bail!(
                "a specialist named `{}` exists; remove it first",
                specialist.name
            );
        }
        if self.specialists.len() >= MAX_SPECIALISTS {
            bail!("at most {MAX_SPECIALISTS} specialists");
        }
        self.specialists.push(specialist);
        Ok(())
    }

    /// Remove `name`; whether it was there.
    pub(crate) fn remove(&mut self, name: &str) -> bool {
        let before = self.specialists.len();
        self.specialists
            .retain(|specialist| !specialist.name.eq_ignore_ascii_case(name.trim()));
        self.specialists.len() != before
    }

    /// One line per specialist: name, where, description. No links.
    pub(crate) fn describe(&self) -> String {
        if self.specialists.is_empty() {
            return "No specialists yet: add one with `duet specialist add`.".into();
        }
        self.specialists
            .iter()
            .map(|specialist| {
                format!(
                    "- {}: {} ({}; answers within {} s)",
                    specialist.name,
                    specialist.description,
                    specialist.place(),
                    specialist.timeout.as_secs()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn parse(text: &str) -> anyhow::Result<Self> {
        let file: File = toml::from_str(text)
            .map_err(|error| anyhow!("{}", crate::config::parse_error(text, &error)))?;
        let mut directory = Self::default();
        for (number, entry) in file.specialists.into_iter().enumerate() {
            let specialist = entry
                .check()
                .with_context(|| format!("specialist {} in the file", number + 1))?;
            directory.add(specialist)?;
        }
        Ok(directory)
    }

    fn render(&self) -> anyhow::Result<String> {
        let file = File {
            specialists: self.specialists.iter().map(Specialist::entry).collect(),
        };
        Ok(format!(
            "# Specialists `duet mcp` may consult with ask_specialist; see `duet specialist`.\n{}",
            toml::to_string(&file)?
        ))
    }
}

/// `$XDG_CONFIG_HOME/duet/specialists.toml`, else
/// `~/.config/duet/specialists.toml`.
pub(crate) fn path() -> anyhow::Result<PathBuf> {
    Ok(crate::config::dir()
        .context("no HOME or XDG_CONFIG_HOME to keep specialists in")?
        .join("specialists.toml"))
}

pub(crate) fn load_from(path: &Path) -> anyhow::Result<Directory> {
    match std::fs::read_to_string(path) {
        Ok(text) => Directory::parse(&text).with_context(|| format!("invalid {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Directory::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

/// Write the file whole, readable by its owner only, replacing it at once.
pub(crate) fn save_to(path: &Path, directory: &Directory) -> anyhow::Result<()> {
    let dir = path
        .parent()
        .context("no directory for the specialists file")?;
    std::fs::create_dir_all(dir)?;
    let partial = path.with_extension("toml.partial");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)
        .with_context(|| format!("could not write {}", partial.display()))?;
    file.write_all(directory.render()?.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&partial, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str) -> anyhow::Result<Specialist> {
        Specialist::new(
            name,
            "Rust help",
            Reach::Command(vec!["/usr/bin/claude".into(), "-p".into()]),
            None,
        )
    }

    #[test]
    fn entries_need_a_name_a_description_and_one_way_to_reach() {
        assert!(command("rust").is_ok());
        for bad in ["", "two words", "x".repeat(33).as_str(), "semi;colon"] {
            assert!(command(bad).is_err(), "{bad}");
        }
        let link = |link: &str| {
            Specialist::new(
                "r",
                "d",
                Reach::Link(SecretString::from(link.to_owned())),
                None,
            )
        };
        assert!(link("https://duet.example/j/abc/def").is_ok());
        assert!(link("https://duet.example/nope").is_err());
        let both = Directory::parse(
            "[[specialist]]\nname = \"a\"\ndescription = \"d\"\nlink = \
             \"https://t.example/j/a/b\"\ncommand = [\"x\"]\n",
        );
        assert!(both.is_err());
        let neither = Directory::parse("[[specialist]]\nname = \"a\"\ndescription = \"d\"\n");
        assert!(neither.is_err());
        let typo = Directory::parse(
            "[[specialist]]\nname = \"a\"\ndescription = \"d\"\ncomand = [\"x\"]\n",
        );
        assert!(typo.is_err(), "unknown keys are refused");
        let control = Specialist::new("a", "one\nline", Reach::Command(vec!["x".into()]), None);
        assert!(control.is_err());
    }

    #[test]
    fn timeouts_are_bounded() -> anyhow::Result<()> {
        let with = |secs| Specialist::new("a", "d", Reach::Command(vec!["x".into()]), Some(secs));
        assert_eq!(with(1)?.timeout, Duration::from_secs(MIN_TIMEOUT_SECS));
        assert_eq!(with(99_999)?.timeout, Duration::from_secs(MAX_TIMEOUT_SECS));
        assert_eq!(command("a")?.timeout, DEFAULT_TIMEOUT);
        Ok(())
    }

    #[test]
    fn add_list_remove_round_trip_without_printing_links() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("duet-specialists-{}", std::process::id()));
        let path = dir.join("specialists.toml");
        let mut directory = load_from(&path)?;
        assert!(directory.specialists.is_empty(), "a missing file is empty");
        directory.add(command("rust")?)?;
        assert!(directory.add(command("RUST")?).is_err(), "names are unique");
        let secret = "https://duet.example/j/session/sekrit-token";
        directory.add(Specialist::new(
            "remote",
            "Their reviewer",
            Reach::Link(SecretString::from(secret.to_owned())),
            Some(600),
        )?)?;
        save_to(&path, &directory)?;
        let mode =
            std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path)?.permissions());
        assert_eq!(mode & 0o077, 0, "only its owner reads the file");

        let mut loaded = load_from(&path)?;
        assert_eq!(loaded.specialists.len(), 2);
        let remote = loaded.find("Remote").context("not found")?;
        assert_eq!(remote.timeout, Duration::from_secs(600));
        let listed = loaded.describe();
        assert!(listed.contains("- rust: Rust help (a command on this machine (`claude`)"));
        assert!(
            listed.contains("a shared session on duet.example"),
            "{listed}"
        );
        assert!(!listed.contains("sekrit"), "{listed}");
        assert!(
            !format!("{loaded:?}").contains("sekrit"),
            "Debug redacts links"
        );

        assert!(loaded.remove("rust"));
        assert!(!loaded.remove("rust"));
        save_to(&path, &loaded)?;
        assert_eq!(load_from(&path)?.specialists.len(), 1);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn a_file_that_does_not_parse_never_shows_its_links() -> anyhow::Result<()> {
        let link = "https://duet.example/j/session/sekrit-token";
        let head = "[[specialist]]\nname = \"remote\"\ndescription = \"Their reviewer\"\n";
        let cases = [
            // The parser stops on the line that holds the link.
            (format!("{head}link = {link}\n"), 4),
            (format!("{head}link = [\"{link}\"]\n"), 4),
            (
                format!("{head}link = \"https://duet.example/j/s/other\"\nlink = \"{link}\"\n"),
                5,
            ),
            (
                format!(
                    "specialist = [{{ name = \"r\", description = \"d\", link = \"{link}\", \
                     comand = [\"x\"] }}]\n"
                ),
                1,
            ),
            // The link under a key of another type: the parser's message
            // quotes the string.
            (format!("{head}timeout_secs = \"\"\"\n{link}\"\"\"\n"), 4),
            (format!("{head}command = \"{link}\"\n"), 4),
        ];
        let dir = std::env::temp_dir().join(format!("duet-specialists-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("specialists.toml");
        for (text, line) in cases {
            std::fs::write(&path, &text)?;
            let Err(error) = load_from(&path) else {
                bail!("parsed: {text}");
            };
            for shown in [format!("{error:#}"), format!("{error:?}")] {
                assert!(!shown.contains("sekrit"), "{shown}");
                assert!(shown.contains(&format!("at line {line}, ")), "{shown}");
            }
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// A link that parses as TOML but sits under the wrong key: `name`
    /// (quoted back by its check), or the command's program (whose last
    /// segment `place` shows).
    #[test]
    fn a_link_under_the_wrong_key_is_never_shown() {
        let link = "https://duet.example/j/session/sekrit-token";
        let entry = |name: &str, reach: &str| {
            format!("[[specialist]]\nname = \"{name}\"\ndescription = \"d\"\n{reach}\n")
        };
        let cases = [
            entry(link, "command = [\"x\"]"),
            entry(link, &format!("link = \"{link}\"")),
            entry("r", &format!("command = [\"{link}\"]")),
        ];
        for text in cases {
            let shown = match Directory::parse(&text) {
                Ok(directory) => directory.describe(),
                Err(error) => format!("{error:#} {error:?}"),
            };
            assert!(!shown.contains("sekrit"), "{shown}");
        }
    }
}
