//! `tma install`: register `tma mcp` in every agent harness found, so any
//! session can share itself. pi has no MCP elicitation, so it gets an
//! extension that runs `tma mcp` itself (`pi`).
//!
//! The share tool is never pre-approved: each harness keeps asking the user
//! before an agent shares its session.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::{catalog, pi};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Harness {
    Claude,
    Codex,
    Gemini,
    Opencode,
    Pi,
}

pub(crate) const ALL: [Harness; 5] = [
    Harness::Claude,
    Harness::Codex,
    Harness::Gemini,
    Harness::Opencode,
    Harness::Pi,
];

impl Harness {
    pub(crate) fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Opencode => "opencode",
            Self::Pi => "pi",
        }
    }

    /// The registration command, for harnesses that have one.
    fn command(self, exe: &str, relay: Option<&str>) -> Option<Vec<String>> {
        let env: Vec<String> = relay
            .map(|relay| format!("TMA_RELAY={relay}"))
            .into_iter()
            .collect();
        let s = |v: &[&str]| v.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let mut args = match self {
            Self::Claude => s(&["claude", "mcp", "add", "--scope", "user"]),
            Self::Codex => s(&["codex", "mcp", "add"]),
            Self::Gemini => s(&["gemini", "mcp", "add", "--scope", "user"]),
            Self::Opencode | Self::Pi => return None,
        };
        // Env options go after the name and before `--`: Claude's and
        // Gemini's `-e` take several values and would swallow the name.
        args.push("tma".into());
        for pair in &env {
            args.push(if self == Self::Codex { "--env" } else { "-e" }.into());
            args.push(pair.clone());
        }
        args.extend(["--".into(), exe.to_owned(), "mcp".into()]);
        Some(args)
    }
}

pub(crate) fn run(only: &[Harness], relay: Option<&str>, dry_run: bool) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let chosen: Vec<Harness> = if only.is_empty() {
        ALL.to_vec()
    } else {
        only.to_vec()
    };
    let mut done = 0;
    for harness in chosen {
        if find_in_path(harness.program()).is_none() {
            println!("skip {}: not installed", harness.program());
            continue;
        }
        let result = match (harness, harness.command(&exe, relay)) {
            (_, Some(args)) => {
                run_command(&args, dry_run).and_then(|()| write_slash_command(harness, dry_run))
            },
            // The extension registers `/tma` itself.
            (Harness::Pi, None) => pi_extension(&exe, relay, dry_run),
            (_, None) => {
                opencode(&exe, relay, dry_run).and_then(|()| write_slash_command(harness, dry_run))
            },
        };
        match result {
            Ok(()) => {
                done += 1;
                println!("ok   {}", harness.program());
                if let Some(note) = launch_note(harness) {
                    println!("{note}");
                }
            },
            Err(error) => println!("fail {}: {error:#}", harness.program()),
        }
    }
    if done > 0 && !dry_run {
        println!(
            "\nRestart running agents, then type `/tma share` (in Codex, `/prompts:tma share`) \
             or just ask: \"share this session\". In a running pi, `/reload` loads the extension."
        );
    }
    Ok(())
}

/// What a harness needs at launch that install cannot set for it.
fn launch_note(harness: Harness) -> Option<&'static str> {
    match harness {
        Harness::Claude => Some(CLAUDE_CHANNEL_NOTE),
        Harness::Codex | Harness::Gemini | Harness::Opencode | Harness::Pi => None,
    }
}

const CLAUDE_CHANNEL_NOTE: &str = "  \
note: guest prompts you approve reach Claude Code directly only through tma's channel, a
  research preview (Claude Code 2.1.80 or later). It is a launch flag, not a setting
  install can make, so start Claude Code with it when you want that:
    claude --dangerously-load-development-channels server:tma
  Claude Code asks you to confirm it at startup. Without it, approved prompts wait in
  tma's inbox until your agent reads them (`/tma inbox`). Either way you approve every
  guest prompt first, in Claude Code's own dialog.";

/// Where a harness keeps the user's slash commands, and the file for `/tma`.
pub(crate) fn slash_command(harness: Harness) -> anyhow::Result<(PathBuf, String)> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let env_dir = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let markdown = |hint: bool| {
        let hint = if hint {
            "argument-hint: share [read-only|ask|auto|bypass] [minutes] | status | stop | inbox | guests | kick <name> | lock | audit\n"
        } else {
            ""
        };
        format!(
            "---\ndescription: {}\n{hint}---\n\n{}",
            catalog::COMMAND_DESCRIPTION,
            catalog::command_body("$ARGUMENTS")
        )
    };
    Ok(match harness {
        Harness::Claude => (
            env_dir("CLAUDE_CONFIG_DIR")
                .unwrap_or_else(|| home.join(".claude"))
                .join("commands/tma.md"),
            markdown(true),
        ),
        Harness::Codex => (
            env_dir("CODEX_HOME")
                .unwrap_or_else(|| home.join(".codex"))
                .join("prompts/tma.md"),
            markdown(true),
        ),
        Harness::Opencode => (
            opencode_config()?.with_file_name("command").join("tma.md"),
            markdown(false),
        ),
        // The extension is the command; this is the file `tma doctor` checks.
        Harness::Pi => (pi::extension_path()?, String::new()),
        Harness::Gemini => (
            home.join(".gemini/commands/tma.toml"),
            format!(
                "description = \"{}\"\nprompt = \"\"\"\n{}\"\"\"\n",
                catalog::COMMAND_DESCRIPTION,
                catalog::command_body("{{args}}")
            ),
        ),
    })
}

fn write_slash_command(harness: Harness, dry_run: bool) -> anyhow::Result<()> {
    let (path, content) = slash_command(harness)?;
    println!("  write {}", path.display());
    if dry_run {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, content)?;
    Ok(())
}

fn pi_extension(exe: &str, relay: Option<&str>, dry_run: bool) -> anyhow::Result<()> {
    let path = pi::extension_path()?;
    println!("  write {}", path.display());
    if dry_run {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, pi::extension(exe, relay)?)?;
    Ok(())
}

fn run_command(args: &[String], dry_run: bool) -> anyhow::Result<()> {
    println!("  $ {}", args.join(" "));
    if dry_run {
        return Ok(());
    }
    let Some((program, rest)) = args.split_first() else {
        bail!("empty command");
    };
    let status = std::process::Command::new(program).args(rest).status()?;
    if !status.success() {
        bail!("exited with {status}");
    }
    Ok(())
}

/// opencode has no `mcp add`; merge an entry into its global config.
fn opencode(exe: &str, relay: Option<&str>, dry_run: bool) -> anyhow::Result<()> {
    let path = opencode_config()?;
    let mut entry = json!({ "type": "local", "command": [exe, "mcp"], "enabled": true });
    if let Some(relay) = relay {
        entry["environment"] = json!({ "TMA_RELAY": relay });
    }
    let mut config: Value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| {
            format!(
                "{} is not plain JSON; add this under \"mcp\" yourself: \"tma\": {entry}",
                path.display()
            )
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            json!({ "$schema": "https://opencode.ai/config.json" })
        },
        Err(error) => return Err(error.into()),
    };
    let Some(root) = config.as_object_mut() else {
        bail!("{} is not a JSON object", path.display());
    };
    let mcp = root.entry("mcp").or_insert_with(|| json!({}));
    let Some(mcp) = mcp.as_object_mut() else {
        bail!("\"mcp\" in {} is not an object", path.display());
    };
    mcp.insert("tma".into(), entry);
    println!("  write {}", path.display());
    if dry_run {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&config)? + "\n")?;
    Ok(())
}

pub(crate) fn opencode_config() -> anyhow::Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(base.join("opencode").join("opencode.json"))
}

pub(crate) fn find_in_path(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_commands_use_each_harness_placeholder() -> anyhow::Result<()> {
        let (claude, text) = slash_command(Harness::Claude)?;
        assert!(claude.ends_with("commands/tma.md"));
        assert!(text.starts_with("---\ndescription: "));
        assert!(text.contains("`/tma $ARGUMENTS`, with"));
        let (gemini, text) = slash_command(Harness::Gemini)?;
        assert!(gemini.ends_with(".gemini/commands/tma.toml"));
        assert!(text.contains("`/tma {{args}}`, with"));
        assert!(text.contains("prompt = \"\"\"\n"));
        let (opencode, _) = slash_command(Harness::Opencode)?;
        assert!(
            opencode.ends_with("opencode/command/tma.md"),
            "{}",
            opencode.display()
        );
        Ok(())
    }

    #[test]
    fn commands_register_a_stdio_server() {
        let claude = Harness::Claude
            .command("/bin/tma", None)
            .unwrap_or_default();
        assert_eq!(
            claude.join(" "),
            "claude mcp add --scope user tma -- /bin/tma mcp"
        );
        let codex = Harness::Codex
            .command("/bin/tma", Some("https://r"))
            .unwrap_or_default();
        assert_eq!(
            codex.join(" "),
            "codex mcp add tma --env TMA_RELAY=https://r -- /bin/tma mcp"
        );
        let gemini = Harness::Gemini
            .command("/bin/tma", None)
            .unwrap_or_default();
        assert_eq!(
            gemini.join(" "),
            "gemini mcp add --scope user tma -- /bin/tma mcp"
        );
        assert!(Harness::Opencode.command("/bin/tma", None).is_none());
        assert!(Harness::Pi.command("/bin/tma", None).is_none());
    }

    #[test]
    fn pi_gets_an_extension_in_its_agent_dir() -> anyhow::Result<()> {
        let (path, _) = slash_command(Harness::Pi)?;
        assert!(path.ends_with("extensions/tma.ts"), "{}", path.display());
        assert_eq!(path, pi::extension_path()?);
        Ok(())
    }

    #[test]
    fn only_claude_is_told_about_its_channel_flag() {
        let note = launch_note(Harness::Claude).unwrap_or_default();
        let flag = format!(
            "claude --dangerously-load-development-channels server:{}",
            crate::channel::SERVER_NAME
        );
        assert!(note.contains(&flag), "{note}");
        assert!(note.contains("/tma inbox"));
        let registered = Harness::Claude
            .command("/bin/tma", None)
            .unwrap_or_default();
        assert!(registered.contains(&crate::channel::SERVER_NAME.to_owned()));
        for other in [
            Harness::Codex,
            Harness::Gemini,
            Harness::Opencode,
            Harness::Pi,
        ] {
            assert!(launch_note(other).is_none());
        }
    }
}
