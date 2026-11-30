//! A harness's own session log as a share source: the JSONL transcripts
//! Claude Code and Codex write while they run, followed live.
//!
//! Formats change between harness versions, so readers take what they
//! recognise and skip every other record; nothing here fails on content.

pub(crate) mod claude;
pub(crate) mod codex;
mod tail;

use std::{path::PathBuf, time::Duration};

use serde_json::Value;
use tokio::sync::watch;

use crate::{
    conversation::{Conversation, Rendered},
    usage::{Measures, Meter},
};

/// How often the transcript is read for new records.
const POLL: Duration = Duration::from_millis(700);

/// Polls between checks that the session still writes the same file
/// (Claude Code starts a new one on `/clear`).
const LOCATE_EVERY: u32 = 8;

/// One harness's transcript format.
pub(crate) trait Format: Send + 'static {
    /// The transcript file this session writes now. Called again while
    /// following; `None` then keeps the current file.
    fn locate(&mut self) -> Option<PathBuf>;

    /// Add what one record says to the conversation, if anything.
    fn apply(&mut self, record: &Value, conversation: &mut Conversation);

    /// Tell the meter where a user turn starts and what the agent spent,
    /// if the record says (see `usage`). Formats without usage do nothing.
    fn meter(&mut self, _record: &Value, _meter: &mut Meter) {}
}

/// A transcript being followed.
pub(crate) struct Following {
    pub(crate) path: PathBuf,
    pub(crate) conversation: watch::Receiver<Rendered>,
}

/// Follow the transcript `format` finds, or `None` when there is none.
/// What the agent spends is charged through `meter`. Finding it can mean
/// listing another process's open files, so it runs off the async
/// threads.
pub(crate) async fn follow(
    mut format: impl Format,
    agent: &str,
    meter: Meter,
) -> Option<Following> {
    let (format, path) = tokio::task::spawn_blocking(move || {
        let path = format.locate();
        (format, path)
    })
    .await
    .ok()?;
    let path = path?;
    let (updates, conversation) = watch::channel(Rendered::default());
    let agent = agent.to_owned();
    let first = path.clone();
    std::thread::spawn(move || run(format, &agent, first, &updates, meter));
    Some(Following { path, conversation })
}

/// Charge what the agent spends, from the transcript `format` finds now
/// or later, while the share lasts: for shares that show the session
/// another way (a terminal) but whose harness writes a transcript. Until
/// the transcript is found, usage stays unknown; then `measures` holds.
pub(crate) fn meter(mut format: impl Format, mut meter: Meter, measures: Measures) {
    std::thread::spawn(move || {
        let mut current: Option<(PathBuf, tail::Tail)> = None;
        let mut polls = 0_u32;
        while meter.alive() {
            // Looked for every few polls, found or not: finding can mean
            // listing another process's open files.
            if polls.is_multiple_of(LOCATE_EVERY)
                && let Some(now) = format.locate()
                && current.as_ref().is_none_or(|(path, _)| *path != now)
            {
                meter.reset();
                meter.measures(measures);
                current = Some((now.clone(), tail::Tail::open(&now)));
            }
            polls = polls.wrapping_add(1);
            if let Some((_, tail)) = current.as_mut() {
                for record in tail.read() {
                    format.meter(&record, &mut meter);
                }
            }
            std::thread::sleep(POLL);
        }
    });
}

/// Read new records until nobody listens any more.
fn run(
    mut format: impl Format,
    agent: &str,
    mut path: PathBuf,
    updates: &watch::Sender<Rendered>,
    mut meter: Meter,
) {
    let mut tail = tail::Tail::open(&path);
    let mut conversation = Conversation::new(agent);
    let mut polls = 0_u32;
    while !updates.is_closed() {
        polls = polls.wrapping_add(1);
        if polls.is_multiple_of(LOCATE_EVERY)
            && let Some(now) = format.locate()
            && now != path
        {
            path = now;
            tail = tail::Tail::open(&path);
            conversation = Conversation::new(agent);
            meter.reset();
        }
        for record in tail.read() {
            format.apply(&record, &mut conversation);
            format.meter(&record, &mut meter);
        }
        let text = conversation.rendered();
        updates.send_if_modified(|current| {
            let changed = *current != text;
            if changed {
                *current = text;
            }
            changed
        });
        std::thread::sleep(POLL);
    }
}

/// The text of a message's content: a string, or the `text` of each
/// text block in an array (`text`, `input_text`, `output_text`, `Text`).
pub(crate) fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| {
                block["type"].as_str().is_some_and(|kind| {
                    kind.eq_ignore_ascii_case("text") || kind.ends_with("_text")
                })
            })
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Characters of a tool's argument shown in its title.
const MAX_TITLE_ARG: usize = 160;

/// A tool call as one line: its name and its main argument, such as
/// `Bash: cargo test` or `Read: src/main.rs`.
pub(crate) fn tool_title(name: &str, input: &Value) -> String {
    // Some harnesses pass arguments as a JSON string.
    let parsed;
    let input = match input.as_str().map(serde_json::from_str::<Value>) {
        Some(Ok(value)) => {
            parsed = value;
            &parsed
        },
        _ => input,
    };
    let argument = [
        "command",
        "cmd",
        "file_path",
        "filePath",
        "path",
        "pattern",
        "url",
        "query",
        "description",
    ]
    .iter()
    .find_map(|key| match &input[*key] {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    });
    match argument {
        Some(argument) => {
            let line = argument.lines().next().unwrap_or_default();
            let mut short: String = line.chars().take(MAX_TITLE_ARG).collect();
            if short.len() < argument.trim_end().len() {
                short.push('…');
            }
            format!("{name}: {short}")
        },
        None => name.to_owned(),
    }
}

/// Feed a fixture's records to `meter`, as following it would.
#[cfg(test)]
pub(crate) fn replay_meter(format: &mut impl Format, meter: &mut Meter, jsonl: &str) {
    for line in jsonl.lines() {
        if let Ok(record) = serde_json::from_str::<Value>(line) {
            format.meter(&record, meter);
        }
    }
}

/// Parse a fixture or log as JSONL records, skipping lines that are not
/// JSON.
#[cfg(test)]
pub(crate) fn replay(format: &mut impl Format, agent: &str, jsonl: &str) -> Conversation {
    let mut conversation = Conversation::new(agent);
    for line in jsonl.lines() {
        if let Ok(record) = serde_json::from_str::<Value>(line) {
            format.apply(&record, &mut conversation);
        }
    }
    conversation
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn content_text_takes_text_blocks_only() {
        let content = json!([
            { "type": "text", "text": "one" },
            { "type": "thinking", "thinking": "private" },
            { "type": "tool_use", "name": "Bash" },
            { "type": "output_text", "text": "two" },
        ]);
        assert_eq!(content_text(&content), "one\ntwo");
        assert_eq!(content_text(&json!("plain")), "plain");
        assert_eq!(content_text(&json!(3)), "");
    }

    /// A format whose search blocks, as listing a process's open files can.
    struct Slow;

    impl Format for Slow {
        fn locate(&mut self) -> Option<PathBuf> {
            std::thread::sleep(Duration::from_millis(400));
            None
        }

        fn apply(&mut self, _record: &Value, _conversation: &mut Conversation) {}
    }

    /// Finding the transcript never stalls the share's async runtime (on
    /// one thread here, as `#[tokio::test]` runs): other tasks go on.
    #[tokio::test]
    async fn finding_a_transcript_does_not_block_the_runtime() {
        let start = std::time::Instant::now();
        let other = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            start.elapsed()
        });
        assert!(follow(Slow, "agent", Meter::none()).await.is_none());
        let ran_after = other.await.unwrap_or(Duration::MAX);
        assert!(ran_after < Duration::from_millis(300), "{ran_after:?}");
    }
}
