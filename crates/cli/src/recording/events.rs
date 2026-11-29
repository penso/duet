//! The audit trail's lines: what guests asked, what came of it, and who
//! decided. Each is escaped, so it is safe to record and to replay.

use tma_protocol::{
    Input,
    wire::{Outcome, PageCommand},
};

use crate::host::{REVIEW_LIMIT, printable, what};

/// A guest request, marked like the person's question when it looks like
/// a prompt injection: whoever replays it later is warned too.
pub(crate) fn request(who: &str, request_id: u64, input: &Input) -> String {
    let asks = format!(
        "{who} request {request_id}: {}",
        printable(&what(input), REVIEW_LIMIT)
    );
    match tma_protocol::injection::warning(&input.injection_flags()) {
        Some(warning) => format!("WARNING {warning}: {asks}"),
        None => asks,
    }
}

/// What came of request `request_id`, as the relay names it.
pub(crate) fn outcome(request_id: u64, outcome: Outcome) -> String {
    let outcome = serde_json::to_value(outcome)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    format!("request {request_id}: {outcome}")
}

/// The host page answered `question` (the line it showed). Whoever holds
/// the host link, or the relay serving it, decided: the trail says so.
pub(crate) fn page_answer(allow: bool, question: &str) -> String {
    let answer = if allow { "yes" } else { "no" };
    format!("the host page answered {answer} to: {question}")
}

/// A command sent from the host page, before the share applies it.
pub(crate) fn page_command(command: &PageCommand) -> String {
    let what = match command {
        PageCommand::SetMode { mode } => format!("mode {mode}"),
        PageCommand::Kick { guest } => format!("remove guest {}", printable(guest, 32)),
        PageCommand::Lock { locked: true } => "close the share to new guests".into(),
        PageCommand::Lock { locked: false } => "open the share to new guests".into(),
    };
    format!("the host page asked for {what}")
}
