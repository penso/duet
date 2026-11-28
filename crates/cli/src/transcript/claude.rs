//! Claude Code's transcript: `<config>/projects/<cwd slug>/<session>.jsonl`,
//! one record per content block.
//!
//! The session is found from `<config>/sessions/<pid>.json`, which Claude
//! Code keeps for each running process (and rewrites on `/clear`), then
//! from `CLAUDE_CODE_SESSION_ID`, then as the newest transcript of the
//! working directory.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Format, content_text, tool_title};
use crate::conversation::{Conversation, Item, Status, ToolStatus};

pub(crate) struct Claude {
    config: PathBuf,
    pid: u32,
    cwd: PathBuf,
    /// Set once a transcript is found: from then on only the process's
    /// own session file may move the share to another transcript.
    located: bool,
}

impl Claude {
    pub(crate) fn new(pid: u32, cwd: PathBuf) -> Option<Self> {
        Some(Self {
            config: config_dir()?,
            pid,
            cwd,
            located: false,
        })
    }

    /// The session id and directory the running process reports.
    fn live_session(&self) -> Option<(String, PathBuf)> {
        let path = self
            .config
            .join("sessions")
            .join(format!("{}.json", self.pid));
        let info: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let id = info["sessionId"].as_str()?.to_owned();
        let cwd = info["cwd"]
            .as_str()
            .map_or_else(|| self.cwd.clone(), PathBuf::from);
        Some((id, cwd))
    }
}

/// `CLAUDE_CONFIG_DIR`, or `~/.claude`.
pub(crate) fn config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".claude")))
}

/// How Claude Code names a project directory: every character other than
/// an ASCII letter or digit becomes `-`.
fn slug(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// A session id must be a plain file name.
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn newest_jsonl(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
}

impl Format for Claude {
    fn locate(&mut self) -> Option<PathBuf> {
        let projects = self.config.join("projects");
        if self.located {
            // Never guess again: another session of this directory may be
            // the newest now.
            let (id, cwd) = self.live_session()?;
            let path = projects.join(slug(&cwd)).join(format!("{id}.jsonl"));
            return (safe_id(&id) && path.is_file()).then_some(path);
        }
        self.located = true;
        let (id, cwd) = self
            .live_session()
            .or_else(|| {
                let id = std::env::var("CLAUDE_CODE_SESSION_ID").ok()?;
                Some((id, self.cwd.clone()))
            })
            .unwrap_or_else(|| (String::new(), self.cwd.clone()));
        let dir = projects.join(slug(&cwd));
        if safe_id(&id) {
            let path = dir.join(format!("{id}.jsonl"));
            if path.is_file() {
                return Some(path);
            }
        }
        newest_jsonl(&dir)
    }

    fn apply(&mut self, record: &Value, conversation: &mut Conversation) {
        if record["isSidechain"].as_bool() == Some(true)
            || record["isMeta"].as_bool() == Some(true)
            || record["isCompactSummary"].as_bool() == Some(true)
        {
            return;
        }
        let message = &record["message"];
        match record["type"].as_str() {
            Some("user") => user(&message["content"], conversation),
            Some("assistant") => assistant(message, conversation),
            _ => {},
        }
    }
}

fn user(content: &Value, conversation: &mut Conversation) {
    if let Value::Array(blocks) = content {
        for block in blocks.iter().filter(|b| b["type"] == "tool_result") {
            if let Some(id) = block["tool_use_id"].as_str() {
                conversation.finish_tool(id, block["is_error"].as_bool() == Some(true));
            }
        }
    }
    let text = content_text(content);
    if text.trim().is_empty() {
        return;
    }
    conversation.status = Some(Status::Working);
    // Channel messages, such as guests' prompts sent through tma, arrive
    // as user turns but are not the person's words.
    if text.trim_start().starts_with("<channel ") {
        conversation.push(Item::Notice(format!("channel message: {}", text.trim())));
    } else {
        conversation.push(Item::Person(text));
    }
}

fn assistant(message: &Value, conversation: &mut Conversation) {
    let Value::Array(blocks) = &message["content"] else {
        return;
    };
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                conversation.push(Item::Agent(
                    block["text"].as_str().unwrap_or_default().into(),
                ));
            },
            Some("tool_use") => conversation.push(Item::Tool {
                id: block["id"].as_str().map(str::to_owned),
                status: ToolStatus::Running,
                title: tool_title(block["name"].as_str().unwrap_or("tool"), &block["input"]),
            }),
            // Thinking stays private.
            _ => {},
        }
    }
    conversation.status = Some(match message["stop_reason"].as_str() {
        Some("end_turn" | "stop_sequence" | "max_tokens") => Status::Idle,
        _ => Status::Working,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::replay;

    const FIXTURE: &str = include_str!("fixtures/claude.jsonl");

    fn reader() -> Claude {
        Claude {
            config: PathBuf::from("/nonexistent"),
            pid: 0,
            cwd: PathBuf::from("/tmp"),
            located: false,
        }
    }

    #[test]
    fn renders_a_claude_code_session() {
        let text = replay(&mut reader(), "Claude Code", FIXTURE).render();
        let expected = "### Person\nrun the tests\n\n\
            ### Claude Code\nI'll run them.\n\n\
            - [done] Bash: cargo test --workspace\n\
            - [failed] Read: /repo/missing.rs\n\
            > channel message: <channel source=\"tma\">hello from a guest</channel>\n\
            ### Claude Code\nAll 12 tests pass.\n\n\
            \n(agent is idle, waiting for a prompt)\n";
        assert_eq!(text, expected);
        assert!(!text.contains("secret plan"));
        assert!(!text.contains("subagent"));
        assert!(!text.contains("caveat"));
    }

    #[test]
    fn slugs_match_claude_code() {
        assert_eq!(
            slug(Path::new("/Users/me/.herdr/worktrees/tma")),
            "-Users-me--herdr-worktrees-tma"
        );
        assert!(safe_id("37a8aed1-72ff-444b-a5a7-e63738f3791b"));
        assert!(!safe_id("../../etc/passwd"));
    }

    #[test]
    fn finds_the_live_session_from_the_process_file() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("tma-claude-{}", std::process::id()));
        let project = root.join("projects").join(slug(Path::new("/work/app")));
        std::fs::create_dir_all(&project)?;
        std::fs::create_dir_all(root.join("sessions"))?;
        std::fs::write(project.join("old.jsonl"), "{}\n")?;
        std::fs::write(project.join("abc-123.jsonl"), "{}\n")?;
        std::fs::write(
            root.join("sessions").join("42.json"),
            r#"{"pid":42,"sessionId":"abc-123","cwd":"/work/app"}"#,
        )?;
        let mut claude = Claude {
            config: root.clone(),
            pid: 42,
            cwd: PathBuf::from("/elsewhere"),
            located: false,
        };
        assert_eq!(claude.locate(), Some(project.join("abc-123.jsonl")));
        // `/clear` moves the process to a new session: followed.
        std::fs::write(project.join("def-456.jsonl"), "{}\n")?;
        std::fs::write(
            root.join("sessions").join("42.json"),
            r#"{"pid":42,"sessionId":"def-456","cwd":"/work/app"}"#,
        )?;
        assert_eq!(claude.locate(), Some(project.join("def-456.jsonl")));
        // Without its session file, the share never guesses another one.
        std::fs::remove_file(root.join("sessions").join("42.json"))?;
        std::fs::write(project.join("newer.jsonl"), "{}\n")?;
        assert_eq!(claude.locate(), None);
        std::fs::remove_dir_all(root)
    }
}
