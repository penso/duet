//! The pi extension `tma install --harness pi` writes: pi has no MCP
//! elicitation, so the extension (`assets/pi/tma.ts`) runs `tma mcp` and is
//! its client, with this binary's path and the relay filled in.

use std::path::PathBuf;

use anyhow::Context;

const SOURCE: &str = include_str!("../assets/pi/tma.ts");

/// What `tma doctor` looks for in an installed extension.
pub(crate) const MARKER: &str = "tma-pi-extension";

const EXE_LINE: &str = "const INSTALLED_EXE: string | undefined = undefined;";
const RELAY_LINE: &str = "const INSTALLED_RELAY: string | undefined = undefined;";

/// pi's agent directory: `PI_CODING_AGENT_DIR`, else `~/.pi/agent`.
pub(crate) fn agent_dir() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("PI_CODING_AGENT_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".pi/agent"))
}

/// Where the extension goes: pi loads every `extensions/*.ts` there.
pub(crate) fn extension_path() -> anyhow::Result<PathBuf> {
    Ok(agent_dir()?.join("extensions/tma.ts"))
}

/// The extension, running `exe` and, when given, sharing through `relay`.
/// Values are written as JSON strings, which are valid TypeScript strings.
pub(crate) fn extension(exe: &str, relay: Option<&str>) -> anyhow::Result<String> {
    let literal = |value: &str| serde_json::to_string(value);
    let mut text = SOURCE.replacen(
        EXE_LINE,
        &format!(
            "const INSTALLED_EXE: string | undefined = {};",
            literal(exe)?
        ),
        1,
    );
    if let Some(relay) = relay {
        text = text.replacen(
            RELAY_LINE,
            &format!(
                "const INSTALLED_RELAY: string | undefined = {};",
                literal(relay)?
            ),
            1,
        );
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_has_each_placeholder_once() {
        for needle in [EXE_LINE, RELAY_LINE, MARKER] {
            assert_eq!(SOURCE.matches(needle).count(), 1, "{needle}");
        }
    }

    #[test]
    fn install_fills_in_the_binary_and_relay_as_string_literals() -> anyhow::Result<()> {
        let text = extension("/opt/my \"tma\"/tma", Some("https://relay.example"))?;
        assert!(
            text.contains(r#"const INSTALLED_EXE: string | undefined = "/opt/my \"tma\"/tma";"#)
        );
        assert!(
            text.contains(
                r#"const INSTALLED_RELAY: string | undefined = "https://relay.example";"#
            )
        );
        let text = extension("/bin/tma", None)?;
        assert!(text.contains(RELAY_LINE), "no relay leaves the placeholder");
        assert!(text.contains(MARKER));
        Ok(())
    }

    /// The extension's `guestPrompt`, run under node on what
    /// `framing::block` makes: pi shows the guest's name and text, never the
    /// frame. Skipped where node is not installed.
    #[test]
    fn the_extension_reads_framed_guest_prompts() -> anyhow::Result<()> {
        let start = SOURCE.find("const GUEST_OPEN").context("no GUEST_OPEN")?;
        let end = SOURCE.find("const MODES").context("no MODES")?;
        let parser = &SOURCE[start..end];
        let framed = crate::framing::block("guest Bob (codex, g2)", "run the tests\n\nthen push");
        let script = format!(
            "{parser}\nconsole.log(JSON.stringify([guestPrompt({framed}), guestPrompt(\"hi\")]));\n",
            framed = serde_json::to_string(&framed)?,
        );
        let dir = std::env::temp_dir().join(format!("tma-pi-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("guest.ts");
        std::fs::write(&path, script)?;
        let output = std::process::Command::new("node").arg(&path).output();
        std::fs::remove_dir_all(&dir)?;
        let Ok(output) = output else {
            eprintln!("node is not installed: skipped");
            return Ok(());
        };
        anyhow::ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            parsed,
            serde_json::json!([
                { "name": "Bob (codex, g2)", "text": "run the tests\n\nthen push" },
                null
            ])
        );
        Ok(())
    }
}
