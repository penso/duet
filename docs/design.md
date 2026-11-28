# tma: tmate for agents

Share a live agent session (Claude Code, Codex, or any CLI agent)
with a human **or another agent**, read-only or read-write, through a relay
with temporary credentials, while a human supervises and approves writes.

## Original notes

> Faire un tmate for agents. Lecture et écriture et voir ce que l'autre fait.
> Standard pour tout agent (Claude, Codex…), dans le relay et avec auth temporaire.
> Une commande comme tmate que je lance, je partage écriture ou lecture seule.
> MCP côté relai pour que les agents sachent quoi faire pour partager.
> Partager à un autre agent, pas juste un humain, mais supervisé par un humain.
> MCP créé à la volée : l'autre agent s'y connecte et sait s'il peut lire ou écrire.
> Si l'autre agent veut écrire : approbation par moi, comme pour les tools.

## Roles

| Role       | Who                                   |
|------------|---------------------------------------|
| Host       | Runs `tma share -- claude`            |
| Supervisor | Human approving writes (host default) |
| Guest      | Human in a terminal, or an agent      |

## Relay

Both public and self-hosted, like tmate: `share` defaults to a public relay,
`--relay URL` or config picks another, and `tma relay` runs your own.

## Flow

```mermaid
sequenceDiagram
    participant H as Host (tma share)
    participant R as Relay
    participant G as Guest agent
    H->>R: open session (WSS)
    R-->>H: join link (embeds the guest token)
    Note over H: prints a block to paste in Slack or into an agent
    G->>R: GET join link
    R-->>G: markdown: how to add the MCP in each harness
    G->>R: MCP connect at join link + /mcp
    R-->>G: session_info: role, expiry, rules
    G->>R: read_screen / wait_for_change
    R-->>G: rendered screen text
    G->>R: send_input("run the tests")
    R->>H: approval request
    H-->>R: allow once / lease 10 min / deny / revoke
    R-->>G: result
```

1. `tma share [--mode auto] [--ttl-minutes 30] -- claude` runs the agent in a local
   PTY, like tmate. The host keeps using it normally.
2. It prints a **join link** `https://relay/j/<session>/<token>` inside a
   ready-to-paste sentence: "Join my live `claude` session with tma: fetch
   <link> and follow its instructions". Send it over Slack; the friend pastes
   it into their agent.
3. `GET` on the link returns markdown instructions for agents and humans:
   the mode, the expiry, the safety rules, and the exact `mcp add` command
   for Claude Code, Codex, Gemini CLI, opencode, and others. The MCP endpoint
   is the link plus `/mcp`, so no auth header is needed: the URL is the
   credential. Reading the page does not consume anything, so Slack link
   previews are harmless (but Slack's servers do see the link).
4. The relay serves that MCP endpoint only while the session lives: it is
   created on the fly and torn down on expiry or revoke.
5. Input that the guest's mode does not allow outright shows up as an approval
   prompt in the host's terminal, the same shape as agent tool approvals.

## Harness support

Guests: any harness that speaks remote MCP (Streamable HTTP). Verified on
2026-11-26 with Claude Code, Codex, and opencode reading a live session.

Hosts: `tma share -- <cmd>` wraps any CLI agent. Sharing a session that is
**already running**, decided by the agent itself, is the next step:

### Sharing from an existing session

1. `tma install` registers `tma mcp` (stdio) in each installed harness:
   Claude Code, Codex, opencode, Gemini CLI. Every session then has
   `share(mode, ttl)`, `share_status`, `share_stop`, `share_inbox`,
   `share_wait`, `share_post`, plus a `/tma` slash command per harness.
2. The agent calls `share` when asked (or on `/tma share`) ("share this with Alex") or
   when it decides to. The harness's own tool approval is the human check;
   `tma install` must not auto-allow it.
3. `tma mcp` runs as the agent's child, so it finds the session to share:
   - **screen**: the terminal multiplexer pane it runs in (`TMUX_PANE`,
     Herdr/Sheprd pane, Zellij), read and typed into through that
     multiplexer's API. A plain terminal cannot be captured from outside.
   - **transcript**: the harness's own session, found from the process tree
     (the nearest `claude`, `codex`, or `opencode` ancestor) and the working
     directory, rendered as the same conversation text as a Sheprd chat
     (prompts, answers, tool calls; no reasoning). Works in any terminal:
     - Claude Code: `<CLAUDE_CONFIG_DIR or ~/.claude>/projects/<cwd slug>/
       <session>.jsonl`, the session read from `sessions/<pid>.json`
       (re-checked, so `/clear` is followed), else `CLAUDE_CODE_SESSION_ID`;
       never guessed from the directory, so with neither the inbox is used.
     - Codex: the newest `<CODEX_HOME or ~/.codex>/sessions/YYYY/MM/DD/
       rollout-*.jsonl` of the last three days whose `session_meta` names
       this directory.
     - opencode 2: its local service (`<XDG_STATE_HOME or ~/.local/state>/
       opencode/service.json` gives the URL and password; HTTP basic auth as
       `opencode`, loopback only), the running root session of this
       directory else the one updated last, polled through
       `/api/session/<id>/message`. The older opencode 1 server API is not
       supported; such sessions fall back to the inbox.
     The harness must be `tma mcp`'s parent, directly or through shells
     and launchers (`sh`, `node`, `npx`, `mise`, ...); once a transcript is
     found, a share only moves to another when the harness's own process
     says so (Claude Code's `sessions/<pid>.json`), never to the newest
     file of the directory, which may be another session.
     Readers skip records they do not know and never fail on content; a
     transcript is read from its last 4 MiB, in bounded chunks, skipping
     lines over 2 MiB.
   Guest prompts reach a transcript session where the harness allows it:
   opencode queues them through its API; Claude Code takes them as
   `notifications/claude/channel` events when its command line loads
   `server:tma` with `--dangerously-load-development-channels` or
   `--channels` (version 2.1.80 or later; events are never acknowledged,
   so tma does not guess). Otherwise they wait in `share_inbox`. Prompts
   are prefixed with a note saying they come from a guest.
4. It returns the join link and paste block to the agent, which gives them to
   the user.
5. Approvals for guest input open in a side pane (`tma approve`, split
   automatically in tmux or Herdr), because `tma` does not own the agent's
   terminal there.

| Source             | Read | Write | Needs              |
|--------------------|------|-------|--------------------|
| `tma share` PTY    | yes  | yes   | started under tma  |
| Multiplexer pane   | yes  | yes   | tmux, Herdr, ...   |
| Harness transcript | yes  | some  | nothing (Claude Code writes need its channel loaded; Codex uses the inbox) |
| ACP proxy          | yes  | yes   | ACP-capable client |

## Permission modes

Like an agent harness's permission modes, set per invite with `--mode` and
changeable live by the supervisor (a key in the host terminal, like
Shift-Tab in Claude Code). Only critical input interrupts the human.

| Mode        | Prompts | Critical input |
|-------------|---------|----------------|
| `read-only` | denied  | denied         |
| `ask`       | ask     | ask            |
| `auto`      | allowed | ask            |
| `bypass`    | allowed | allowed        |

Critical input (`Input::is_critical`):

- raw keys, because they can answer the host agent's own tool approval
  dialogs: a guest must never approve the host's tools silently;
- interrupts (Escape, Ctrl-C);
- prompts starting with `/` (harness commands: modes, permissions, config)
  or `!` (shell in Claude Code), or containing escape sequences.

In ACP mode this gets precise: a prompt is normal, answering
`session/request_permission` or changing the session mode is critical.

Later: per-session rules like harness allow and deny lists (for example
"allow `/compact`", "deny prompts mentioning `git push`").

## Approval prompt

`tma share` draws it on the bottom row of the host terminal, with the agent
kept running behind it; the keyboard belongs to tma until it is answered:

```
tma > guest wants to press keys '1' enter | y once | n deny | r end share
```

Shares started by `tma mcp` show the same prompt in a `tma approve` pane
opened below the agent. With no approver connected, guest input that needs
approval is refused, never let through.

Requests queue; the guest's MCP call blocks until answered or two minutes
pass. Ctrl-] m (or `m` in the approve pane) cycles the guests' mode;
bypass lasts ten minutes, then the previous mode returns. No single
answer key grants bypass.

The supervisor always sees exactly what they approve: questions wrap over
several rows, input too long to review (over ~250 characters) is refused
rather than shortened, and only printable ASCII is shown as is: every other
character (control, invisible, wide, combining, text-direction) is shown
escaped, so one character is one column and nothing can hide or reorder. Keys pressed within 0.6 s of a question appearing are
ignored, so typing meant for the agent cannot approve by accident.

The host re-checks every guest request against its own mode: the relay's
check only refuses early, so a malicious relay cannot type into the host.

## Guest MCP tools

| Tool              | Role  | Notes                                    |
|-------------------|-------|------------------------------------------|
| `session_info`    | any   | Role, expiry, what is allowed            |
| `read_screen`     | any   | Rendered text grid + cursor + seq        |
| `read_conversation` | any | Conversation text + seq                  |
| `wait_for_change` | any   | Long-poll: returns when seq moves        |
| `read_scrollback` | any   | Last N lines                             |
| `send_message`    | any   | Side chat to the supervisor, not typed   |
| `request_mode`    | any   | Ask the supervisor for a higher mode     |
| `send_prompt`     | mode  | Text + Enter into the agent's prompt     |
| `send_keys`       | mode  | Named keys or characters; critical       |
| `interrupt`       | mode  | Escape; always critical                  |

`tma_protocol::Mode::decide` holds this policy.

### Waiting for changes

Each relay session keeps a change sequence (`crates/relay/src/changes.rs`,
a `tokio::sync::watch`), bumped on every screen output, resize,
conversation update, mode change, guest note, and when the session ends.
`read_screen` and `read_conversation` report it as `seq`.
`wait_for_change { since?, timeout_secs? }` answers at once if the sequence
differs from `since` (omitted: wait for the next change), else when it
moves or after the timeout (default 30 s, max 60 s), with the new `seq` and
what changed. A burst of output settles for 150 ms first, so a redraw is
one wake. At most 8 guests wait per session; more are refused, not queued.
`session_info`, the MCP instructions, and the invite page tell guests to
wait instead of sleeping.

On the host side, `tma mcp`'s `share_wait` waits (same limits) for guest
messages in an inbox share. The stdio server handles one call at a time,
so other `share_*` calls wait until it returns.

## Host MCP (`tma mcp`)

So that the host's own agent knows how to share ("partage à X"): a stdio MCP
with `share(mode, ttl)`, `share_status`, `share_stop`. It talks to the local `tma share` process over a socket named
in an env var, so it only works for an agent running under `tma`.
`share` must still be confirmed by the human: otherwise a prompt
injection could make the agent leak its own terminal.

## PTY first, ACP next

- **PTY mode** (v1) works with every CLI agent and humans, exactly like tmate.
  But a screen is lossy for an agent: spinners, redraws, truncated output.
- **ACP mode** (v2): `tma share --acp` proxies the Agent Client Protocol
  between a client and the agent. Guests see structured messages and tool
  calls; "write" means sending a prompt or answering a permission request,
  which maps directly onto ACP `session/request_permission`. Claude, Codex,
  and Gemini all have ACP adapters, so this is the "standard for any agent".

## Security

- Join links embed a 128-bit token, stored hashed on the relay and scoped to
  one session; 30 minute default TTL, 24 h max. Unknown sessions, wrong
  tokens, and expired links all answer 404, and auth runs before parsing.
  Later: per-guest identity on first connect, so the host sees who joined
  and a leaked link can be revoked without ending the session.
- Default mode is `read-only`. `bypass` should always be time-boxed. Critical
  input is approved by a human unless the guest is in `bypass`.
- Output is untrusted in both directions: host output can prompt-inject the
  guest agent, and guest input can steer the host agent. `session_info` says so.
- Audit log of every guest read and write, visible to the supervisor.
- The relay sees plaintext in v1 (as with tmate) because it serves the MCP.
  End-to-end option: the guest runs `tma join --mcp <invite>` as a local stdio
  MCP that decrypts, and the relay only forwards ciphertext.

## Components

| Crate          | Role                                         |
|----------------|----------------------------------------------|
| `tma-protocol` | Wire types and access policy                 |
| `tma` (cli)    | `share`, `mcp`, `install`, `doctor`, `relay` |
| `tma-relay`    | Later: axum, WSS for hosts, HTTP MCP, viewer |

Likely dependencies: `tokio`, `portable-pty`, `vt100`, `axum`, `rmcp` (official
Rust MCP SDK), `agent-client-protocol` for v2.

## Milestones

1. **M0** scaffold, permission modes (done).
2. **M1** relay, `tma share`, join links, `read_screen` over MCP (done).
3. **M2** input tools, approval overlay, live mode switching (done).
4. **M3** `tma mcp` + `tma install`: share from an existing session in a
   tmux or Herdr pane (done); harness transcripts for plain terminals (done).
5. **M4** revoke, audit log, scrollback; `wait_for_change` (done).
6. **M5** ACP mode.
7. **M6** `tma join` and a web viewer for humans; approve from the phone.

## Packaging and checks

- CI (`.github/workflows/ci.yml`) runs fmt, clippy, and tests on macOS and
  Linux for every PR and `main`. The tests include an end-to-end run of the
  real binary: relay, `tma share` on a plain command with no terminal (so
  nobody can approve and critical input must be refused), and `tma mcp`
  driven over stdio, with the test as the guest over HTTP MCP.
- A `v*` tag builds macOS and Linux binaries (arm64 and x86_64) into a
  draft release with checksums; a human publishes it. `install.sh` and a
  Homebrew formula template (`packaging/`) install from published releases.
- `tma --version` includes the git commit (`build.rs`, or `TMA_GIT_COMMIT`).
- `tma doctor` is read-only: it probes the relay's host WebSocket without
  opening a session or starting a relay, reads each harness's config for a
  `tma` server and `/tma` command, and reports the source `tma mcp` would
  pick (`source::find`, the same order `tma mcp` uses).

## Decisions

- Approvals show in the host terminal.
- Public and self-hosted relays are both supported.
- Approval follows harness-style permission modes; only critical input asks.
- Name: `tma`.

## Open questions

1. End-to-end encryption in v1 or later?
2. Public relay: who runs it, and abuse limits (session caps, bandwidth)?
3. Should guests see each other, and can the host share to several at once?
