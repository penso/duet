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

    /// An agent's share never opens the code without the person (`on`
    /// means `ask` there), so pi neither offers nor parses `code:on`.
    #[test]
    fn the_usage_offers_only_the_code_options_it_parses() {
        assert!(!SOURCE.contains("code:on"));
        assert!(SOURCE.contains("[code:off|code:ask]"));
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
}
