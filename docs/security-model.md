# Security model

Curlew is a monitoring UI and alerter for a small fleet on a private network. It has no login of its own: what
protects it is where it listens, a reverse proxy's sign-in when you add one, and agent tokens. This page says what
it trusts, what it listens on and calls, where its secrets live, and what someone who controls one of its inputs
can and cannot do. To report a vulnerability, see
[SECURITY.md](https://github.com/aggress/curlew/blob/main/SECURITY.md).

## Trust boundaries

| Boundary | Who is on the other side | Trusted for |
|---|---|---|
| `bind` (TCP, default `127.0.0.1:8080`) | Browsers, agents, scrapers on your network | Reading; writing only without `[sign_in]` |
| `[sign_in] socket` (Unix socket) | Your reverse proxy, after it signs someone in | `Remote-User`, which only the proxy sets |
| `[agents] admin_socket` (Unix socket, mode 0600) | `curlew token` run as Curlew's user | Making and revoking agent tokens |
| Metrics and logs backends | Prometheus or VictoriaMetrics, VictoriaLogs | Numbers and log lines, never instructions |
| Notification channels | Pushover, a webhook, Slack, a local MTA | Delivery only |
| `curlew.toml`, modules, rule files | Whoever can write Curlew's config folder | Everything: it is configuration |

## What it listens on

- **`bind`** serves the UI, the JSON API, `/metrics`, `/healthz` and the MCP endpoint `/mcp` over plain HTTP.
  Curlew has no TLS of its own: put it on loopback, a LAN or a tailnet, or behind a reverse proxy. Never on the
  public internet.
- **`[sign_in] socket`**, when set, is the only place writes are served (acknowledge, silence, pin, hide). Only the
  configured `user` may write there, and `bind` refuses every write. Give the socket's folder a group only the proxy
  is in.
- **`[agents] admin_socket`** answers `curlew token` and is mode 0600, so only Curlew's own user can reach it.

## Security defaults

- Binds to loopback. Reaching it from another machine is a choice you make in `bind`.
- Without `[sign_in]`, anyone who can reach `bind` can read and write. That fits one person on a private network
  and nothing larger.
- With `[agents] require_token = true` (it needs `[sign_in]`), every route on `bind` needs an agent token except
  `/healthz`, `/mcp` (which checks its own token), `/events/deploy` and `/units/capture` (each with its own token).
- Agent tokens are stored only as SHA-256 hashes, can be limited to some entities, can expire, and are rate-limited
  in backend queries per minute. A token is shown once, when it is made.
- A write from another site's page is refused: a browser's `Sec-Fetch-Site` must be `same-origin` or `none`.
- Every response carries `Content-Security-Policy: script-src 'self'; object-src 'none'; base-uri 'none';
  frame-ancestors 'none'`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff` and a strict referrer policy.
- Pushover acknowledge links carry a single-use token that lapses after 300 seconds.
- `/healthz` is always open and names the release, commit, schema step and the time of the last poll pass, nothing
  more.
- Backend calls time out after 10 seconds, and each pass issues at most `[poll] max_queries_per_pass` queries.

## Where secrets live

Pushover tokens and users, the deploy token, and backend credentials are read from a file named by an environment
variable ending `_FILE` (for example `CURLEW_PUSHOVER_APP_TOKEN_FILE`), such as a systemd credential, readable only
by Curlew's user. `CURLEW_METRICS_AUTH` must be a file. Backend credentials never go in a URL. Agent and push
tokens are kept only as SHA-256 hashes.

The SQLite database in `data_dir` holds alert state, events, silences, pins, token hashes and the notification
outbox. It holds no metrics, logs or traces.

## What it calls and runs

- The metrics backend's Prometheus HTTP API (`/api/v1/query`, `query_range`, `series`, `metadata`) and, when
  configured, VictoriaLogs' `/select/logsql/query`.
- Pushover's API, a webhook URL and a Slack incoming webhook, when configured.
- `[notifications.email] command` as an argv with no shell, the message on stdin.
- `journalctl` on its own host, for a failed unit's journal when unit capture is set up.

## What an attacker who controls an input can and cannot do

**A backend, or a program whose metrics or logs it stores.** Every label, value and log line is data. It can make
Curlew show wrong numbers and raise or hold alerts, because judging those numbers is Curlew's job. It cannot run
code or script in a viewer's browser: templates autoescape, the page's embedded JSON escapes `<`, and the CSP allows
only Curlew's own scripts. It cannot clear an alert by going silent: a data gap holds an alert, never resolves it.
A slow or huge answer costs one query of the pass's budget and times out after 10 seconds.

**An agent with a token.** It reads what its token's entities allow, within its query budget, and nothing else.
`/mcp` answers only peers on a loopback, private-LAN or tailnet (100.64.0.0/10) address, so a leaked token is no use
from elsewhere. It
cannot write: acknowledging and silencing are for people. Alert text and log lines it receives are untrusted, and
the MCP server's instructions tell it so.

**A host that pushes unit-capture records.** It needs its own push token, may push only for itself, and its records
are redacted (secret-named keys, URL credentials and query strings, bearer and basic credentials, PEM blocks)
before they are stored.

**Anyone who reaches `bind` without `[sign_in]`.** They can read every page and write (acknowledge, silence, pin).
Use `[sign_in]` when more than one person or any untrusted device can reach Curlew.

**Anyone who can write Curlew's config or database.** They control Curlew. Keep `/etc/curlew` and `data_dir`
owned by root and Curlew's user.

## Unsafe code

Curlew forbids `unsafe` crate-wide (`unsafe_code = "forbid"` in Cargo.toml). Its dependencies are checked by
`cargo deny` and `cargo audit` in CI, and every parser of untrusted input has a fuzz target in `fuzz/`.
