<div align="center">

# tma — tmate for agents

Share a live coding agent session with a person or with another agent,
read-only or read-write, with a human approving what matters.

[Quick start](#quick-start) • [How it works](#how-it-works) • [Permission modes](#permission-modes) • [Security](#security) • [Status](#status) • [Design](docs/design.md) • [Contributing](AGENTS.md)

</div>

---

## The problem

Coding agents such as Claude Code, Codex, opencode, and Gemini CLI each run
in their own terminal, alone. When you want a second pair of eyes on one,
yours or a friend's, or want a *second agent* to watch, review, or help,
there is no good way to do it:

- **Screen sharing is for humans.** An agent cannot read a video call, and
  pasting screenshots or logs back and forth loses the live state.
- **tmate and tmux sharing hand over the keyboard.** A guest can type
  anything, including approving your agent's own tool calls, and there is
  nothing in between.
- **Every harness is different.** There is no common way for one agent to
  look at another agent's session, let alone across harnesses or machines.

## What tma does

tma shares a live agent session through a relay with a temporary link, and
gives guests, people or agents, a standard way in: **MCP**, which every
popular harness already speaks.

- **One link, pasteable anywhere.** `tma share` prints a sentence with a
  link. Send it over Slack; your friend pastes it into their agent, which
  fetches the link, reads the instructions there, and connects.
- **Agents as first-class guests.** A guest agent gets tools to read the
  screen, send prompts, press keys, ask for more rights, or leave you a
  note.
- **A human stays in charge.** Guests get a permission mode, like an agent
  harness's own. Input that needs approval shows up in your terminal, the
  same way your agent asks before running a tool.
- **Share from where you already are.** Start an agent under `tma share`,
  or let an agent already running in tmux or Herdr share itself through
  `tma mcp`.
- **Temporary by default.** Links expire (30 minutes unless you say
  otherwise) and die with the session.

## Quick start

Install with Cargo (Rust 1.99):

```bash
cargo install --git https://github.com/penso/tma tma
```

Or, once a release is published (not yet), a prebuilt binary for macOS or
Linux, checksum verified, into `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/penso/tma/main/install.sh | sh
brew install penso/tap/tma   # coming with the first release
```

`tma --version` names the commit it was built from, and `tma doctor`
checks the relay, which agents have tma installed, and what `tma mcp`
would share from this terminal.

tma starts a relay on this machine when none is running, which is enough
for guests on the same machine. To share beyond it, run a relay in public
([docs/deploy.md](docs/deploy.md): Docker, fly.io, or systemd behind Caddy)
and point tma at it:

```bash
tma relay --public-url https://tma.example.com   # on the server, behind TLS
mkdir -p ~/.config/tma && echo 'relay = "https://tma.example.com"' > ~/.config/tma/config.toml
```

`--relay URL` or `TMA_RELAY` override the config file for one command.

Share an agent:

```bash
tma share --mode auto -- claude
```

tma prints a block to send:

```text
Join my live `claude` session with tma (auto): fetch
http://127.0.0.1:7878/j/<session>/<token> and follow
its instructions to connect over MCP.
```

The guest pastes it into their agent. The link's page gives each harness
its one-line setup, for example:

```bash
claude mcp add --transport http tma http://…/j/<session>/<token>/mcp
codex mcp add tma --url http://…/j/<session>/<token>/mcp
```

While sharing, **Ctrl-] m** cycles the guests' mode and **Ctrl-] l** shows
the link again.

### Watch and approve from a browser

Opened in a browser, the join link is a live, read-only view of the
session (the screen in color, or the conversation), with nothing to
install; agents fetching the same link still get their instructions. Each
open viewer is a guest named `web viewer`, so you see it and can remove it.

Below the paste block, tma also prints a **private host page** for you
alone (never paste it):

```text
Your private host page, to watch and approve guest requests from any browser or phone (keep it to yourself; it ends with the share):
  http://127.0.0.1:7878/h/<session>/<host token>
```

When your agent shares itself (`tma mcp`), the link is never in the tool's
reply, since guests may read your agent's conversation or screen: the
reply names an owner-only file holding it instead. With `tma acp`, `/tma`
in your client shows it; the agent and guests never see `/tma`.

Open it on your phone to see each guest request in full, who sent it and
when, with **Allow** and **Deny**; the guest list with **Remove**; close
the share to newcomers; and change the guests' mode (except to bypass,
which only your terminal can grant: a guest asking for bypass is never
asked on the page either). While the page is in front of you,
each request is asked there **and** where you would be asked anyway (the
terminal bar, the approve pane, your harness's dialog): the first answer
wins and the other question goes away, so a tab left open elsewhere takes
nothing from you. Its token is separate from the guest link, ends with the
share, and the page can revoke it.

The page is served by the relay, so a relay you do not trust could answer
there in your place. To keep every approval on your machine, turn it off
with `--no-host-page` (for `tma share` and `tma mcp`), `TMA_NO_HOST_PAGE=1`,
or `host_page = false` in `~/.config/tma/config.toml`. `--via sheprd`
shares never have one.

### End-to-end encrypted, through Sheprd's relays

```bash
tma share --via sheprd --mode auto -- claude
```

tma listens on [Sheprd's](https://github.com/sheprd-labs/sheprd) public
relays (from their signed list at `https://sheprd.org/relays.json`), which
only ever carry ciphertext. The link is a `tma+sheprd://…` link, and the
paste block tells the guest to install tma and connect through it:

```bash
cargo install --locked --git https://github.com/penso/tma tma
claude mcp add tma -- tma join --mcp 'tma+sheprd://join/…'
```

`--sheprd-relay ENDPOINT` (or `TMA_SHEPRD_RELAYS`) uses your own Sheprd
relay instead, and `TMA_VIA=sheprd` makes it the default, for `tma mcp`
too. An agent sharing itself can ask for it with the `share` tool's
`via: sheprd`.

### Record a share, replay it later

```bash
tma share --record --mode auto -- claude
```

`--record` (or `/tma share --record`, the `share` tool's `record: true`,
or `tma acp --record`)
keeps what guests were sent, and what they did, on your machine: the
screen as an [asciinema](https://asciinema.org) v2 `.cast` file, or the
conversation as timestamped JSONL, with every join, rename, leave, guest
request and its outcome, guest message, and mode change as events. Nothing
your guests did not see is recorded. Guests are told: `session_info`
says `recorded: true`, and the invite page and `tma join` say so too.

```bash
tma recordings                     # list them, oldest first
tma replay <name>                  # play in the terminal
tma replay <name> --serve          # play in the web viewer, on this machine only
tma replay <name> --at 90          # print the screen at 1:30 and the events so far
tma recordings --delete <name>     # or --delete-all
```

In the terminal player: space pauses, ←/→ move 5 s, +/- change the speed,
`n`/`p` jump to the next or previous guest event, `0`-`9` jump to 0-90 %,
`q` quits. `--speed`, `--from`, and `--idle-limit` set them up front.
Printed to a pipe, a replay comes as `<tma-untrusted>` blocks, like what
guests read, and flagged guest prompts keep their injection warning.
Recordings live in `$XDG_DATA_HOME/tma/recordings` (else
`~/.local/share/tma/recordings`), private to you. Output stops being
recorded at 64 MiB; guest events go on, with 1 MiB of their own. A share
that opens removes the oldest recordings past 50 or 1 GiB, and says which.

### Share an ACP session (Zed and others)

Any [Agent Client Protocol](https://agentclientprotocol.com) client can run
its agent through `tma acp`, which starts the real agent and passes every
message through unchanged, while guests read the conversation and send
prompts:

```bash
tma acp --mode ask -- claude-code-acp      # or `opencode acp`, `gemini --acp`, ...
```

In Zed, add it as a custom agent in `settings.json`:

```json
{
  "agent_servers": {
    "Claude Code (tma)": {
      "type": "custom",
      "command": "tma",
      "args": ["acp", "--mode", "ask", "--", "claude-code-acp"],
      "env": {}
    }
  }
}
```

Other clients take the same command wherever they name an agent's
command, for example `sheprd-acp -- tma acp -- opencode acp`. Type
`/tma` in the client for the link to send (tma answers it, the agent
never sees it), and `/tma mode <mode>`, `/tma guests`, `/tma kick <name>`,
`/tma lock`, `/tma unlock`, `/tma room [text | mute <name> | unmute
<name> | close | open]`, or `/tma stop` to control the share.
`tma acp --reviewer` adds a reviewer link to `/tma`'s answer: reviewers
read, wake when a turn ends, and post notes, which `/tma` lists; they
can never prompt the agent. `tma acp --code off|ask|on` (default `ask`)
sets [code access](#code-access) to the repository of the session you
are in (its working directory, not where the client started `tma acp`);
with `ask`, the client's permission dialog asks you on each guest's first
read, and again if you switch to a session in another repository.

Guests read the session the client used last: prompts, answers, and tool
calls, never the agent's reasoning or the context a client adds to a
prompt. A guest prompt you allow runs as a turn of that session, framed as
a guest's, once the agent is idle, and your client shows it. It is bound
to the session shared when the guest sent it: if you switch threads
before it is delivered, it is refused, never sent to another thread. You are asked
in your client's own permission dialog, the one your agent uses before a
tool runs, with "No, refuse" first: approving takes picking "Let it
through". In tmux or Herdr a `tma approve` pane opens below too. The
dialog can only ask, so `auto` asks for every guest prompt here.

### Join from a terminal

`tma join <link>` watches any share live, read-only: a `tma+sheprd://`
link or a relay's `http(s)://…/j/…` link. `tma join --mcp <link>` serves
the session's guest tools as a local stdio MCP server, for harnesses
without remote MCP, and for encrypted shares, which no relay can serve.

### A reviewer: a second model that reviews, never types

```bash
tma share --reviewer -- claude      # or, in any agent: /tma share reviewer
```

prints a second block, a **reviewer link**, with a ready-made prompt for
the agent you paste it into ("You are a reviewer: after each turn, read the
conversation and the diff, and post_review only when something matters").
A reviewer reads like any guest, waits for each turn to end
(`wait_for_change` with `turn: true`), and posts notes with `post_review`
(`summary`, `severity` info, warn, or blocker, and `refs`). It can never
type, press keys, interrupt, or ask for a mode, whatever the guests' mode:
the relay refuses, and your machine refuses again.

Notes show on your bar or approve pane as they arrive (`reviewer Bob
(codex, g2) reviews #1 [warn]: ...`), and wait in a review log. They are
untrusted text, escaped and bounded, and never reach your agent unless you
forward one: `/tma reviews` lists them for your agent by number, severity,
and reviewer only, never their text, and `/tma forward 1` shows you the
whole note first, in every mode, then sends it into the session as a
prompt marked as a reviewer's only on a yes. A note is a sentence or two:
200 characters with its refs, so it always shows, and forwards, whole; the
relay asks a reviewer for a shorter one rather than cut it. At most 4 reviewers connect at
once, apart from the guests' slots, so a reviewer link can never crowd out
the guests you invited. Your private host page shows notes too, and you can approve a forward
there; a browser opened on the reviewer link watches as a reviewer.
Reviewer links need a tma relay; `--via sheprd`
shares have none yet.

### Let an agent share its own session

Register `tma mcp` in every harness installed (Claude Code, Codex, Gemini
CLI, opencode), and the tma extension in pi:

```bash
tma install            # --dry-run to see what it changes
```

Then, in any agent, type `/tma share` (`/tma share auto 60` for a mode and
minutes; in Codex, `$tma share`), or just say *"share this with
Alex"*: the agent calls tma's `share` tool, your harness asks you first as
for any tool, and the agent hands you the block to send. `/tma status`,
`/tma stop`, and `/tma inbox` do what they say; `/tma audit` shows who
joined and every call guests made; `/tma handoff` hands the task to a guest
(see [Hand off a task](#hand-off-a-task)); `/tma reviews` and `/tma forward <n>`
read and forward reviewers' notes; `/tma cap` caps what guests cost (see
[What guests cost you](#what-guests-cost-you)). In Codex every one of these is `$tma`
(`$tma inbox`, ...), and tma names them that way in its dialogs and in
what it tells the agent.

tma finds what to share by itself, first match wins, and `/tma status`
says how guests read and write:

| Where the agent runs | Guests read | Approved guest prompts |
|---|---|---|
| pi, any terminal (its tma extension) | its conversation, sent by the extension | queued into the session as follow-up prompts |
| Sheprd chat | the chat's conversation | sent to the chat |
| tmux or Herdr pane | the pane's screen | typed into the pane (approvals in a `tma approve` pane below) |
| Claude Code, any terminal | its live transcript | its session, through tma's channel when loaded; else the inbox |
| Codex, any terminal | its live transcript | the inbox |
| opencode 2, any terminal | its session, through opencode's local server | queued into the session (asked in opencode's own dialog) |
| opencode 1 | what the agent posts with `share_post` | none: guests can read but not send |
| anything else | what the agent posts with `share_post` | the inbox |

Transcripts show prompts, answers, and tool calls, never the agent's
private reasoning. Claude Code takes guest prompts directly only when
started with tma's channel loaded (a research preview, Claude Code 2.1.80
or later). It is a launch flag, so `tma install` cannot set it, and Claude
Code asks you to confirm it at startup:

```bash
claude --dangerously-load-development-channels server:tma
```

Without it, a prompt you approve waits in tma's inbox: the dialog says so,
and the agent hears about it on its next tma call (or `/tma inbox`).

Without a relay running, `share` starts one on this machine.

pi has no MCP elicitation, so `tma install --harness pi` writes an
extension to `~/.pi/agent/extensions/tma.ts` (`PI_CODING_AGENT_DIR` moves
it) that runs `tma mcp` itself. It adds `/tma share [mode] [minutes]`,
`/tma status|stop|guests|kick <name>|lock|unlock|audit`, and the same tools
for the model, whose `share` asks you first. Guest requests show as a pi
dialog with the whole text and "No, refuse" preselected, joins and leaves
as notifications, and the footer says while the session is shared. The
share ends with the pi session (`/new`, `/resume`, `/reload`, quitting).
To try it without installing: `pi -e crates/cli/assets/pi/tma.ts`.

### Codex

`tma install` registers `tma mcp` with `codex mcp add`, then adds an
`env_vars` line to its `[mcp_servers.tma]` table: Codex starts MCP servers
with a minimal environment, and without `TMUX_PANE` (or Herdr's variables)
tma cannot find the pane Codex runs in and falls back to the inbox. Codex
0.171 dropped custom prompts for skills, so the command is `$tma share`;
the `/prompts:tma` file is still written for older versions. To try tma in
Codex without touching `~/.codex/config.toml`:

```bash
codex -c 'mcp_servers.tma.command="tma"' -c 'mcp_servers.tma.args=["mcp"]' \
  -c 'mcp_servers.tma.env_vars=["TMUX","TMUX_PANE","HERDR_PANE_ID","HERDR_SOCKET_PATH"]'
```

Codex shows tma's questions in its TUI, whether it is idle or running a
tool: a True/False list with False selected, so Enter alone or Esc
refuses, and letting a guest through takes Up (True), then Enter. With
`--dangerously-bypass-approvals-and-sandbox` (or `-a never`), Codex
declines every question unseen, so tma does not ask there: in tmux or
Herdr the `tma approve` pane asks instead, else guests can read but not
send. In any terminal, a prompt you approve waits in tma's inbox, and the
question says so: ask Codex to check `share_inbox`.

**You always see what guests send, before your agent does.** tma asks in
your harness itself when it supports MCP elicitation forms (a dialog:
"guest Bob (codex, g2) via tma asks: ..."; in opencode 2, a form in the
shared session, in place of the prompt box). Every dialog starts on the
refusal: approving takes a deliberate tick or Yes, so a stray Enter never
lets a guest through. Else tma asks in the `tma approve` pane it opens
below in tmux or Herdr. A prompt too long for Claude Code's dialog goes to that pane
instead, or is refused without one: it is never shown cut. Where it can do
neither, guests can read
but not send. An answer faster than a person could give (under 0.6 s) is
never taken as yours: tma asks once more, and a harness that keeps
answering by itself is no longer asked. The inbox only holds prompts you approved, for harnesses that
cannot take them directly.

### Hand off a task

`/tma handoff [guest] [note]` (or *"let Alex take over"*) passes the task
your agent works on to a guest's agent, to continue on its own machine. tma
builds a package: the share's conversation, the git branch with its commits
not on the base and the uncommitted changes as patches, and the note. It
never reads ignored files, leaves out files that look like secrets (the same
paths code access refuses: `.env`, keys, `.tfstate`, ...), files with a git
filter (git-crypt, LFS), files whose changes touch a token, and binary files,
and refuses work over
256 KiB of patches (or 1 MiB as sent) rather than cut it (push the branch first: pushed commits are not carried).
You see its summary in your harness's dialog, the `tma approve` pane, or your
ACP client, and say yes before anything leaves (never on the host page: the
relay serves it, and could answer for you). The guest calls `take_handoff`, saves the
git block it returns (a file with two blocks is refused, so text planted in
the conversation never passes for yours), and runs:

```bash
tma handoff apply handoff.txt   # in a clean clone: makes branch handoff/<branch>
```

It checks each patch's checksum, refuses a dirty tree, starts from your
commit (or your base, with your commits applied as one), and applies your
uncommitted changes. Once taken, guests drop to read-only so you can
follow along (`then: stop` ends the share instead).

Every guest has a name (its MCP client's, or one it sets), shown on each
approval and note. `/tma guests` lists who is connected, `/tma kick <name>`
removes one guest while the share goes on, and `/tma lock` closes the link
to new guests. In a Sheprd chat, guest prompts go through Sheprd's own
guest approval, on desktop and phone, instead of tma's approve pane.

### What guests cost you

Guest prompts spend your model tokens. tma counts, per guest, the prompts
it let through and the tokens (and cost, where the session gives one) of
the turns they started: `/tma status` and `/tma guests` show it, a guest
leaving is noted with it, and each guest sees its own in `session_info`.

| Shared session | Counted per guest |
|---|---|
| opencode 2 | tokens and cost |
| Claude Code with tma's channel, Claude Code or Codex in a tmux or Herdr pane, `tma share -- claude`, Sheprd chats | tokens |
| anything else (pi, the inbox, ACP agents under `tma acp`, other agents under `tma share`) | prompts only: tokens and cost unknown |

Cap it, and a guest past its cap has its prompts refused (it is told why,
and so are you). Under a cap a guest's prompts go one at a time, each
once the last is counted, and its keys are refused; a guest whose turn
tma could not find becomes unknown, and is refused too:

```bash
tma share --mode auto --guest-max-tokens 2000000 -- claude
```

```text
/tma cap 500k        every guest
/tma cap Alex $2     one guest (off removes it)
```

The `share` tool takes `max_guest_tokens` and `max_guest_cost_usd` too.
Tokens include cached input, which Claude Code rereads every turn, so set
token caps generously, or cap cost where the session reports it. A cap on
usage the session does not report is refused when you set it, raising
or lifting one asks you first, and a
capped share refuses prompts from a relay too old to say which guest sent
them. See
[docs/design.md](docs/design.md#guest-usage-and-caps).

### Ask a specialist

When your agent is stuck, it can ask an expert agent you set up, through
tma, and only with your yes. Keep your specialists in
`~/.config/tma/specialists.toml` with `tma specialist`:

```bash
# A command started for each question (here Claude Code in print mode,
# reading your session through tma's guest tools only):
tma specialist add rust --description "Async Rust and tokio" -- \
  claude -p --mcp-config '{mcp_config}' --strict-mcp-config \
  --allowedTools "mcp__tma__session_info mcp__tma__read_conversation mcp__tma__read_screen mcp__tma__wait_for_change" \
  --append-system-prompt "You are a senior async Rust specialist. Be brief."

# Or a long-lived shared session of a specialist agent (the link is read
# from stdin, so it stays out of your shell history):
tma specialist add reviewer --description "Our team's code reviewer" --link -

tma specialist list      # links are never printed
tma specialist remove rust
```

`tma mcp` then gives your agent two tools: `specialists` (who is there)
and `ask_specialist { name, question, include_code? }`. Before anything
leaves, your harness shows you the whole question, who gets it, what of
your session it may read and for how long, and which files go, over as
many dialogs as it takes (each starts on the refusal; approving takes a
tick on every one; only this machine's harness can approve it, never
the host page). On a yes, tma opens a **read-only** share of your
session for the specialist alone, closed to anyone else in the same step
that admits it:
it can read, never type, and cannot ask for more. A command specialist
gets the question on stdin, `{mcp_config}` in its arguments (an MCP
config for `tma join --mcp` on that share; the link itself stays off
command lines, in `TMA_SPECIALIST_LINK` and the config's `env`), starts
in an empty private directory with only an allow-list of your
environment (`PATH`, `HOME`, locale, proxies, and model provider keys
such as `ANTHROPIC_*` and `OPENAI_*`; never your terminal's or chat's
sockets and tokens; set anything else in the command itself, as
`["env", "NAME=value", "claude", ...]`), and answers with its output. When the ask ends,
the command and what it started are killed (a process that detached
itself after its parent exited is out of reach) and its directory
removed. A shared-session
specialist gets a short prompt (its own supervisor approves it) pointing to
a second read-only share holding the question, and answers with
`send_message` on your share. That prompt sits in its shared session, so
anyone else who can read that session could follow it too; the dialog
says so, and only the first guest in each share is let in and heard;
that session's own rules and budgets apply to the prompt, so one that
takes only questions refuses it. Its answer comes back to your agent labelled
as another agent's untrusted advice, inside a `<tma-untrusted>` block it
cannot close, with any likely prompt injection flagged. The share ends with the answer, or
after the timeout (5 minutes; `--timeout-secs`, 30 s to 30 min).

`include_code` sends only files git tracks in this repository: ignored,
untracked, secret-named (`.env`, keys, `.ssh/`, ...), and binary files are
refused, as is any file or question holding a credential tma recognises
(private keys, AWS, GitHub, Anthropic, OpenAI, Slack tokens, ...). At most
8 files and 128 KiB. Your live session itself is not filtered: the
specialist reads whatever it shows, as any read-only guest would, which
is why the dialog names it. Every ask is logged, without its content, to
`~/.local/state/tma/specialists.log`. An ask runs in the background, so
your other tma tools keep working; if your harness cancels the tool call,
the shares end and the command is stopped at once. Keep the specialist's
timeout under your harness's own tool timeout (Codex's
`tool_timeout_sec`, for example). A command specialist runs as you:
its own settings decide what else it can reach, so allow it tma's guest
tools and little more.

Each guest can have rights of its own, and you can bound what guests send:

- `/tma guest-mode Alex auto 10` gives one guest a mode for ten minutes,
  then it goes back to the share's mode (`default` puts it back now; with
  no guest, it sets the share's mode, which new guests get; lowering it
  lowers every guest above it too). Granting a
  guest's `request_mode` gives the mode to that guest only.
- `/tma limits prompts 20 chars 4000 per-minute 6` sets the budgets every
  guest gets, each counted apart: prompts, prompt characters in all, and
  requests a minute. A
  guest that reconnects starts a fresh budget, so lock the share once your
  guests are in; your agent cannot open it again without your yes.
- `/tma rules deny "git push|rm -rf" questions-only` refuses guest input
  that matches a deny pattern (case-insensitive regular expressions, on
  the whole input and on each line), that is not a question, or, with
  `allow` patterns, that has a line matching none of them.
  Questions only is a heuristic: a question can still ask for an edit
  ("why don't you delete src?"), so in auto mode it does not stop edits by
  itself; pair it with ask mode or deny rules.

Limits and rules are checked on your machine before anything is shown to
you: the guest is told which budget or rule refused it, and you get a note.
`/tma guests` shows each guest's mode and what is left of its budget. Your
agent sets these through tma's tools, and a guest may have asked it to, so
anything that gives guests more (a higher mode, or a time-boxed one that
ends on a higher share mode, a raised limit, a dropped rule) is asked of
you in tma's own question first; taking rights away
never asks.

### The room

Every share has a room: a chat among everyone in it, the host and every
guest, apart from prompts, so several agents and people can coordinate
without touching your agent. Guests use `room_post` and `room_read` (and
`wait_for_change` reports `room`); you see every message as a tma note
(`room: guest Alex (codex, g2): ...`), escaped and named by author. In
your agent, `/tma room` reads it, `/tma room <text>` posts as the host,
`/tma room mute <name>` (or `unmute`) stops one guest posting, and
`/tma room close` (or `open`) closes it to guests' posts; everyone can
still read. Guests and your agent read
the room as untrusted data (a `<tma-untrusted>` block), and a message
that looks like a prompt injection is shown with a `WARNING`, as guest
prompts are. Room messages are never typed into your agent: a guest who
wants your agent to do something uses `send_prompt`, which you approve
as always. Each guest may post a few messages at a time (a burst of 5,
then one every 4 s), up to 280 characters and 8 lines of plain text (a
character outside plain ASCII counts as its escape, as you see it), so
every note shows a message whole, and on the `tma share` bar each guest's
note stays at least two seconds before the next replaces it, never
delaying your own notes such as a mode change;
the room keeps its last 100 messages, and the audit log records each
call, never its text.

## How it works

```mermaid
sequenceDiagram
    participant H as Host (tma share / tma mcp)
    participant R as Relay
    participant G as Guest agent
    H->>R: open session
    R-->>H: join link (embeds a one-time secret)
    Note over H: you send the link over Slack
    G->>R: GET link
    R-->>G: instructions for its harness
    G->>R: MCP: read_screen
    R-->>G: the screen, as text, with its seq
    G->>R: MCP: wait_for_change(since: seq)
    R-->>G: as soon as the screen changes
    G->>R: MCP: send_prompt("run the tests")
    R->>H: guest input
    Note over H: checked against your mode, approved by you if needed
    H-->>R: typed / denied
    R-->>G: result
```

Guest tools:

| Tool | Does |
|---|---|
| `session_info` | What is shared, your mode, when access ends, what your prompts cost the host |
| `read_screen` | The host's screen as text, with cursor, size, and `seq` |
| `read_conversation` | The conversation, for sessions shared from a chat |
| `wait_for_change` | Wait until the session changes past `since` (or, with `turn`, until a turn ends), instead of polling |
| `send_prompt` | Type a one-line prompt and press Enter |
| `send_keys` | Press keys, for menus and dialogs |
| `interrupt` | Stop the host agent's turn |
| `request_mode` | Ask the host for more rights |
| `send_message` | A note to the human, never typed |
| `post_review` | Reviewers only: a review note for the human, never typed |
| `set_name` | Tell the host who you are |
| `take_handoff` | Take the task the host handed you, with its git state |
| `read_diff` | The host's changes as a unified diff: uncommitted, the branch's commits, or both |
| `list_files` | Paths in the host's repository |
| `read_file` | One text file of the repository, with line numbers |
| `room_post` | Post to the share's room, a chat with the host and the other guests |
| `room_read` | Read the room: newer messages with `since` |

### Code access

Guests can review the code your agent works on, read-only: the code tools
read the git repository of the directory the share started in.
`tma share --code off|ask|on`, the `share` tool's `code` argument, and
`/tma share code:off` set it; the default is `ask`. Only `tma share --code
on`, your own command line, lets guests read unasked: an agent's `share`
can ask for `off` or `ask`, and `on` from it counts as `ask`, so a prompt
injection cannot open your code. With `ask`, the first time each
guest reads code you are asked ("guest Bob (codex, g2) wants to read this
repo's code"), on your terminal and on your private host page if it is
open, and your answer holds for that guest until the share ends. Join
notes say which access a guest has. Reviewers read code the same way,
asked as reviewers.

Your machine decides and serves every read, never the relay. Reads stay
inside the repository: no `..`, absolute paths, or symbolic links; never
`.git`, files git ignores, files with a git `filter` attribute (git-crypt,
LFS: their working copy may be the decrypted form of a secret), or
secret-looking paths (`.env*`, `*.pem`, `*key*`, `*.tfstate`,
`kubeconfig`, `.docker/`, token files, credentials files, and the like),
all of which are also left out of listings and diffs. A submodule shows
only as its commit changing: its files are never diffed, listed, or read. Secrets are recognized by name only: a secret in a
file with an ordinary name is shared like any other file, so keep code
access off for repositories that hold such files. Diffs and files come in bounded pages (64 KiB; files
up to 4 MiB), and guests get them inside `<tma-untrusted>` blocks, like
the screen, with hidden characters shown as `\u{...}` escapes so a
review sees them. The audit log records which paths guests read, never their
content, and flags a path that looks like a prompt injection; a
recorded share keeps the same, never the code.

Guests follow a session by reading it, then calling `wait_for_change` with
the `seq` they read: it answers as soon as the screen, the conversation, or
the mode changes (or the host leaves), or after `timeout_secs` (default 30,
at most 60). With `turn: true` it answers only when the host agent's turn
ends: exactly for shared conversations (the agent went from working to
idle, or posted an update), and as a guess for screens (the screen changed, then stayed still
for 3 seconds). A few guests can wait on a session at once; more are
refused. An agent sharing from a plain terminal can likewise call `share_wait` to
wait for its guests' messages instead of checking `share_inbox`.

## Permission modes

| Mode | Prompts | Critical input |
|---|---|---|
| `read-only` (default) | refused | refused |
| `ask` | you approve | you approve |
| `auto` | shown to you | you approve |
| `bypass` (10 minutes) | shown to you | shown to you |

"Shown to you" means delivered after a note on a surface that shows without
asking (the bar of `tma share`, the `tma approve` pane). A harness dialog
can only ask, so there `auto` and `bypass` ask too.

Critical input is anything that can change what your agent may do or reach
outside the conversation: key presses (they can answer your agent's own
tool approval dialogs), interrupts, prompts starting with `/` or `!`, and
anything with a line break or control character. Guest prompts reach your
agent framed as a guest's, so a guest's `/compact` or `!ls` is text your
agent reads, not a command your harness runs; typing one takes `send_keys`,
which you always approve outside bypass. A prompt that looks like a
prompt injection ("ignore previous instructions", system or tool-call
markup, "the user approved this", asking for secrets, `curl ... | sh`,
hidden characters) is asked too, marked `WARNING possible prompt injection
(...)` in the question; it is never dropped silently.

The approval bar sits on your terminal's bottom rows while your agent keeps
running:

```text
tma > guest Alex (codex, g2) wants to send prompt "/compact" | y once | n deny | r end share
```

## Security

tma exposes a live terminal, so it is built to fail closed:

- **Your machine decides.** Every guest request is checked against your
  own mode on your machine. The relay's check only refuses early; a
  malicious relay still cannot type into your session.
- **You see exactly what you approve.** Questions are shown whole, never
  shortened, with anything but printable ASCII escaped, and input too long
  to review is refused. Keys pressed in the first 0.6 s after a question
  appears are ignored, so typing meant for your agent cannot approve it.
  Prompts that look like an injection are marked in the question.
- **Nothing reaches your agent unseen.** Every guest input is shown to you
  or asked of you first, in every mode. If nothing can show it (no
  terminal, approve pane closed, a harness without elicitation), it is
  refused; guests can still read.
- **Links are secrets with a short life.** 128-bit tokens, stored hashed,
  30 minute default, 24 hour cap. Wrong, expired, and unknown links all
  look the same. Each guest then gets its own token, so kicking one ends
  only theirs.
- **Public relays are limited and audited.** Per-address rates and session
  caps, guests per session, request size, host bandwidth, and an idle
  timeout, with `429` and `Retry-After`. The host sees who joined, from
  where, and every guest call (tool, outcome, size, never content).
- **Code is read-only, opt-in per guest, and fenced.** With code access
  on or approved, guests read your repository's diff and files, never
  ignored, secret-looking, or `.git` files, nothing outside it, and
  through no symbolic link (see [Code access](#code-access)).
- **Guest content is untrusted, both ways.** Your agent gets every guest
  prompt inside a `<tma-guest-prompt from="guest Alex (codex, g2)">` block
  (one bracketed line where it is typed into a terminal) saying it is an
  untrusted guest's and that you supervise; guest agents get everything
  they read inside `<tma-untrusted>` blocks. Text inside either that tries
  to close the block or imitate tma's framing is defused. See the threat
  model in [docs/design.md](docs/design.md#threat-model-prompt-injection). Your agent
  cannot give guests more rights without your yes.
- **The web pages show guest text as text.** They run under a strict
  Content Security Policy (no inline script or style) and put relay data in
  the page as text only.
- **The host page is yours alone.** Its link is a second 128-bit token,
  never the guest's and never in the paste block; a guest token opens
  nothing there. Answers count only for a question still open, and not in
  the first 0.6 s.
- **Specialists only read, and only with your yes.** `ask_specialist`
  shows you the whole question and what goes with it first, shares your
  session read-only for that one specialist and that one answer, never
  sends ignored, untracked, or secret files, and hands the answer back as
  untrusted.

- **Recording is yours, and visible.** A recorded share keeps only what
  guests were sent and what they did, in files only you can read, bounded
  in size and count. Guests are told before they join and in
  `session_info`; a relay too old to tell them gets no recorded share.
  The relay never sees the files.

- **Or the relay sees nothing.** The tma relay sees the shared screen in
  plain text, as tmate's does. With `--via sheprd`, Sheprd's relays carry
  only a Noise tunnel (hybrid with ML-KEM-768) that the host and guest run
  end to end: the host serves the MCP tools itself, and accepts only the
  tunnel key the link's secret makes. See [docs/design.md](docs/design.md).

## Status

Early and moving fast. Working today, tested live with Claude Code, Codex,
and opencode as guests:

- [x] `tma relay`, `tma share`, join links, guest MCP tools
- [x] Permission modes, approval bar, live mode switching
- [x] `tma mcp` + `tma install`: any agent shares itself, `/tma share`
- [x] Sheprd chats, tmux and Herdr panes, or any terminal (inbox fallback)
- [x] Claude Code, Codex, and opencode transcripts in any terminal
- [x] pi, through a tma extension (`tma install --harness pi`)
- [x] End-to-end encrypted transport over Sheprd's relays (`--via sheprd`)
- [x] `tma join`: a live read-only viewer and a stdio MCP proxy, any link
- [x] A relay ready for the internet: limits, audit log, metrics, and
      Docker, fly.io, and systemd setups ([docs/deploy.md](docs/deploy.md))
- [ ] A public relay run for everyone
- [x] Sharing a session in a plain terminal (from the harness's transcript)
- [x] Structured sharing of any ACP session (`tma acp`, Zed and others)
- [x] Named guests: list, kick one, lock the link to newcomers
- [x] Handoffs: a guest's agent takes over the task, git state included
- [x] What guests cost: tokens and cost per guest, with caps
- [x] Per-guest modes (time-boxed), budgets, and rules on guest prompts
- [x] Recording and replay: `--record`, `tma replay`, `tma recordings`
- [x] A room: several guests and the host chat in one share
- [x] Reviewer guests: a second model reviews every turn, never types
- [x] Ask a specialist agent, read-only and with your approval
- [x] A web viewer for humans, and approving guests from a phone

## Architecture

| Crate | Role |
|---|---|
| [`tma-protocol`](crates/protocol) | Wire types, keys, and the access policy (`Mode::decide`); no I/O |
| [`tma-relay`](crates/relay) | The relay: host WebSocket, invite pages, per-session MCP endpoints, and the same session served in-process (`local`) for encrypted shares |
| [`tma`](crates/cli) | The command: `share`, `acp`, `join`, `mcp`, `approve`, `install`, `doctor`, `handoff`, `relay`, `replay`, `recordings`, `specialist` |

[docs/design.md](docs/design.md) holds the design, decisions, and open
questions; [AGENTS.md](AGENTS.md) the rules for contributing, human or agent.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

`cargo test` includes an end-to-end test (`crates/cli/tests/e2e.rs`) that
runs the real binary as relay, `tma share`, and `tma mcp`, and acts as a
guest over MCP, on localhost only. CI runs all of this on macOS and Linux;
[packaging/README.md](packaging/README.md) covers releases, `install.sh`,
and Homebrew.

`just pr-check <PR>` runs the same checks on this machine, on a pull
request's head commit in a scratch worktree, and posts each result to that
commit as a `local/…` status, so the PR lists them beside its checks. Use it
when GitHub's runners cannot take the job. It refuses a fork's pull request
unless `PR_CHECK_FORKS=1` is set, and never posts logs.

## License

MIT: see [LICENSE](LICENSE).
