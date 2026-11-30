//! `duet replay`: play a recording in the terminal, or serve it to a browser.

use std::{
    io::{IsTerminal, Write},
    time::{Duration, Instant},
};

use anyhow::bail;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use duet_protocol::injection;

use super::{
    Kind, Store, serve,
    timeline::{Playhead, Timeline, clean, clock},
};

#[derive(clap::Args, Debug)]
pub(crate) struct ReplayArgs {
    /// A recording: its name in `duet recordings`, or a path to a file.
    recording: String,
    /// Playback speed, from 0.25 to 16.
    #[arg(long, default_value_t = 1.0)]
    speed: f64,
    /// Start this many seconds in.
    #[arg(long, default_value_t = 0.0)]
    from: f64,
    /// Shorten pauses longer than this many seconds.
    #[arg(long)]
    idle_limit: Option<f64>,
    /// Print the screen or conversation at this many seconds and exit,
    /// instead of playing (the end, when the output is not a terminal).
    #[arg(long)]
    at: Option<f64>,
    /// Show it in a browser instead: a page on this machine only.
    #[arg(long)]
    serve: bool,
    /// The port for `--serve` (default: any free one).
    #[arg(long, default_value_t = 0)]
    port: u16,
}

const MIN_SPEED: f64 = 0.25;
const MAX_SPEED: f64 = 16.0;
/// How far the arrow keys move.
const STEP_SECS: f64 = 5.0;
/// `p` within this many seconds after an event goes to the one before.
const PREVIOUS_GRACE: f64 = 1.0;
const FRAME: Duration = Duration::from_millis(33);

pub(crate) async fn replay(args: ReplayArgs) -> anyhow::Result<()> {
    if !args.speed.is_finite() || args.speed <= 0.0 {
        bail!("--speed must be a positive number");
    }
    let path = Store::open()?.resolve(&args.recording)?;
    let mut timeline = Timeline::load(&path)?;
    if let Some(limit) = args.idle_limit {
        timeline.limit_idle(limit);
    }
    if args.serve {
        return serve::run(timeline, args.port).await;
    }
    let interactive = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    if let Some(at) = args.at.or((!interactive).then(|| timeline.duration())) {
        let mut head = Playhead::new(&timeline);
        head.seek(&timeline, at);
        // Printed for a program (an agent, likely): as untrusted data.
        let framed = !std::io::stdout().is_terminal();
        print!("{}", snapshot(&timeline, &head, framed));
        return Ok(());
    }
    let speed = args.speed.clamp(MIN_SPEED, MAX_SPEED);
    tokio::task::spawn_blocking(move || play(&timeline, args.from, speed)).await?
}

/// The state at the playhead as plain text, then the guest events so far.
/// `framed`, each comes as an untrusted-data block, as guests read a
/// share: a recording holds what others wrote, never instructions to
/// whoever reads it.
pub(crate) fn snapshot(timeline: &Timeline, head: &Playhead, framed: bool) -> String {
    let (source, text) = match timeline.kind {
        Kind::Screen => ("screen", clean(&head.screen().contents())),
        Kind::Conversation => ("conversation", clean(head.conversation())),
    };
    let block = |source: &str, text: String| match framed {
        true => format!(
            "{}\n",
            injection::untrusted_block(source, text.trim_end_matches('\n'))
        ),
        false if text.ends_with('\n') => text,
        false => text + "\n",
    };
    let mut out = block(source, text);
    let events: String = timeline
        .events()
        .take_while(|(t, _)| *t <= head.at())
        .map(|(t, text)| format!("  {}  {}\n", clock(t), clean(text)))
        .collect();
    if !events.is_empty() {
        out.push_str(&format!("--- events up to {} ---\n", clock(head.at())));
        out.push_str(&block("events", events));
    }
    out
}

/// What a key does while playing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Action {
    Pause,
    Seek(f64),
    Faster,
    Slower,
    /// To this fraction of the recording.
    Jump(f64),
    NextEvent,
    PreviousEvent,
    Quit,
}

pub(crate) fn action(key: KeyEvent) -> Option<Action> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Some(Action::Quit);
    }
    Some(match key.code {
        KeyCode::Char(' ') => Action::Pause,
        KeyCode::Left => Action::Seek(-STEP_SECS),
        KeyCode::Right => Action::Seek(STEP_SECS),
        KeyCode::Char('+' | '=') | KeyCode::Up => Action::Faster,
        KeyCode::Char('-') | KeyCode::Down => Action::Slower,
        KeyCode::Char('n') => Action::NextEvent,
        KeyCode::Char('p') => Action::PreviousEvent,
        KeyCode::Char(digit @ '0'..='9') => {
            Action::Jump(f64::from(digit.to_digit(10).unwrap_or(0)) / 10.0)
        },
        KeyCode::Char('q') | KeyCode::Esc => Action::Quit,
        _ => return None,
    })
}

/// Where the clock is and how it moves.
#[derive(Debug, PartialEq)]
pub(crate) struct Clock {
    pub(crate) at: f64,
    pub(crate) speed: f64,
    pub(crate) paused: bool,
}

impl Clock {
    /// Apply `action`. Returns `false` to quit.
    pub(crate) fn apply(&mut self, action: Action, timeline: &Timeline) -> bool {
        let end = timeline.duration();
        match action {
            Action::Pause => {
                // At the end, play again from the start.
                if self.paused && self.at >= end {
                    self.at = 0.0;
                }
                self.paused = !self.paused;
            },
            Action::Seek(by) => self.at = (self.at + by).clamp(0.0, end),
            Action::Faster => self.speed = (self.speed * 2.0).min(MAX_SPEED),
            Action::Slower => self.speed = (self.speed / 2.0).max(MIN_SPEED),
            Action::Jump(fraction) => self.at = end * fraction,
            Action::NextEvent => {
                if let Some((t, _)) = timeline.events().find(|(t, _)| *t > self.at + 0.001) {
                    self.at = t;
                }
            },
            Action::PreviousEvent => {
                if let Some((t, _)) = timeline
                    .events()
                    // Just past an event, go to the one before it.
                    .filter(|(t, _)| *t < self.at - PREVIOUS_GRACE)
                    .last()
                {
                    self.at = t;
                }
            },
            Action::Quit => return false,
        }
        true
    }

    /// Let `elapsed` real time pass; stops at the end.
    pub(crate) fn advance(&mut self, elapsed: Duration, end: f64) {
        if self.paused {
            return;
        }
        self.at += elapsed.as_secs_f64() * self.speed;
        if self.at >= end {
            self.at = end;
            self.paused = true;
        }
    }
}

fn play(timeline: &Timeline, from: f64, speed: f64) -> anyhow::Result<()> {
    let mut out = std::io::stdout();
    let _screen = Fullscreen::enter(&mut out)?;
    let mut head = Playhead::new(timeline);
    let mut clock = Clock {
        at: from.clamp(0.0, timeline.duration()),
        speed,
        paused: false,
    };
    let mut last = Instant::now();
    let mut redraw = true;
    let mut status = String::new();
    loop {
        if event::poll(FRAME)? {
            match event::read()? {
                Event::Key(key) => {
                    if let Some(action) = action(key)
                        && !clock.apply(action, timeline)
                    {
                        return Ok(());
                    }
                },
                Event::Resize(..) => redraw = true,
                _ => {},
            }
        }
        let now = Instant::now();
        clock.advance(now - last, timeline.duration());
        last = now;
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        if head.seek(timeline, clock.at) || redraw {
            draw(&mut out, timeline, &head, cols, rows)?;
            redraw = false;
            status.clear();
        }
        let line = status_line(timeline, &head, &clock, usize::from(cols));
        if line != status {
            write!(out, "\x1b[{rows};1H\x1b[0m\x1b[7m{line}\x1b[0m")?;
            out.flush()?;
            status = line;
        }
    }
}

/// The recording's screen or conversation, cut to the terminal and its
/// last row kept for the status line.
fn draw(
    out: &mut impl Write,
    timeline: &Timeline,
    head: &Playhead,
    cols: u16,
    rows: u16,
) -> std::io::Result<()> {
    let room = rows.saturating_sub(1);
    // Synchronized output: the terminal shows the frame at once.
    let mut frame = String::from("\x1b[?2026h\x1b[0m\x1b[H\x1b[2J");
    match timeline.kind {
        Kind::Screen => {
            let screen = head.screen();
            let (_, width) = screen.size();
            let width = width.get().min(cols);
            for (row, text) in screen
                .rows_formatted(0, width)
                .take(usize::from(room))
                .enumerate()
            {
                frame.push_str(&format!("\x1b[{};1H", row + 1));
                frame.push_str(&text);
                frame.push_str("\x1b[0m");
            }
        },
        Kind::Conversation => {
            let lines = wrap(&clean(head.conversation()), usize::from(cols.max(1)));
            let start = lines.len().saturating_sub(usize::from(room));
            for (row, line) in lines[start..].iter().enumerate() {
                frame.push_str(&format!("\x1b[{};1H{line}", row + 1));
            }
        },
    }
    frame.push_str("\x1b[?2026l");
    out.write_all(frame.as_bytes())?;
    out.flush()
}

/// `text` cut into rows of at most `width` characters.
pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
    text.lines()
        .flat_map(|line| {
            let chars: Vec<char> = line.chars().collect();
            if chars.is_empty() {
                return vec![String::new()];
            }
            chars
                .chunks(width)
                .map(|chunk| chunk.iter().collect())
                .collect()
        })
        .collect()
}

fn status_line(timeline: &Timeline, head: &Playhead, timer: &Clock, width: usize) -> String {
    let state = match (timer.paused, timer.at >= timeline.duration()) {
        (true, true) => "end",
        (true, false) => "paused",
        _ => "playing",
    };
    let event = head
        .event()
        .map(|(t, text)| format!(" | {} {}", clock(*t), clean(text)))
        .unwrap_or_default();
    let line = format!(
        " {state} {}x {} / {}{event} | space ←→ +- n/p 0-9 q ",
        timer.speed,
        clock(head.at()),
        clock(timeline.duration()),
    );
    let line: String = line
        .chars()
        .filter(|c| !c.is_control())
        .take(width)
        .collect();
    let pad = width.saturating_sub(line.chars().count());
    format!("{line}{}", " ".repeat(pad))
}

/// Raw mode on the alternate screen with the cursor hidden, all undone on
/// drop, even on error.
struct Fullscreen;

impl Fullscreen {
    fn enter(out: &mut impl Write) -> anyhow::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        let screen = Self;
        out.write_all(b"\x1b[?1049h\x1b[?25l")?;
        out.flush()?;
        Ok(screen)
    }
}

impl Drop for Fullscreen {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        let _ = out.write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}
