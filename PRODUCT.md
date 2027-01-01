# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users

- **Operators of a small fleet:** homelab owners and small teams running a handful of hosts and a few services. The product is meant for others in the same situation, so nothing in it may be specific to one service (ARCHITECTURE D16).
- **The job:** know whether anything needs action, then find out what changed and why. They do this on a phone and at a desk about equally. The phone is used for alerts and quick checks, the desk for investigation.
- **Agents:** coding agents working on a service (e.g. the agent session that builds a service) read Curlew through its read-only MCP tools (D15) instead of asking the operator to paste output.

## Product Purpose

Curlew is one small binary that watches a fleet through an existing Prometheus-compatible backend (and VictoriaLogs for logs). It turns metrics into alerts that read as sentences with a number ("web-1 is running hot (71.0 °C)"), sends them by Pushover, and offers a mobile-first web UI that answers "is anything wrong, since when, what changed?". Success is that every alert either gets acted on or has a named cause, and that the operator never needs Grafana or a terminal to answer a routine question.

## Positioning

- **Not a dashboard builder:** no panel grid, no plugins, and no storage of its own for metrics. Opinionated views are generated from what the backend already has.
- **Generic core:**
  - Service-specific knowledge lives in declarative modules that the service's own repo ships (`modules_dir/<service>.toml`): rules, units, SLOs, known log patterns, the status-report source.
  - Services report their own runs and state through a documented contract (`docs/contracts/status-report-1.md`); Curlew never connects to them (D12).
- **Agent-readable:** the same facts the UI shows are served to agents with untrusted text fenced, under per-token budgets and audit.

## Operating Context

- **Deployment:**
  - Curlew runs on a Raspberry Pi 4 as a systemd service (prom-1).
  - Prometheus runs there too; VictoriaLogs and an OpenTelemetry collector run on logs-1, a production server the operator controls tightly.
  - The UI is reached over the LAN and Tailscale (plain HTTP today).
- **Workflow:**
  - Alerts arrive by Pushover.
  - The feed and entity pages show the cause; logs, runs and units explain it.
  - The operator acks or silences in the UI.
  - Agents query `/mcp` with `cwa_` bearer tokens.

## Capabilities and Constraints

- **Capabilities:**
  - Alert state machine (pending, firing, acked, resolved), where a data gap never resolves an alert.
  - Silences and quiet hours; window SLOs, optionally judged by the service's own verdict.
  - Deploy, reboot and kernel events.
  - Log patterns with "new since deploy" and known-pattern tags.
  - systemd units and timers.
  - The `doctor` self-check.
  - MCP tools for agents.
- **Technical constraints:** Rust, single binary, no runtime dependencies. Server-rendered HTML with plain ES5 JavaScript (no framework, no build, no chart library). SQLite for its own state. Self-hosted fonts.
- **Rule:** the design (`ARCHITECTURE.md` decisions, `docs/DESIGN.md` tokens) changes only by a decision recorded there.
- **Undecided:** an optional external model for deeper explanations, off by default if ever built.

## Brand Commitments

- **Name:** Curlew. The logo is the "02 badge" mark, with the "10" lockup in the nav (2026-09-26).
- **Governing words** (DESIGN.md): lightweight, simple, beautiful.
- **Voice:** feed lines and notifications are sentences with a number, never a bare metric name.

## Evidence on Hand

Real data from a small fleet (three hosts and one service) through prom-1's Prometheus and logs-1's VictoriaLogs. There are no external users, testimonials or adoption figures yet, and none may be invented.

## Product Principles

1. Generic core, service knowledge in modules: nothing in the code names a service.
2. Every alert is worth acting on, or carries a named cause.
3. Sentences with a number over metric names, on screen, in notifications and for agents.
4. Observe without owning: read existing backends, never connect to the services, never hold metrics.
5. Phone and desk are equal: a check on the phone and an investigation at the desk both work without compromise.

## Accessibility & Inclusion

No formal standard. Everything must be clearly legible on a phone in both themes; chart axes are a known weak spot (2026-09-30 to 10-02 fixes).
