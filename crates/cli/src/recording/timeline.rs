//! A recording read back: its steps in time, and the state at any time.
//!
//! Recordings are files, so their content is untrusted like any terminal
//! output: screens are rebuilt with an emulator and shown re-encoded, and
//! text is cleaned before it is printed or served.

use std::path::Path;

use anyhow::{Context, bail};
use serde_json::Value;

use super::Kind;

/// Largest recording read back. Recordings duet writes stay far below.
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Largest screen rebuilt, as on the relay.
const MAX_COLS: u16 = 400;
const MAX_ROWS: u16 = 200;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Step {
    Output(String),
    Resize {
        cols: u16,
        rows: u16,
    },
    /// A guest event or supervisor action.
    Event(String),
    /// The whole conversation.
    Conversation(String),
    /// More conversation, after the first `keep` bytes of what is there
    /// (all of it when `None`).
    Append {
        keep: Option<usize>,
        text: String,
    },
}

#[derive(Debug)]
pub(crate) struct Timeline {
    pub(crate) kind: Kind,
    pub(crate) title: String,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    /// In time order.
    pub(crate) steps: Vec<(f64, Step)>,
    /// Lines that could not be read, such as one cut by a crash.
    pub(crate) skipped: usize,
}

impl Timeline {
    pub(crate) fn load(path: &Path) -> anyhow::Result<Self> {
        let bytes = std::fs::metadata(path)
            .with_context(|| format!("could not read {}", path.display()))?
            .len();
        if bytes > MAX_FILE_BYTES {
            bail!("{} is too large to replay ({bytes} bytes)", path.display());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        Self::parse(&text)
    }

    /// An asciinema v2 cast (any, not only duet's) or a duet conversation
    /// recording.
    pub(crate) fn parse(text: &str) -> anyhow::Result<Self> {
        let mut lines = text.lines();
        let header: Value = lines
            .next()
            .and_then(|line| serde_json::from_str(line).ok())
            .context("not a recording: the first line is not a JSON header")?;
        let kind = if header["version"] == 2 {
            Kind::Screen
        } else if header["duet_recording"] == 1 && header["kind"] == "conversation" {
            Kind::Conversation
        } else {
            bail!("not a recording duet can play (asciinema v2 or duet conversation)");
        };
        let dim = |key: &str, max: u16, default: u16| {
            header[key]
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .map_or(default, |value| value.clamp(1, max))
        };
        let mut timeline = Self {
            kind,
            title: header["title"].as_str().unwrap_or("recording").to_owned(),
            cols: dim("width", MAX_COLS, 80),
            rows: dim("height", MAX_ROWS, 24),
            steps: Vec::new(),
            skipped: 0,
        };
        let mut last = 0.0_f64;
        for line in lines.filter(|line| !line.trim().is_empty()) {
            let parsed = serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|value| match kind {
                    Kind::Screen => cast_step(&value),
                    Kind::Conversation => conversation_step(&value),
                });
            match parsed {
                Some((t, step)) => {
                    // Time never goes back, whatever a file says.
                    last = t.max(last);
                    if let Some(step) = step {
                        timeline.steps.push((last, step));
                    }
                },
                None => timeline.skipped += 1,
            }
        }
        Ok(timeline)
    }

    /// Shorten every pause longer than `limit` seconds to `limit`.
    pub(crate) fn limit_idle(&mut self, limit: f64) {
        let limit = limit.max(0.0);
        let mut previous = 0.0;
        let mut removed = 0.0;
        for (t, _) in &mut self.steps {
            let gap = *t - previous;
            previous = *t;
            if gap > limit {
                removed += gap - limit;
            }
            *t -= removed;
        }
    }

    pub(crate) fn duration(&self) -> f64 {
        self.steps.last().map_or(0.0, |(t, _)| *t)
    }

    /// Guest events and supervisor actions, with their times.
    pub(crate) fn events(&self) -> impl Iterator<Item = (f64, &str)> {
        self.steps.iter().filter_map(|(t, step)| match step {
            Step::Event(text) => Some((*t, text.as_str())),
            _ => None,
        })
    }
}

/// A cast event: `[time, code, data]`. `Some((t, None))` for events read
/// but not played (input, unknown codes).
fn cast_step(value: &Value) -> Option<(f64, Option<Step>)> {
    let t = value
        .get(0)?
        .as_f64()
        .filter(|t| t.is_finite() && *t >= 0.0)?;
    let data = value.get(2)?.as_str()?;
    let step = match value.get(1)?.as_str()? {
        "o" => Some(Step::Output(data.to_owned())),
        "m" => Some(Step::Event(data.to_owned())),
        "r" => {
            let (cols, rows) = data.split_once('x')?;
            Some(Step::Resize {
                cols: cols.parse::<u16>().ok()?.clamp(1, MAX_COLS),
                rows: rows.parse::<u16>().ok()?.clamp(1, MAX_ROWS),
            })
        },
        _ => None,
    };
    Some((t, step))
}

fn conversation_step(value: &Value) -> Option<(f64, Option<Step>)> {
    let t = value["t"].as_f64().filter(|t| t.is_finite() && *t >= 0.0)?;
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    let keep = match value.get("keep") {
        None => None,
        Some(keep) => Some(usize::try_from(keep.as_u64()?).ok()?),
    };
    let step = text("conversation")
        .map(Step::Conversation)
        .or_else(|| text("append").map(|text| Step::Append { keep, text }))
        .or_else(|| text("event").map(Step::Event))?;
    Some((t, Some(step)))
}

/// The state of a recording at one time. Moving forward plays the steps
/// in between; moving back starts again from the beginning.
pub(crate) struct Playhead {
    next: usize,
    at: f64,
    screen: vt100::Parser,
    conversation: String,
    /// The last guest event so far, with its time.
    event: Option<(f64, String)>,
}

impl Playhead {
    pub(crate) fn new(timeline: &Timeline) -> Self {
        Self {
            next: 0,
            at: 0.0,
            screen: vt100::Parser::new(nonzero(timeline.rows), nonzero(timeline.cols), 0),
            conversation: String::new(),
            event: None,
        }
    }

    /// Move to `t` seconds. Returns whether anything changed.
    pub(crate) fn seek(&mut self, timeline: &Timeline, t: f64) -> bool {
        let t = t.clamp(0.0, timeline.duration());
        let mut changed = false;
        if t < self.at {
            *self = Self::new(timeline);
            changed = true;
        }
        self.at = t;
        while let Some((when, step)) = timeline.steps.get(self.next) {
            if *when > t {
                break;
            }
            self.next += 1;
            changed = true;
            match step {
                Step::Output(text) => self.screen.process(text.as_bytes()),
                Step::Resize { cols, rows } => {
                    self.screen
                        .screen_mut()
                        .set_size(nonzero(*rows), nonzero(*cols));
                },
                Step::Event(text) => self.event = Some((*when, text.clone())),
                Step::Conversation(text) => text.clone_into(&mut self.conversation),
                Step::Append { keep, text } => {
                    if let Some(keep) = keep {
                        // A file could say anything: cut at a character.
                        let mut at = (*keep).min(self.conversation.len());
                        while !self.conversation.is_char_boundary(at) {
                            at -= 1;
                        }
                        self.conversation.truncate(at);
                    }
                    self.conversation.push_str(text);
                },
            }
        }
        changed
    }

    pub(crate) fn at(&self) -> f64 {
        self.at
    }

    pub(crate) fn screen(&self) -> &vt100::Screen {
        self.screen.screen()
    }

    pub(crate) fn conversation(&self) -> &str {
        &self.conversation
    }

    pub(crate) fn event(&self) -> Option<&(f64, String)> {
        self.event.as_ref()
    }
}

fn nonzero(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap_or(std::num::NonZeroU16::MIN)
}

/// Recorded text made safe to print: control and invisible characters
/// become `?`, line breaks stay.
pub(crate) fn clean(text: &str) -> String {
    crate::join::sanitize(text)
}

/// `m:ss`, or `h:mm:ss` past an hour.
pub(crate) fn clock(secs: f64) -> String {
    let secs = secs.max(0.0) as u64;
    match secs {
        0..3_600 => format!("{}:{:02}", secs / 60, secs % 60),
        _ => format!("{}:{:02}:{:02}", secs / 3_600, secs % 3_600 / 60, secs % 60),
    }
}
