//! Approvals for shares started by `tma mcp`, which does not own the
//! agent's terminal: a local socket, and the `tma approve` pane reading it.

use std::{
    collections::HashMap,
    io::{IsTerminal, Read, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream, unix::OwnedWriteHalf},
    sync::{mpsc, oneshot},
};

use crate::{
    host::{Answer, Event, Question, printable},
    overlay::PREFIX,
};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToApprover {
    Hello { link: String },
    Question { id: u64, text: String },
    Note { text: String },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FromApprover {
    Answer { id: u64, answer: Answer },
    CycleMode,
}

/// A directory only this user can enter, holding the approval socket, so
/// other local users cannot answer for the supervisor.
pub(crate) fn private_socket_path() -> anyhow::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("tma-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)
        .with_context(|| format!("could not create {}", dir.display()))?;
    Ok(dir.join("approve.sock"))
}

/// Serve approvals on `path` until the questions channel closes. Questions
/// asked while no `tma approve` is connected are answered `Unavailable`.
pub(crate) async fn serve(
    path: PathBuf,
    link: String,
    mut questions: mpsc::Receiver<Question>,
    mut notes: mpsc::Receiver<String>,
    events: mpsc::Sender<Event>,
) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let mut client: Option<(
        tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
        OwnedWriteHalf,
    )> = None;
    let mut waiting: HashMap<u64, oneshot::Sender<Answer>> = HashMap::new();
    let mut next_id = 0_u64;
    loop {
        let line = async {
            match client.as_mut() {
                Some((lines, _)) => lines.next_line().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let (read, mut write) = stream.into_split();
                send(&mut write, &ToApprover::Hello { link: link.clone() }).await;
                // Re-show what is still open to the new approver.
                for id in waiting.keys() {
                    let text = format!("pending request #{id}");
                    send(&mut write, &ToApprover::Question { id: *id, text }).await;
                }
                client = Some((BufReader::new(read).lines(), write));
            },
            question = questions.recv() => {
                let Some(Question { text, reply }) = question else { break };
                let Some((_, write)) = client.as_mut() else {
                    let _ = reply.send(Answer::Unavailable);
                    continue;
                };
                next_id += 1;
                if send(write, &ToApprover::Question { id: next_id, text }).await {
                    waiting.insert(next_id, reply);
                } else {
                    let _ = reply.send(Answer::Unavailable);
                }
            },
            Some(note) = notes.recv() => {
                if let Some((_, write)) = client.as_mut() {
                    send(write, &ToApprover::Note { text: note }).await;
                }
            },
            line = line => match line {
                Ok(Some(line)) => match serde_json::from_str(&line) {
                    Ok(FromApprover::Answer { id, answer }) => {
                        if let Some(reply) = waiting.remove(&id) {
                            let _ = reply.send(answer);
                        }
                    },
                    Ok(FromApprover::CycleMode) => { let _ = events.send(Event::CycleMode).await; },
                    Err(_) => {},
                },
                Ok(None) | Err(_) => {
                    client = None;
                    for (_, reply) in waiting.drain() {
                        let _ = reply.send(Answer::Unavailable);
                    }
                },
            },
        }
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

async fn send(write: &mut OwnedWriteHalf, message: &ToApprover) -> bool {
    let Ok(mut line) = serde_json::to_string(message) else {
        return false;
    };
    line.push('\n');
    write.write_all(line.as_bytes()).await.is_ok()
}

/// `tma approve`: the supervisor's pane for a share started by `tma mcp`.
pub(crate) async fn client(socket: &Path) -> anyhow::Result<()> {
    let stream = UnixStream::connect(socket)
        .await
        .with_context(|| format!("no share is waiting at {}", socket.display()))?;
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let _raw = std::io::stdin()
        .is_terminal()
        .then(crate::share::RawMode::enable)
        .transpose()?;
    let (keys_tx, mut keys) = mpsc::channel::<u8>(64);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0_u8; 64];
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            for byte in &buf[..n] {
                if keys_tx.blocking_send(*byte).is_err() {
                    return;
                }
            }
        }
    });
    let mut out = std::io::stdout();
    say(
        &mut out,
        "tma approvals. m cycle guest mode · q quit (guests then cannot type)",
    )?;
    let mut open: Vec<u64> = Vec::new();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else {
                    say(&mut out, "the share ended")?;
                    break;
                };
                match serde_json::from_str::<ToApprover>(&line) {
                    Ok(ToApprover::Hello { link }) => say(&mut out, &format!("sharing: {}", printable(&link, 300)))?,
                    Ok(ToApprover::Question { id, text }) => {
                        open.push(id);
                        say(&mut out, &format!(
                            "\x1b[7m▸ {}\x1b[0m  y once · b bypass 10 min · n deny · r end share",
                            printable(&text, 300)
                        ))?;
                    },
                    Ok(ToApprover::Note { text }) => say(&mut out, &format!("· {}", printable(&text, 300)))?,
                    Err(_) => {},
                }
            },
            Some(key) = keys.recv() => {
                let answer = match key {
                    b'y' | b'Y' => Answer::Once,
                    b'b' | b'B' => Answer::Bypass,
                    b'n' | b'N' | 0x1b => Answer::Deny,
                    b'r' | b'R' => Answer::Revoke,
                    b'm' | b'M' => {
                        reply(&mut write, &FromApprover::CycleMode).await?;
                        continue;
                    },
                    b'q' | b'Q' | 0x03 | PREFIX => break,
                    _ => continue,
                };
                if open.is_empty() {
                    continue;
                }
                let id = open.remove(0);
                reply(&mut write, &FromApprover::Answer { id, answer }).await?;
                say(&mut out, &format!("  → {answer:?}"))?;
            },
        }
    }
    Ok(())
}

async fn reply(write: &mut OwnedWriteHalf, message: &FromApprover) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(message)?;
    line.push('\n');
    write.write_all(line.as_bytes()).await?;
    Ok(())
}

fn say(out: &mut impl Write, text: &str) -> std::io::Result<()> {
    write!(out, "{text}\r\n")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn questions_without_an_approver_are_unavailable() -> anyhow::Result<()> {
        let path = private_socket_path()?.with_file_name("test-none.sock");
        let (questions_tx, questions) = mpsc::channel(4);
        let (_notes_tx, notes) = mpsc::channel(4);
        let (events, _events_rx) = mpsc::channel(4);
        let server = tokio::spawn(serve(path, "link".into(), questions, notes, events));
        let (reply, answer) = oneshot::channel();
        questions_tx
            .send(Question {
                text: "x".into(),
                reply,
            })
            .await?;
        assert_eq!(answer.await?, Answer::Unavailable);
        drop(questions_tx);
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn an_approver_answers_over_the_socket() -> anyhow::Result<()> {
        let path = private_socket_path()?.with_file_name("test-answer.sock");
        let (questions_tx, questions) = mpsc::channel(4);
        let (_notes_tx, notes) = mpsc::channel(4);
        let (events, _events_rx) = mpsc::channel(4);
        let server = tokio::spawn(serve(path.clone(), "link".into(), questions, notes, events));
        let mut stream = loop {
            if let Ok(stream) = UnixStream::connect(&path).await {
                break stream;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        let (read, mut write) = stream.split();
        let mut lines = BufReader::new(read).lines();
        assert!(
            lines
                .next_line()
                .await?
                .is_some_and(|line| line.contains("hello"))
        );
        let (reply, answer) = oneshot::channel();
        questions_tx
            .send(Question {
                text: "guest wants to press keys".into(),
                reply,
            })
            .await?;
        let line = lines.next_line().await?.unwrap_or_default();
        let ToApprover::Question { id, .. } = serde_json::from_str(&line)? else {
            anyhow::bail!("expected a question, got {line}");
        };
        let answer_line = serde_json::to_string(&FromApprover::Answer {
            id,
            answer: Answer::Once,
        })? + "\n";
        write.write_all(answer_line.as_bytes()).await?;
        assert_eq!(answer.await?, Answer::Once);
        drop(questions_tx);
        server.await??;
        Ok(())
    }
}
