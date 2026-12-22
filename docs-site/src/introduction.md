# Introduction

Curlew is monitoring and alerting for a handful of hosts and services. It reads the Prometheus (or VictoriaMetrics)
and VictoriaLogs you already run, decides what is wrong, says so in a sentence with a number, and pages your phone
through Pushover. It is one Rust binary with a SQLite file beside it.

```
backends (Prometheus or VictoriaMetrics, VictoriaLogs)
        │  HTTP, every 30 s
        ▼
curlew ── poller ──► in-memory snapshot ──► web UI (server-rendered, inline SVG charts) and MCP
        │
        └──────────► SQLite (alert state, events, silences, tokens, notification outbox)
                        │
                        ▼
                   Pushover, webhook, Slack, email
```

## What it does

- **Entities, not dashboards.** Hosts and services are found from label values (`instance`, `service`). Each gets
  one page with a small fixed set of panels: nothing to configure, nothing to drag.
- **Alerts that behave.** Threshold and SLO burn-rate rules run on the data's own clock: pending, firing,
  acknowledged, resolved. A data gap never clears an alert, and low traffic holds a pending alert instead of firing
  or resolving it.
- **A feed, not a wall of badges.** The home page says what happened, newest first: "web1 is running hot
  (71.0 °C)".
- **Silence and acknowledge from your phone.** A Pushover message carries a one-tap acknowledge link.
- **Read-only answers for AI agents.** An MCP endpoint lets a coding agent investigate through Curlew, with its own
  token and query budget, instead of logging in to a production host.

## What it is not

It stores no metrics, logs or traces, builds no dashboards, has no plugins, and is not for the public internet or a
large fleet. The [README](https://github.com/aggress/curlew#status-and-non-goals) lists what to use instead.

Start with [Getting started](getting-started.md).
