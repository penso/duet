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
    R-->>H: session id, read + write invites
    Note over H: prints invites and MCP snippets
    G->>R: MCP connect with invite token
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
2. It prints an invite for the chosen mode, plus ready-to-paste
   MCP setup, for example
   `claude mcp add --transport http tma https://relay/s/<id>/mcp --header "Authorization: Bearer <token>"`.
3. The relay serves that MCP endpoint only while the session lives: it is
   created on the fly and torn down on expiry or revoke.
4. Input that the guest's mode does not allow outright shows up as an approval
   prompt in the host's terminal, the same shape as agent tool approvals.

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

Shown in the host terminal as an overlay at the bottom row, with the agent
kept running behind it:

```
codex-bot wants to send keys "1⏎" (critical: answers a dialog)
[y] once  [a] auto for 10 min  [n] deny  [r] revoke guest
```

Several pending requests queue; the guest's MCP call blocks until answered or
times out (denied).

## Guest MCP tools

| Tool              | Role  | Notes                                    |
|-------------------|-------|------------------------------------------|
| `session_info`    | any   | Role, expiry, what is allowed            |
| `read_screen`     | any   | Rendered text grid + cursor (vt100)      |
| `read_scrollback` | any   | Last N lines                             |
| `wait_for_change` | any   | Long poll since a sequence number        |
| `send_message`    | any   | Side chat to the supervisor, not typed   |
| `request_mode`    | any   | Ask the supervisor for a higher mode     |
| `send_prompt`     | mode  | Text + Enter into the agent's prompt     |
| `send_keys`       | mode  | Raw keys; always critical                |
| `interrupt`       | mode  | Escape / Ctrl-C; always critical         |

`tma_protocol::Mode::decide` holds this policy.

## Host MCP (`tma mcp`)

So that the host's own agent knows how to share ("partage à X"): a stdio MCP
with `share_create(role, ttl, label)`, `share_list`, `share_revoke`,
`share_status`. It talks to the local `tma share` process over a socket named
in an env var, so it only works for an agent running under `tma`.
`share_create` must still be confirmed by the human: otherwise a prompt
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

- Tokens: 256-bit random, stored hashed on the relay, scoped to one session and
  role, 30 minute default TTL, revocable. Invite codes are one-shot and exchange
  for a guest-bound token, so a reused leaked link is detected.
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
| `tma` (cli)    | `share`, `join`, `mcp`, `relay` commands     |
| `tma-relay`    | Later: axum, WSS for hosts, HTTP MCP, viewer |

Likely dependencies: `tokio`, `portable-pty`, `vt100`, `axum`, `rmcp` (official
Rust MCP SDK), `agent-client-protocol` for v2.

## Milestones

1. **M0** scaffold, permission modes (done).
2. **M1** local relay, `tma share`, read-only `read_screen` over MCP.
3. **M2** input tools, approval overlay, live mode switching.
4. **M3** invites, TTL, revoke, audit log.
5. **M4** host MCP (`tma mcp`).
6. **M5** ACP mode.
7. **M6** web viewer for humans; approve from the phone.

## Decisions

- Approvals show in the host terminal.
- Public and self-hosted relays are both supported.
- Approval follows harness-style permission modes; only critical input asks.
- Name: `tma`.

## Open questions

1. End-to-end encryption in v1 or later?
2. Public relay: who runs it, and abuse limits (session caps, bandwidth)?
3. Should guests see each other, and can the host share to several at once?
