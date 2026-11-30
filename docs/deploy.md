# Running a public relay

`duet relay` is one static binary with no state on disk: sessions live in
its memory and end when it stops. This page covers running one on the
internet, with TLS in front, limits, logs, and metrics. Nothing here deploys
anything: pick the option you want and run it yourself.

## What must be true

- **TLS in front.** The relay speaks plain HTTP. Join links are bearer
  secrets, so guests and hosts must reach it over `https://`, through a proxy
  that terminates TLS (Caddy, fly.io, nginx...). The proxy must pass
  WebSockets through: the host connects to `/host` with one.
- **`--public-url`** (`DUET_PUBLIC_URL`) set to the URL people use, such as
  `https://duet.example.com`, so invite pages give out the right MCP link
  rather than whatever `Host` header a request carried.
- **One instance.** Hosts and their guests must reach the same process. Do
  not load-balance across several relays.
- **The real client address.** Limits and the audit log work per client
  address. Behind a proxy every request comes from the proxy, so name the
  header it sets with `--client-ip-header` (`DUET_CLIENT_IP_HEADER`):
  `x-forwarded-for` (the last entry is used) or `fly-client-ip`. Only do it
  when clients cannot reach the relay except through that proxy, for
  example with the relay listening on `127.0.0.1`: otherwise anyone can
  forge the header and dodge the limits.
- **No URLs in access logs.** Join links carry their secret in the path. The
  relay never logs paths or tokens; keep your proxy's access log off, or
  drop the URI from it.

## Options

### Docker

```bash
docker build -t duet-relay --build-arg DUET_GIT_COMMIT=$(git rev-parse --short=12 HEAD) .
docker run --rm -p 127.0.0.1:7878:7878 \
  -e DUET_PUBLIC_URL=https://duet.example.com \
  -e DUET_CLIENT_IP_HEADER=x-forwarded-for \
  duet-relay
```

The image holds only the `duet` binary (static, musl), runs as an
unprivileged user, and listens on port 7878. Every flag below also reads an
environment variable, so configuration is all `-e`.

### fly.io

[`deploy/fly.toml`](../deploy/fly.toml) runs the image on one machine with
TLS, a health check on `/healthz`, and metrics for Fly's scraper. From the
repository root:

```bash
fly launch --no-deploy --copy-config -c deploy/fly.toml   # choose an app name
# edit DUET_PUBLIC_URL in deploy/fly.toml to https://<app>.fly.dev
fly deploy -c deploy/fly.toml --dockerfile Dockerfile
fly scale count 1 -c deploy/fly.toml
```

Fly's proxy sets `Fly-Client-IP`, and clients cannot reach the machine
around it, so the config trusts that header.

### A Linux server with systemd and Caddy

```bash
cargo build --release -p duet
sudo install -m 0755 target/release/duet /usr/local/bin/duet
sudo cp deploy/duet-relay.service /etc/systemd/system/
sudo systemctl edit duet-relay        # Environment=DUET_PUBLIC_URL=https://your.domain
sudo systemctl enable --now duet-relay
```

[`deploy/duet-relay.service`](../deploy/duet-relay.service) listens on
`127.0.0.1:7878` only, as a dynamic user with a locked-down sandbox.
[`deploy/Caddyfile`](../deploy/Caddyfile) puts Caddy in front: replace the
domain, and Caddy gets a certificate and proxies WebSockets by itself.

## Pointing duet at it

Hosts choose a relay with, from first to last:

1. `--relay https://duet.example.com` on `duet share` or `duet mcp`;
2. the `DUET_RELAY` environment variable;
3. `relay` in `~/.config/duet/config.toml` (or `$XDG_CONFIG_HOME/duet/`):

   ```toml
   relay = "https://duet.example.com"
   ```

4. otherwise `http://127.0.0.1:7878`, a relay on this machine that duet
   starts when nothing answers there. duet shares there only once that
   relay proves it holds the user's owner key
   (`~/.local/state/duet/owner/relay.key`),
   so another account's process on the port gets nothing. A relay started
   there by hand, or by an older duet, cannot prove it: stop it, or name it
   with `--relay http://127.0.0.1:7878` to use it as chosen.

`duet install --relay https://duet.example.com` also stores it as `DUET_RELAY`
in each harness's `duet mcp` registration. Guests need nothing: their join
link names the relay.

## Limits

Every limit has a flag and an environment variable; the defaults suit a
small public relay. Refusals are `429 Too Many Requests` with a
`Retry-After` header. A share that is full (or locked by its host) refuses a
new guest's `initialize` with a JSON-RPC error instead.

| Flag | Env | Default | Limits |
|---|---|---|---|
| `--max-sessions` | `DUET_MAX_SESSIONS` | 1000 | live sessions on the relay |
| `--max-sessions-per-ip` | `DUET_MAX_SESSIONS_PER_IP` | 10 | live sessions per address |
| `--sessions-per-minute` | `DUET_SESSIONS_PER_MINUTE` | 20 | sessions an address opens per minute |
| `--guest-calls-per-minute` | `DUET_GUEST_CALLS_PER_MINUTE` | 600 | guest requests per address per minute |
| `--max-guests` | `DUET_MAX_GUESTS` | 16 | guests connected to a session; reviewers have 4 more slots of their own |
| `--max-body-bytes` | `DUET_MAX_BODY_BYTES` | 65536 | size of a guest request (`413` beyond) |
| `--host-bytes-per-sec` | `DUET_HOST_BYTES_PER_SEC` | 262144 | host output per session, 4 s of burst |
| `--idle-timeout-minutes` | `DUET_IDLE_TIMEOUT_MINUTES` | 30 | quiet time before a session ends |
| `--max-screen-mib` | `DUET_MAX_SCREEN_MIB` | 256 | memory all sessions' screens hold together |

Notes:

- An "address" is one IPv4 address or one IPv6 /64, for the per-address
  limits. Guests are counted by their own MCP session, so two guests behind
  one NAT are two guests; a full share makes room by dropping a guest idle
  for five minutes, and its host is told that guest left.
- Rates allow a minute's worth of requests in a burst, then refill evenly.
- Guest rates apply before a link is checked, so wrong links are limited
  too and a refusal says nothing about whether a session exists.
- A host that streams faster than its allowance is not cut off: the relay
  reads it more slowly, and TCP slows the host down.
- Idle means no host output and no guest call. The host is told why the
  session ended.
- A session's screen takes about 5 MiB at the largest size (400x200,
  counting the alternate screen), 0.3 MiB at 120x40; the relay keeps no
  scrollback. A share whose screen would go past `--max-screen-mib` is
  refused like a full relay, and a resize past it keeps the old size. The
  default leaves half of the fly.io template's 512 MB for the rest; lower
  it, or `--max-sessions`, on a smaller machine.
- Unchanged hard limits: links live at most 24 hours, screens are at most
  400x200, frames at most 1 MiB, and eight guest requests per session wait
  on the host at once.

## Audit log

For each session the relay records who joined and every guest tool call:
the tool, its outcome (ok, refused or failed, invalid), and the request and
response sizes. Never what a guest read or typed, and never a token.

- The **host** receives each entry over its WebSocket and keeps the last
  500. In `duet mcp`, the `share_audit` tool (`/duet audit`) shows them.
  Joins and turned-away guests also show as notes in the approval bar or
  the `duet approve` pane.
- The **relay** logs each entry at `info` under the `duet_relay::audit`
  target, with the session id, guest id, and address.
  `RUST_LOG=duet_relay=info` turns it on (the Docker image, fly config, and
  systemd unit do).

Each entry names the guest as the host knows it (its id, such as `g2`, its
name, and its MCP client) and the address it called from. A guest joins
with its MCP `initialize`; fetching the invite page is not a join, so link
previews in Slack and similar do not count.

## Health and metrics

- `GET /healthz` answers `ok` on the public port, for load balancers.
- `--metrics-listen 127.0.0.1:9091` serves Prometheus metrics at `/metrics`
  on a separate address; keep it private. Metrics are relay-wide counters:
  live and opened sessions, idle closes, guest calls, host bytes, and
  refusals by reason. They never name a session, guest, or address.
