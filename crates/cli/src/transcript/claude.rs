//! Claude Code's transcript: `<config>/projects/<cwd slug>/<session>.jsonl`,
//! one record per content block.
//!
//! The session is found from `<config>/sessions/<pid>.json`, which Claude
//! Code keeps for each running process (and rewrites on `/clear`), then
//! from `CLAUDE_CODE_SESSION_ID`. Without either, nothing is guessed and
//! the share falls back to the inbox.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Format, content_text, tool_title};
use crate::{
    conversation::{Conversation, Item, Status, ToolStatus},
    usage::{Meter, Spent},
};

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
        // Only a session tied to this process: guessing (say, the newest
        // transcript of the directory) could share another session.
        let (id, cwd) = self.live_session().or_else(|| {
            let id = std::env::var("CLAUDE_CODE_SESSION_ID").ok()?;
            Some((id, self.cwd.clone()))
        })?;
        let path = projects.join(slug(&cwd)).join(format!("{id}.jsonl"));
        (safe_id(&id) && path.is_file()).then_some(path)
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

    fn meter(&mut self, record: &Value, meter: &mut Meter) {
        if record["isMeta"].as_bool() == Some(true)
            || record["isCompactSummary"].as_bool() == Some(true)
        {
            return;
        }
        let message = &record["message"];
        match record["type"].as_str() {
            // A sub-agent's prompts are the turn's own work, not new turns.
            Some("user") if record["isSidechain"].as_bool() != Some(true) => {
                let text = content_text(&message["content"]);
                if !text.trim().is_empty() {
                    meter.prompt(&text);
                }
            },
            // A prompt typed while a turn runs is not a user record: Claude
            // Code queues it and takes it up in the same turn. From there
            // on, the turn is its sender's: the newcomer pays for the rest.
            Some("attachment")
                if record["isSidechain"].as_bool() != Some(true)
                    && record["attachment"]["type"] == "queued_command"
                    && record["attachment"]["commandMode"] == "prompt" =>
            {
                let text = content_text(&record["attachment"]["prompt"]);
                if !text.trim().is_empty() {
                    meter.prompt(&text);
                }
            },
            // Every message of the turn spends, a sub-agent's too. Claude
            // Code writes a record per content block, each with the
            // message's usage so far: charged once per message id.
            Some("assistant") => {
                if let Some(spent) = usage(&message["usage"]) {
                    meter.spend(message["id"].as_str(), spent);
                }
            },
            _ => {},
        }
    }
}

/// What one message spent: every input token, cached or not, and its
/// output. Claude Code's transcript gives no cost.
fn usage(usage: &Value) -> Option<Spent> {
    if !usage.is_object() {
        return None;
    }
    let n = |key: &str| usage[key].as_u64().unwrap_or(0);
    Some(Spent {
        tokens: duet_protocol::usage::Tokens {
            input: n("input_tokens")
                .saturating_add(n("cache_creation_input_tokens"))
                .saturating_add(n("cache_read_input_tokens")),
            output: n("output_tokens"),
        },
        cost_micros: None,
    })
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
    // Channel messages, such as guests' prompts sent through duet, arrive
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
            > channel message: <channel source=\"duet\">hello from a guest</channel>\n\
            ### Claude Code\nAll 12 tests pass.\n\n\
            \n(agent is idle, waiting for a prompt)\n";
        assert_eq!(text, expected);
        assert!(!text.contains("secret plan"));
        assert!(!text.contains("subagent"));
        assert!(!text.contains("caveat"));
    }

    #[test]
    fn charges_the_turn_a_guest_channel_prompt_started() {
        use duet_protocol::{guest::Guest, usage::Cap};

        use crate::usage::{Ledger, Measures, Meter};

        let ledger = Ledger::new(Cap::default());
        ledger.set_measures(Measures::TOKENS);
        let alex = Guest {
            id: "g1".into(),
            name: "Alex".into(),
            client: "codex".into(),
            role: duet_protocol::guest::Role::Guest,
        };
        ledger.delivered(
            Some(&alex),
            &Ledger::framed(&alex, "run the tests"),
            crate::usage::Form::Framed,
        );
        let mut meter = Meter::new(&ledger);
        crate::transcript::replay_meter(
            &mut reader(),
            &mut meter,
            &include_str!("fixtures/claude_guest.jsonl").replace(
                "@GUEST_PROMPT@",
                &Ledger::framed_json(&alex, "run the tests"),
            ),
        );
        // Its message reported per block counts once, at its last usage;
        // the sub-agent's work is the turn's; the person's turns before
        // and after are nobody's.
        let usage = ledger.budget(Some(&alex)).1;
        assert_eq!(
            usage.tokens,
            Some(duet_protocol::usage::Tokens {
                input: 2_205 + 1 + 2_253,
                output: 40 + 1 + 60,
            })
        );
        assert_eq!(usage.cost_micros, None, "Claude Code gives no cost");
    }

    /// Claude Code takes a prompt typed during a turn into that turn, as a
    /// `queued_command` attachment: its sender pays from there on, not the
    /// guest whose turn it was.
    #[test]
    fn a_prompt_queued_mid_turn_is_its_senders() {
        use duet_protocol::{guest::Guest, usage::Cap};

        use crate::usage::{Form, Ledger, Measures, Meter};

        let ledger = Ledger::new(Cap {
            tokens: Some(20_000),
            cost_micros: None,
        });
        ledger.set_measures(Measures::TOKENS);
        let guest = |id: &str, name: &str| Guest {
            id: id.into(),
            name: name.into(),
            client: "codex".into(),
            role: duet_protocol::guest::Role::Guest,
        };
        let (alex, bo) = (guest("g1", "Alex"), guest("g2", "Bo"));
        ledger.delivered(Some(&alex), "run the tests", Form::Typed);
        ledger.delivered(Some(&bo), "rewrite the whole repo", Form::Typed);
        let mut meter = Meter::new(&ledger);
        crate::transcript::replay_meter(
            &mut reader(),
            &mut meter,
            include_str!("fixtures/claude_queued.jsonl"),
        );
        let total = |guest: &Guest| {
            let usage = ledger.budget(Some(guest)).1;
            (usage.tokens.map(|tokens| tokens.total()), usage.waiting)
        };
        // A task notification or a sub-agent's queued message is no new
        // prompt: what follows them is still Alex's turn. The person's own
        // queued words end Bo's part.
        assert_eq!(
            total(&alex),
            (Some(1_010 + 2_020 + 3_030), false),
            "Alex's turn goes on through a task notification and a sub-agent"
        );
        assert_eq!(total(&bo), (Some(55_000), false));
    }

    #[test]
    fn slugs_match_claude_code() {
        assert_eq!(
            slug(Path::new("/Users/me/.herdr/worktrees/duet")),
            "-Users-me--herdr-worktrees-duet"
        );
        assert!(safe_id("37a8aed1-72ff-444b-a5a7-e63738f3791b"));
        assert!(!safe_id("../../etc/passwd"));
    }

    #[test]
    fn finds_the_live_session_from_the_process_file() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("duet-claude-{}", std::process::id()));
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
        // Nor does a new share: the directory's transcripts are not guessed
        // from (any CLAUDE_CODE_SESSION_ID here names no file in it).
        let mut fresh = Claude {
            config: root.clone(),
            pid: 42,
            cwd: PathBuf::from("/work/app"),
            located: false,
        };
        assert_eq!(fresh.locate(), None);
        std::fs::remove_dir_all(root)
    }
}

#[cfg(test)]
mod live {
    use duet_protocol::{guest::Guest, usage::Cap};

    use super::*;
    use crate::usage::{Ledger, Measures, Meter};

    /// Charges the transcript at `DUET_CLAUDE_TRANSCRIPT`, its first prompt
    /// taken as a guest's typed into the terminal.
    #[test]
    #[ignore = "needs a Claude Code transcript on this machine"]
    fn meters_a_live_transcript() -> anyhow::Result<()> {
        let jsonl = std::fs::read_to_string(std::env::var("DUET_CLAUDE_TRANSCRIPT")?)?;
        let first = jsonl
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|record| record["type"] == "user" && record["isMeta"] != true)
            .map(|record| content_text(&record["message"]["content"]))
            .find(|text| !text.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("no prompt"))?;
        let ledger = Ledger::new(Cap::default());
        ledger.set_measures(Measures::TOKENS);
        let guest = Guest {
            id: "g1".into(),
            name: "live".into(),
            client: "test".into(),
            role: duet_protocol::guest::Role::Guest,
        };
        ledger.delivered(Some(&guest), &first, crate::usage::Form::Typed);
        let mut meter = Meter::new(&ledger);
        let mut claude = Claude {
            config: PathBuf::from("/nonexistent"),
            pid: 0,
            cwd: PathBuf::from("/"),
            located: false,
        };
        crate::transcript::replay_meter(&mut claude, &mut meter, &jsonl);
        let usage = ledger.budget(Some(&guest)).1;
        println!("{}", usage.describe());
        assert!(usage.tokens.is_some_and(|tokens| tokens.total() > 0));
        Ok(())
    }
}
