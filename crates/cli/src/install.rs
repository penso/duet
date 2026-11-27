//! `tma install`: register `tma mcp` in every agent harness found, so any
//! session can share itself.
//!
//! The share tool is never pre-approved: each harness keeps asking the user
//! before an agent shares its session.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Harness {
    Claude,
    Codex,
    Gemini,
    Opencode,
}

const ALL: [Harness; 4] = [
    Harness::Claude,
    Harness::Codex,
    Harness::Gemini,
    Harness::Opencode,
];

impl Harness {
    fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Opencode => "opencode",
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
            Self::Opencode => return None,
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
        let result = match harness.command(&exe, relay) {
            Some(args) => run_command(&args, dry_run),
            None => opencode(&exe, relay, dry_run),
        };
        match result {
            Ok(()) => {
                done += 1;
                println!("ok   {}", harness.program());
            },
            Err(error) => println!("fail {}: {error:#}", harness.program()),
        }
    }
    if done > 0 && !dry_run {
        println!("\nRestart running agents, then ask one: \"share this session\".");
    }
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

fn opencode_config() -> anyhow::Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(base.join("opencode").join("opencode.json"))
}

fn find_in_path(program: &str) -> Option<PathBuf> {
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
    }
}
