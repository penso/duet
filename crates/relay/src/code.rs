//! The guest code tools: `read_diff`, `list_files`, `read_file`.
//!
//! The relay only forwards them: the host decides every read and serves it
//! from its own disk (`RelayMessage::Code`, answered by
//! `HostMessage::CodeResult`). The relay refuses early when the host's
//! code access is off, as it refuses input early by mode. What the host
//! sends back is repository content, written by anyone: the guest gets it
//! inside a `<duet-untrusted>` block, as it gets the screen, but with
//! hidden characters shown as escapes rather than dropped.

use std::{collections::HashMap, time::Duration};

use duet_protocol::{
    code::{CodeAccess, CodeCall, CodeResult},
    guest::Guest,
    injection::untrusted_code_block,
    wire::RelayMessage,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::{
    mcp::INVALID_PARAMS,
    session::{SharedSession, lock},
};

/// How long a guest waits for the host: the person may be asked first.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Code reads waiting on the host at once, per session.
const MAX_PENDING: usize = 8;

/// Longest path a guest may name, in bytes.
const MAX_PATH: usize = 1_024;

pub(crate) const TOOLS: [&str; 3] = ["read_diff", "list_files", "read_file"];

/// Code reads waiting for the host's answer.
#[derive(Default)]
pub(crate) struct Waiters {
    pending: HashMap<u64, oneshot::Sender<CodeResult>>,
    next: u64,
}

impl Waiters {
    /// The host answered read `id`. Unknown ids are ignored.
    pub(crate) fn resolve(&mut self, id: u64, result: CodeResult) {
        if let Some(waiter) = self.pending.remove(&id) {
            let _ = waiter.send(result);
        }
    }
}

pub(crate) fn list() -> Vec<Value> {
    vec![
        json!({
            "name": "read_diff",
            "description": "The host's code changes as a unified diff, read-only: `working` (uncommitted changes against HEAD), `branch` (commits since the branch left its base), or `all` (both, the default). Long diffs come in pages: pass the `next_offset` a page ends with as `offset`. Secret-looking and ignored files are left out. The host may be asked first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": { "type": "string", "enum": ["working", "branch", "all"] },
                    "offset": { "type": "integer", "minimum": 0, "description": "Byte offset from a previous page's next_offset." },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "list_files",
            "description": "Paths in the host's repository (tracked, and new files not ignored by git), relative to its root, in pages. Secret-looking files are left out.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "under": { "type": "string", "description": "Only paths under this directory, relative to the repository root." },
                    "offset": { "type": "integer", "minimum": 0, "description": "Entries to skip, from a previous page." },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": true },
        }),
        json!({
            "name": "read_file",
            "description": "A text file of the host's repository, with line numbers, read-only. Paths are relative to the repository root, as list_files gives them. Large files come in line ranges.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "end_line": { "type": "integer", "minimum": 1 },
                },
                "required": ["path"],
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": true },
        }),
    ]
}

/// Run code tool `name` for `guest`: forward it to the host and wait.
pub(crate) async fn call(
    session: &SharedSession,
    guest: &Guest,
    name: &str,
    arguments: Option<Value>,
) -> Result<Value, (i64, String)> {
    let mut arguments = arguments.unwrap_or_else(|| json!({}));
    let Some(fields) = arguments.as_object_mut() else {
        return Err((INVALID_PARAMS, format!("bad arguments for `{name}`")));
    };
    fields.insert("tool".into(), name.into());
    let call: CodeCall = serde_json::from_value(arguments).map_err(|error| {
        (
            INVALID_PARAMS,
            format!("bad arguments for `{name}`: {error}"),
        )
    })?;
    if call.path().is_some_and(|path| path.len() > MAX_PATH) {
        return Err((
            INVALID_PARAMS,
            format!("paths are limited to {MAX_PATH} bytes"),
        ));
    }
    let source = match call {
        CodeCall::ReadDiff { .. } => "diff",
        CodeCall::ListFiles { .. } => "files",
        CodeCall::ReadFile { .. } => "file",
    };
    let answer = {
        let mut guard = lock(session);
        if guard.code == CodeAccess::Off {
            return Ok(error(
                "The host does not share code in this session.".into(),
            ));
        }
        let waiters = &mut guard.code_waiters;
        waiters.pending.retain(|_, waiter| !waiter.is_closed());
        if waiters.pending.len() >= MAX_PENDING {
            return Ok(error(
                "The host has too many pending code reads; try again shortly.".into(),
            ));
        }
        waiters.next += 1;
        let request_id = waiters.next;
        let message = RelayMessage::Code {
            request_id,
            call,
            guest: guest.clone(),
        };
        if guard.notify(message).is_err() {
            return Ok(error("The host is busy; try again shortly.".into()));
        }
        let (tx, rx) = oneshot::channel();
        guard.code_waiters.pending.insert(request_id, tx);
        rx
    };
    Ok(match tokio::time::timeout(TIMEOUT, answer).await {
        Ok(Ok(CodeResult::Ok { text })) => ok(untrusted_code_block(source, &text)),
        Ok(Ok(CodeResult::Error { message })) => error(message),
        Ok(Err(_)) => error("The session ended.".into()),
        Err(_) => error("No answer from the host in time.".into()),
    })
}

fn ok(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
}

fn error(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}
