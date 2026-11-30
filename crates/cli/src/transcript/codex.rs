//! Codex's transcript: `<CODEX_HOME>/sessions/YYYY/MM/DD/rollout-*.jsonl`.
//!
//! Codex does not say which rollout a process writes. The session is the
//! rollout the Codex process that started `duet mcp` holds open; when its
//! open files cannot be listed or hold none, the one rollout of this
//! working directory written in the last minutes. Several candidates are
//! never guessed between: the share falls back to the inbox.

use std::{
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use serde_json::Value;

use super::{Format, content_text, tool_title};
use crate::{
    conversation::{Conversation, Item, Status, ToolStatus},
    usage::{Meter, Spent},
};
use duet_protocol::usage::Tokens;

/// Day directories searched, newest first: a resumed session goes on
/// writing to the rollout of the day it started.
const DAYS_SEARCHED: usize = 366;

/// How recently a rollout must have been written to be taken without the
/// process's open files: the `share` call itself was just recorded.
const RECENT: Duration = Duration::from_secs(10 * 60);

/// Bytes of a rollout's first line read to learn its directory.
const MAX_META_BYTES: u64 = 1 << 20;

pub(crate) struct Codex {
    sessions: PathBuf,
    /// The Codex process that started `duet mcp`, whose open rollout is its
    /// session.
    pid: Option<u32>,
    cwd: PathBuf,
    /// The last message pushed, so one reported twice shows once.
    last: Option<Item>,
    /// Set once a rollout is found. Codex does not say which rollout is
    /// its own, so the share never moves to another one, which could be
    /// another session in the same directory.
    located: bool,
    /// The session's tokens so far, from its last `token_count`.
    spent: Option<Tokens>,
    /// The prompt that started this turn, which Codex may report twice.
    prompted: Option<String>,
}

impl Codex {
    pub(crate) fn new(pid: Option<u32>, cwd: PathBuf) -> Option<Self> {
        let home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".codex")))?;
        Some(Self {
            sessions: home.join("sessions"),
            pid,
            cwd,
            last: None,
            located: false,
            spent: None,
            prompted: None,
        })
    }

    fn push(&mut self, item: Item, conversation: &mut Conversation) {
        if self.last.as_ref() == Some(&item) {
            return;
        }
        self.last = Some(item.clone());
        conversation.push(item);
    }
}

/// Subdirectories of `dir`, newest name first (names are zero-padded).
fn children_desc(dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort_by(|a, b| b.cmp(a));
    dirs
}

/// The working directory a rollout's first record names.
fn rollout_cwd(path: &Path) -> Option<PathBuf> {
    let file = std::fs::File::open(path).ok()?;
    let mut line = String::new();
    BufReader::new(file.take(MAX_META_BYTES))
        .read_line(&mut line)
        .ok()?;
    let meta: Value = serde_json::from_str(&line).ok()?;
    (meta["type"] == "session_meta").then_some(())?;
    meta["payload"]["cwd"].as_str().map(PathBuf::from)
}

fn is_rollout(path: &Path) -> bool {
    path.file_name()
        .map(|name| name.to_string_lossy())
        .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
}

/// The one item of `items`, if there is exactly one.
fn only<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

/// The files process `pid` holds open, or `None` when they cannot be
/// listed: `/proc` on Linux, `lsof` elsewhere.
fn open_files(pid: u32) -> Option<Vec<PathBuf>> {
    if cfg!(target_os = "linux") {
        let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
        return Some(
            fds.filter_map(Result::ok)
                .filter_map(|fd| std::fs::read_link(fd.path()).ok())
                .collect(),
        );
    }
    let output = std::process::Command::new("lsof")
        .args(["-w", "-n", "-P", "-a", "-d", "0-65535", "-F", "n", "-p"])
        .arg(pid.to_string())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix('n'))
            .map(PathBuf::from)
            .collect(),
    )
}

impl Codex {
    /// Rollouts of this machine's sessions directory the Codex process
    /// holds open; `None` when its open files cannot be listed.
    fn held(&self) -> Option<Vec<PathBuf>> {
        let sessions = self.sessions.canonicalize().ok()?;
        let open = open_files(self.pid?)?;
        Some(
            open.into_iter()
                .filter(|path| is_rollout(path) && path.starts_with(&sessions))
                .collect(),
        )
    }

    /// The one rollout naming this directory written in the last
    /// [`RECENT`], if exactly one is.
    fn only_recent(&self) -> Option<PathBuf> {
        let now = SystemTime::now();
        let days = children_desc(&self.sessions)
            .iter()
            .flat_map(|year| children_desc(year))
            .flat_map(|month| children_desc(&month))
            .take(DAYS_SEARCHED)
            .collect::<Vec<_>>();
        only(
            days.iter()
                .flat_map(|day| std::fs::read_dir(day).into_iter().flatten())
                .filter_map(Result::ok)
                .filter(|entry| is_rollout(&entry.path()))
                .filter(|entry| {
                    entry
                        .metadata()
                        .and_then(|meta| meta.modified())
                        .is_ok_and(|modified| {
                            now.duration_since(modified)
                                .map_or(true, |age| age <= RECENT)
                        })
                })
                .map(|entry| entry.path())
                .filter(|path| rollout_cwd(path).is_some_and(|cwd| cwd == self.cwd)),
        )
    }
}

impl Format for Codex {
    fn locate(&mut self) -> Option<PathBuf> {
        if self.located {
            return None;
        }
        let found = match self.held().as_deref() {
            Some([one]) => Some(one.clone()),
            // Several threads of one process: only one may name this
            // directory.
            Some(several @ [_, _, ..]) => only(
                several
                    .iter()
                    .filter(|path| rollout_cwd(path).is_some_and(|cwd| cwd == self.cwd)),
            )
            .cloned(),
            Some([]) | None => self.only_recent(),
        };
        self.located = found.is_some();
        found
    }

    fn apply(&mut self, record: &Value, conversation: &mut Conversation) {
        if record["type"] != "event_msg" {
            return;
        }
        let payload = &record["payload"];
        match payload["type"].as_str() {
            Some("task_started") => conversation.status = Some(Status::Working),
            Some("task_complete" | "turn_aborted") => conversation.status = Some(Status::Idle),
            // Older Codex versions.
            Some("user_message") => {
                let text = payload["message"].as_str().unwrap_or_default().to_owned();
                self.push(Item::Person(text), conversation);
            },
            Some("agent_message") => {
                let text = payload["message"].as_str().unwrap_or_default().to_owned();
                self.push(Item::Agent(text), conversation);
            },
            Some("exec_command_end") => {
                let failed = payload["exit_code"].as_i64().is_some_and(|code| code != 0);
                let item = command(&payload["command"], failed);
                self.push(item, conversation);
            },
            Some("item_completed") => self.item(&payload["item"], conversation),
            _ => {},
        }
    }

    fn meter(&mut self, record: &Value, meter: &mut Meter) {
        if record["type"] != "event_msg" {
            return;
        }
        let payload = &record["payload"];
        let prompt = match payload["type"].as_str() {
            Some("user_message") => payload["message"].as_str().map(str::to_owned),
            Some("item_completed") if payload["item"]["type"] == "UserMessage" => {
                Some(content_text(&payload["item"]["content"]))
            },
            Some("token_count") => {
                self.prompted = None;
                if let Some(spent) = self.token_count(&payload["info"]["total_token_usage"]) {
                    meter.spend(None, spent);
                }
                None
            },
            _ => None,
        };
        // Newer Codex reports a prompt both as an event and as an item.
        if let Some(text) = prompt.filter(|text| self.prompted.as_ref() != Some(text)) {
            meter.prompt(&text);
            self.prompted = Some(text);
        }
    }
}

impl Codex {
    /// What the session spent since the last count: Codex reports its
    /// running total (input with cached input, output with reasoning).
    fn token_count(&mut self, total: &Value) -> Option<Spent> {
        let now = Tokens {
            input: total["input_tokens"].as_u64()?,
            output: total["output_tokens"].as_u64()?,
        };
        let before = self.spent.replace(now).unwrap_or_default();
        // A smaller total is a new count, not a refund.
        let before = if now.total() < before.total() {
            Tokens::default()
        } else {
            before
        };
        Some(Spent {
            tokens: Tokens {
                input: now.input.saturating_sub(before.input),
                output: now.output.saturating_sub(before.output),
            },
            cost_micros: None,
        })
    }

    fn item(&mut self, item: &Value, conversation: &mut Conversation) {
        let pushed = match item["type"].as_str() {
            Some("UserMessage") => Item::Person(content_text(&item["content"])),
            Some("AgentMessage") => Item::Agent(content_text(&item["content"])),
            Some("CommandExecution") => {
                let failed = item["status"] == "failed"
                    || item["exit_code"].as_i64().is_some_and(|code| code != 0);
                command(&item["command"], failed)
            },
            // Reasoning stays private; other items are skipped.
            _ => return,
        };
        self.push(pushed, conversation);
    }
}

/// A finished shell command, shown without the `zsh -lc` wrapper.
fn command(argv: &Value, failed: bool) -> Item {
    let command = match argv.as_array().map(Vec::as_slice) {
        Some([shell, flag, script])
            if flag.as_str().is_some_and(|f| f.starts_with('-'))
                && shell.as_str().is_some_and(|s| s.ends_with("sh")) =>
        {
            script.clone()
        },
        _ => argv.clone(),
    };
    Item::Tool {
        id: None,
        status: if failed {
            ToolStatus::Failed
        } else {
            ToolStatus::Done
        },
        title: tool_title("shell", &serde_json::json!({ "command": command })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::replay;

    const FIXTURE: &str = include_str!("fixtures/codex.jsonl");

    #[test]
    fn renders_a_codex_session() {
        let mut codex = Codex {
            sessions: PathBuf::from("/nonexistent"),
            pid: None,
            cwd: PathBuf::from("/repo"),
            last: None,
            located: false,
            spent: None,
            prompted: None,
        };
        let text = replay(&mut codex, "Codex", FIXTURE).render();
        let expected = "### Person\nfix the flaky test\n\n\
            ### Codex\nLooking at the test first.\n\n\
            - [done] shell: cargo test -p app flaky\n\
            - [failed] shell: false\n\
            ### Codex\nFixed: the test waited on a timer.\n\n\
            ### Person\nthanks\n\n\
            \n(agent is idle, waiting for a prompt)\n";
        assert_eq!(text, expected);
        assert!(!text.contains("private reasoning"));
        assert!(!text.contains("AGENTS.md"));
    }

    #[test]
    fn charges_token_counts_to_the_turn_a_guest_started() {
        use duet_protocol::{guest::Guest, usage::Cap};

        use crate::usage::{Ledger, Measures, Meter};

        let ledger = Ledger::new(Cap::default());
        ledger.set_measures(Measures::TOKENS);
        let bo = Guest {
            id: "g2".into(),
            name: "Bo".into(),
            client: "claude-code".into(),
            role: duet_protocol::guest::Role::Guest,
        };
        // Typed into the pane Codex runs in, as written.
        ledger.delivered(
            Some(&bo),
            "add a test for parse()",
            crate::usage::Form::Typed,
        );
        let mut codex = Codex {
            sessions: PathBuf::from("/nonexistent"),
            pid: None,
            cwd: PathBuf::from("/repo"),
            last: None,
            located: false,
            spent: None,
            prompted: None,
        };
        let mut meter = Meter::new(&ledger);
        crate::transcript::replay_meter(
            &mut codex,
            &mut meter,
            include_str!("fixtures/codex_guest.jsonl"),
        );
        // The running totals' growth during Bo's turn, reported twice as
        // event and item, and a repeated count adds nothing.
        assert_eq!(
            ledger.budget(Some(&bo)).1.tokens,
            Some(Tokens {
                input: 4_500,
                output: 250
            })
        );
    }

    /// A sessions directory of its own, and a reader of `/repo` sessions
    /// in it for Codex process `pid`.
    fn sessions(name: &str, pid: Option<u32>) -> std::io::Result<(PathBuf, Codex)> {
        let root = std::env::temp_dir().join(format!("duet-codex-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        let root = root.canonicalize()?;
        let codex = Codex {
            sessions: root.clone(),
            pid,
            cwd: PathBuf::from("/repo"),
            last: None,
            located: false,
            spent: None,
            prompted: None,
        };
        Ok((root, codex))
    }

    /// A rollout of `cwd` in `day`, last written `age` ago.
    fn rollout(day: &Path, name: &str, cwd: &str, age: Duration) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(day)?;
        let path = day.join(name);
        let meta = format!(r#"{{"type":"session_meta","payload":{{"id":"x","cwd":"{cwd}"}}}}"#);
        std::fs::write(&path, meta + "\n")?;
        std::fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(SystemTime::now() - age)?;
        Ok(path)
    }

    #[test]
    fn finds_the_one_recent_rollout_of_this_directory() -> std::io::Result<()> {
        let (root, mut codex) = sessions("recent", None)?;
        let day = root.join("2026/11/27");
        // A resumed session writes to the day it started, months ago.
        let now = Duration::ZERO;
        let caller = rollout(&root.join("2026/02/01"), "rollout-a.jsonl", "/repo", now)?;
        rollout(&day, "rollout-b.jsonl", "/other", now)?;
        let hour = Duration::from_secs(3_600);
        rollout(&day, "rollout-old.jsonl", "/repo", hour)?;
        rollout(&day, "notes.txt", "/repo", now)?;
        assert_eq!(codex.locate(), Some(caller));
        rollout(&day, "rollout-c.jsonl", "/repo", now)?;
        assert_eq!(codex.locate(), None, "a found rollout is kept");
        std::fs::remove_dir_all(root)
    }

    /// Two sessions of one directory written lately: neither is guessed,
    /// so another session is never shared in place of the caller's.
    #[test]
    fn two_recent_sessions_of_a_directory_are_not_guessed_between() -> std::io::Result<()> {
        let (root, mut codex) = sessions("two", None)?;
        let day = root.join("2026/11/27");
        rollout(
            &day,
            "rollout-caller.jsonl",
            "/repo",
            Duration::from_secs(60),
        )?;
        rollout(&day, "rollout-other.jsonl", "/repo", Duration::ZERO)?;
        assert_eq!(codex.locate(), None);
        std::fs::remove_dir_all(root)
    }

    /// The rollout the Codex process holds open is its session, whatever
    /// other session of the directory was written since.
    #[test]
    fn the_rollout_the_process_holds_open_is_its_session() -> std::io::Result<()> {
        let (root, mut codex) = sessions("held", Some(std::process::id()))?;
        let day = root.join("2026/11/27");
        let caller = rollout(
            &day,
            "rollout-caller.jsonl",
            "/repo",
            Duration::from_secs(60),
        )?;
        rollout(&day, "rollout-other.jsonl", "/repo", Duration::ZERO)?;
        let held = std::fs::File::open(&caller)?;
        let found = codex.locate();
        drop(held);
        assert_eq!(found, Some(caller));
        std::fs::remove_dir_all(root)
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::transcript::replay;

    /// Renders the one Codex rollout of `DUET_CODEX_DIR` on this machine
    /// written in the last minutes.
    #[test]
    #[ignore = "needs Codex sessions on this machine"]
    fn renders_a_live_rollout() -> anyhow::Result<()> {
        let dir = std::env::var("DUET_CODEX_DIR")?;
        let mut codex =
            Codex::new(None, PathBuf::from(dir)).ok_or_else(|| anyhow::anyhow!("no home"))?;
        let path = codex
            .locate()
            .ok_or_else(|| anyhow::anyhow!("no rollout"))?;
        let text = replay(&mut codex, "Codex", &std::fs::read_to_string(path)?).render();
        println!("{text}");
        assert!(text.contains("### "));
        Ok(())
    }

    /// Charges the newest rollout of `DUET_CODEX_DIR`, its first prompt
    /// taken as a guest's typed into the pane.
    #[test]
    #[ignore = "needs Codex sessions on this machine"]
    fn meters_a_live_rollout() -> anyhow::Result<()> {
        use duet_protocol::{guest::Guest, usage::Cap};

        use crate::usage::{Ledger, Measures, Meter};

        let dir = std::env::var("DUET_CODEX_DIR")?;
        let mut codex =
            Codex::new(None, PathBuf::from(dir)).ok_or_else(|| anyhow::anyhow!("no home"))?;
        let path = codex
            .locate()
            .ok_or_else(|| anyhow::anyhow!("no rollout"))?;
        let jsonl = std::fs::read_to_string(path)?;
        let first = jsonl
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|record| {
                let payload = &record["payload"];
                match payload["type"].as_str() {
                    Some("user_message") => payload["message"].as_str().map(str::to_owned),
                    Some("item_completed") if payload["item"]["type"] == "UserMessage" => {
                        Some(content_text(&payload["item"]["content"]))
                    },
                    _ => None,
                }
            })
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
        crate::transcript::replay_meter(&mut codex, &mut meter, &jsonl);
        let usage = ledger.budget(Some(&guest)).1;
        println!("{}", usage.describe());
        assert!(usage.tokens.is_some_and(|tokens| tokens.total() > 0));
        Ok(())
    }
}
