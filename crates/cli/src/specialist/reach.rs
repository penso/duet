//! Reaching a specialist with its briefing and waiting for its answer:
//! a command started on this machine, or a long-lived shared session
//! joined as a guest. Either way the answer can also arrive as a
//! `send_message` on the read-only share made for it (`notes`).

use std::{
    path::Path,
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Context as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::mpsc,
};

use crate::join::{Target, channel::Channel};

/// Most of a command's output kept as its answer.
pub(crate) const MAX_OUTPUT: usize = 32 * 1024;

/// The only variables a specialist started here gets from the host's
/// environment, besides its own `DUET_SPECIALIST_*`: what a program needs
/// to run as the person, and the credentials of the model providers an
/// agent CLI uses. Everything else, such as the host's terminal and chat
/// sockets and their tokens (`TMUX`, `HERDR_*`, `ZELLIJ*`, `SHEPRD_*`,
/// `CLAUDE_CODE_MESSAGING_*`), stays behind.
const PASSED: [&str; 28] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TERM",
    "TMPDIR",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CODEX_HOME",
    "GEMINI_API_KEY",
];

/// Prefixes of passed variables: locale, base directories, and provider
/// credentials and settings.
const PASSED_PREFIXES: [&str; 7] = [
    "LC_",
    "XDG_",
    "ANTHROPIC_",
    "OPENAI_",
    "AWS_",
    "CLOUD_ML_",
    "GOOGLE_",
];

fn passed(name: &str) -> bool {
    PASSED.contains(&name)
        || PASSED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// A private directory, removed when dropped: after the answer, and when
/// the ask is cancelled mid-way.
struct PrivateDir(std::path::PathBuf);

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A command's process group, killed when dropped, so what it started
/// does not outlive the ask: not at the answer, the timeout, or a cancel.
/// While the command still runs, its descendants are killed too, even
/// ones that left the group (`setsid`, as Claude Code's tool commands
/// do). One that detached and whose parent already exited belongs to
/// init by then, out of reach.
struct Group {
    leader: Option<rustix::process::Pid>,
    /// The command exited and was reaped: its pid may name another
    /// process now, so only its group is signalled.
    exited: AtomicBool,
}

impl Group {
    fn kill(&self) {
        use rustix::process::{Pid, Signal, kill_process, kill_process_group};
        let Some(leader) = self.leader else { return };
        let tree = if self.exited.load(Ordering::Relaxed) {
            Vec::new()
        } else {
            descendants(leader.as_raw_nonzero().get())
        };
        let _ = kill_process_group(leader, Signal::KILL);
        for pid in tree.into_iter().filter_map(Pid::from_raw) {
            let _ = kill_process(pid, Signal::KILL);
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Every process below `root`, from `ps` (POSIX, on Linux and macOS
/// alike); none when `ps` cannot run.
fn descendants(root: i32) -> Vec<i32> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let pairs: Vec<(i32, i32)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse);
            Some((fields.next()?.ok()?, fields.next()?.ok()?))
        })
        .collect();
    let mut found = vec![root];
    let mut next = 0;
    while let Some(&parent) = found.get(next) {
        found.extend(
            pairs
                .iter()
                .filter(|&&(pid, ppid)| ppid == parent && pid != root && !found.contains(&pid))
                .map(|&(pid, _)| pid)
                .collect::<Vec<_>>(),
        );
        next += 1;
    }
    found.remove(0);
    found
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    Answered { text: String, cut: bool },
    TimedOut,
    Failed(String),
}

/// Start `command` in a new private directory, give it `briefing` on
/// stdin, and take its output (or a note on the share) as the answer.
/// `{mcp_config}` in its arguments becomes an MCP config file that reaches
/// the share through `duet join --mcp`. The link itself is never put in a
/// command line, where other users of this machine could read it: it is in
/// `DUET_SPECIALIST_LINK`, and in the config's `env`.
pub(crate) async fn command(
    command: &[String],
    briefing: &str,
    link: &str,
    notes: mpsc::Receiver<String>,
    timeout: Duration,
) -> Ended {
    let dir = match crate::approve::private_dir() {
        Ok(dir) => PrivateDir(dir),
        Err(error) => return Ended::Failed(format!("{error:#}")),
    };
    run_command(command, briefing, link, &dir.0, notes, timeout).await
}

async fn run_command(
    command: &[String],
    briefing: &str,
    link: &str,
    dir: &Path,
    mut notes: mpsc::Receiver<String>,
    timeout: Duration,
) -> Ended {
    let config = dir.join("mcp.json");
    if let Err(error) = write_mcp_config(&config, link) {
        return Ended::Failed(format!("{error:#}"));
    }
    let config_path = config.to_string_lossy();
    let args: Vec<String> = command
        .iter()
        .map(|arg| arg.replace("{mcp_config}", &config_path))
        .collect();
    let Some((program, rest)) = args.split_first() else {
        return Ended::Failed("the specialist has no command".into());
    };
    let mut child = tokio::process::Command::new(program);
    child
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| name.to_str().is_some_and(passed)))
        .args(rest)
        .current_dir(dir)
        .env("DUET_SPECIALIST_LINK", link)
        .env("DUET_SPECIALIST_MCP_CONFIG", config.as_os_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Its own process group, so all of it can be ended at once.
        .process_group(0)
        .kill_on_drop(true);
    let mut child = match child.spawn() {
        Ok(child) => child,
        Err(error) => return Ended::Failed(format!("could not start `{program}`: {error}")),
    };
    // Declared after `child`, so dropped before it: the tree is found
    // while the command still holds it.
    let group = Group {
        leader: child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw),
        exited: AtomicBool::new(false),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let briefing = briefing.to_owned();
        tokio::spawn(async move {
            let _ = stdin.write_all(briefing.as_bytes()).await;
        });
    }
    let Some(mut stdout) = child.stdout.take() else {
        return Ended::Failed("no output from the specialist".into());
    };
    // Dropping `group` and `child` (the end of the ask, however it
    // ends) kills it and everything it started.
    let finished = async {
        let reading = read_bounded(&mut stdout);
        tokio::pin!(reading);
        tokio::select! {
            (output, cut) = &mut reading => {
                let status = child.wait().await;
                group.exited.store(true, Ordering::Relaxed);
                (output, cut, status)
            },
            status = child.wait() => {
                group.exited.store(true, Ordering::Relaxed);
                // Its answer is complete once it exits: whatever it left
                // behind holding the pipe is ended, so reading ends too.
                group.kill();
                let (output, cut) = reading.await;
                (output, cut, status)
            },
        }
    };
    tokio::select! {
        (output, cut, status) = finished => {
            let text = String::from_utf8_lossy(&output).trim().to_owned();
            match status {
                Ok(status) if status.success() && !text.is_empty() => Ended::Answered { text, cut },
                Ok(status) if text.is_empty() => {
                    Ended::Failed(format!("the specialist ended without an answer ({status})"))
                },
                Ok(status) => Ended::Failed(format!("the specialist failed ({status})")),
                Err(error) => Ended::Failed(format!("the specialist failed: {error}")),
            }
        },
        Some(text) = notes.recv() => Ended::Answered { text, cut: false },
        () = tokio::time::sleep(timeout) => Ended::TimedOut,
    }
}

/// Up to [`MAX_OUTPUT`] bytes, reading the rest to its end so the
/// command never blocks on a full pipe; whether anything was cut.
async fn read_bounded(pipe: &mut (impl tokio::io::AsyncRead + Unpin)) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut cut = false;
    let mut buffer = [0_u8; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => return (kept, cut),
            Ok(read) => {
                let room = MAX_OUTPUT.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..read.min(room)]);
                cut |= read > room;
            },
        }
    }
}

/// `{"mcpServers": {"duet": …}}`: the share's guest tools through this
/// binary's `duet join --mcp`, the link in its environment
/// (`DUET_JOIN_LINK`), readable by its owner only.
fn write_mcp_config(path: &Path, link: &str) -> anyhow::Result<()> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    let exe = std::env::current_exe().context("cannot find the duet binary")?;
    let config = json!({
        "mcpServers": {
            "duet": {
                "type": "stdio",
                "command": exe.to_string_lossy(),
                "args": ["join", "--mcp"],
                "env": { "DUET_JOIN_LINK": link },
            },
        },
    });
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(config.to_string().as_bytes())?;
    Ok(())
}

/// Join the specialist's shared session as a guest, send `invitation` as
/// a prompt (its own supervisor decides whether it reaches the agent), and
/// wait for the answer as a note on a share made for it.
pub(crate) async fn link(
    link: &SecretString,
    invitation: &str,
    mut notes: mpsc::Receiver<String>,
    timeout: Duration,
) -> Ended {
    let asked = async {
        let target = Target::parse(link.expose_secret())?;
        let mut channel = Channel::open(target).await?;
        let sent = prompt(&mut channel, invitation).await;
        Ok::<_, anyhow::Error>((channel, sent))
    };
    let started = tokio::time::Instant::now();
    let (channel, sent) = match tokio::time::timeout(timeout, asked).await {
        Err(_) => return Ended::TimedOut,
        Ok(Err(error)) => {
            return Ended::Failed(format!("could not reach the specialist: {error:#}"));
        },
        Ok(Ok(asked)) => asked,
    };
    let ended = match sent {
        Err(why) => Ended::Failed(why),
        Ok(()) => {
            let left = timeout.saturating_sub(started.elapsed());
            match tokio::time::timeout(left, notes.recv()).await {
                Ok(Some(text)) => Ended::Answered { text, cut: false },
                Ok(None) => Ended::Failed("the share for the specialist ended".into()),
                Err(_) => Ended::TimedOut,
            }
        },
    };
    channel.leave().await;
    ended
}

async fn prompt(channel: &mut Channel, text: &str) -> Result<(), String> {
    let call = async {
        channel
            .call(
                1,
                "initialize",
                json!({
                    "protocolVersion": duet_relay::PROTOCOL_VERSION,
                    "capabilities": {},
                    // Short: the specialist's supervisor reads it with every question.
                    "clientInfo": { "name": "duet", "version": env!("CARGO_PKG_VERSION") },
                }),
            )
            .await?;
        channel.notify("notifications/initialized").await?;
        channel
            .call(
                2,
                "tools/call",
                json!({ "name": "send_prompt", "arguments": { "text": text } }),
            )
            .await
    };
    let result: Value = call
        .await
        .map_err(|error| format!("could not reach the specialist: {error:#}"))?;
    if result["isError"] == true {
        let said = result["content"][0]["text"].as_str().unwrap_or("refused");
        return Err(format!(
            "the specialist's session did not take the question: {}",
            crate::host::printable(&duet_protocol::injection::defuse(said), 200)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    #[tokio::test]
    async fn a_command_answers_with_its_output() {
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh(
                "read -r line; echo \"got: $line\"; echo \"link: $DUET_SPECIALIST_LINK {link}\"; \
                 test -f \"$DUET_SPECIALIST_MCP_CONFIG\" && echo config; pwd",
            ),
            "why?\n",
            "https://r/j/a/b",
            first_note,
            Duration::from_secs(10),
        )
        .await;
        let Ended::Answered { text, cut } = ended else {
            panic!("{ended:?}");
        };
        assert!(!cut);
        assert!(
            text.starts_with("got: why?\nlink: https://r/j/a/b"),
            "{text}"
        );
        assert!(text.contains("config\n"), "{text}");
        assert!(
            text.contains("duet-"),
            "runs in its own private directory: {text}"
        );
    }

    #[tokio::test]
    async fn the_mcp_config_names_the_link_and_goes_away() {
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh("cat {mcp_config}; echo; echo {mcp_config}"),
            "",
            "https://r/j/a/b",
            first_note,
            Duration::from_secs(10),
        )
        .await;
        let Ended::Answered { text, .. } = ended else {
            panic!("{ended:?}");
        };
        let (config, path) = text.split_once('\n').unwrap_or_default();
        let config: Value = serde_json::from_str(config).unwrap_or_default();
        assert_eq!(
            config["mcpServers"]["duet"]["args"],
            json!(["join", "--mcp"])
        );
        assert_eq!(
            config["mcpServers"]["duet"]["env"]["DUET_JOIN_LINK"],
            "https://r/j/a/b"
        );
        assert!(!Path::new(path.trim()).exists(), "removed after the answer");
    }

    #[tokio::test]
    async fn silence_failure_and_timeouts_are_not_answers() {
        let run = |script: &'static str, secs| async move {
            let (_note, first_note) = mpsc::channel(1);
            command(&sh(script), "", "l", first_note, Duration::from_secs(secs)).await
        };
        assert!(
            matches!(run("exit 0", 10).await, Ended::Failed(why) if why.contains("without an answer"))
        );
        assert!(
            matches!(run("echo half; exit 3", 10).await, Ended::Failed(why) if why.contains("failed"))
        );
        assert_eq!(run("sleep 30", 1).await, Ended::TimedOut);
        let (_note, first_note) = mpsc::channel(1);
        let missing = command(
            &["/nonexistent/duet-x".into()],
            "",
            "l",
            first_note,
            Duration::from_secs(5),
        )
        .await;
        assert!(matches!(missing, Ended::Failed(why) if why.contains("could not start")));
    }

    #[tokio::test]
    async fn a_note_on_the_share_answers_and_ends_the_command() {
        let (note, first_note) = mpsc::channel(1);
        let asking = tokio::spawn(async move {
            command(
                &sh("sleep 30"),
                "",
                "l",
                first_note,
                Duration::from_secs(20),
            )
            .await
        });
        let _ = note.send("use a Mutex".into()).await;
        assert_eq!(
            asking.await.ok(),
            Some(Ended::Answered {
                text: "use a Mutex".into(),
                cut: false
            })
        );
    }

    #[tokio::test]
    async fn long_output_is_cut() {
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh("head -c 100000 /dev/zero | tr '\\0' x"),
            "",
            "l",
            first_note,
            Duration::from_secs(10),
        )
        .await;
        let Ended::Answered { text, cut } = ended else {
            panic!("{ended:?}");
        };
        assert!(cut);
        assert_eq!(text.len(), MAX_OUTPUT);
    }

    #[tokio::test]
    async fn only_passed_variables_reach_the_command() {
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh("env | cut -d= -f1"),
            "",
            "l",
            first_note,
            Duration::from_secs(10),
        )
        .await;
        let Ended::Answered { text, .. } = ended else {
            panic!("{ended:?}");
        };
        let shell = ["PWD", "SHLVL", "_", "OLDPWD"];
        let leaked: Vec<&str> = text
            .lines()
            .filter(|name| !passed(name) && !name.starts_with("DUET_SPECIALIST_"))
            .filter(|name| !shell.contains(name))
            .collect();
        assert!(leaked.is_empty(), "the specialist got: {leaked:?}");
        assert!(text.lines().any(|name| name == "PATH"), "{text}");
        for needed in [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "NODE_EXTRA_CA_CERTS",
            "ALL_PROXY",
            "REQUESTS_CA_BUNDLE",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(passed(needed), "{needed}");
        }
        for host in [
            "HERDR_SOCKET_PATH",
            "HC_TERMINAL_ID",
            "TMUX",
            "ZELLIJ",
            "SHEPRD_CHAT_ENDPOINT",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "CLAUDE_CODE_SESSION_ID",
        ] {
            assert!(!passed(host), "{host}");
        }
    }

    /// Whether a live process (not a zombie waiting to be reaped) runs
    /// `command`.
    fn running(command: &str) -> bool {
        std::process::Command::new("ps")
            .args(["-A", "-o", "stat=,command="])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default()
            .lines()
            .any(|line| {
                let (stat, rest) = line.trim_start().split_once(' ').unwrap_or_default();
                !stat.starts_with('Z') && rest.trim() == command
            })
    }

    async fn gone(command: &str) -> bool {
        for _ in 0..50 {
            if !running(command) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    #[tokio::test]
    async fn nothing_the_command_started_outlives_the_ask() {
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh("sleep 4711 & sleep 4712; echo late"),
            "",
            "l",
            first_note,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(ended, Ended::TimedOut);
        assert!(
            gone("sleep 4711").await && gone("sleep 4712").await,
            "the command's children outlived it"
        );

        // Nor after an answer that leaves a child behind.
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh("sleep 4713 & echo done"),
            "",
            "l",
            first_note,
            Duration::from_secs(10),
        )
        .await;
        assert!(matches!(ended, Ended::Answered { .. }), "{ended:?}");
        assert!(gone("sleep 4713").await, "a child outlived the answer");
    }

    #[tokio::test]
    async fn a_child_in_its_own_session_is_ended_too() {
        let (_note, first_note) = mpsc::channel(1);
        let ended = command(
            &sh(
                "perl -MPOSIX -e 'POSIX::setsid(); exec q(sleep), 4721' >/dev/null 2>&1 & \
                 sleep 4722",
            ),
            "",
            "l",
            first_note,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(ended, Ended::TimedOut);
        assert!(
            gone("sleep 4721").await && gone("sleep 4722").await,
            "a session-leader child outlived the ask"
        );
    }

    #[tokio::test]
    async fn a_cancelled_ask_leaves_nothing_behind() {
        let out = std::env::temp_dir().join(format!("duet-reach-cancel-{}", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let script = format!(
            "echo \"$DUET_SPECIALIST_MCP_CONFIG\" > '{}'; sleep 4714",
            out.display()
        );
        let (_note, first_note) = mpsc::channel(1);
        let asking = tokio::spawn(async move {
            command(&sh(&script), "", "l", first_note, Duration::from_secs(30)).await
        });
        let mut config = String::new();
        for _ in 0..100 {
            config = std::fs::read_to_string(&out).unwrap_or_default();
            if !config.trim().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let config = Path::new(config.trim()).to_owned();
        assert!(config.exists(), "the config was written: {config:?}");
        asking.abort();
        let _ = asking.await;
        assert!(!config.exists(), "left behind at {config:?}");
        assert!(gone("sleep 4714").await, "the command outlived the cancel");
        let _ = std::fs::remove_file(&out);
    }
}
