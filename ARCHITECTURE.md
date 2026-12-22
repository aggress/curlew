# Curlew — Architecture Spec

How Curlew is built and why: the code layout and process model first, then the pinned decisions (D1–D16) and the
design behind each part. The decisions change only by a recorded decision.

## Layout and process model

One crate, one binary (`src/main.rs`), no unsafe code. The modules:

| Module | What it does |
|---|---|
| `config` | `curlew.toml`, modules and rule files: parse, defaults, validation |
| `discover` | Hosts and services from label values |
| `prom`, `logs` | Clients for the Prometheus HTTP API and VictoriaLogs |
| `poller` | The evaluation pass: queries, the data clock, alerts, events, outbox delivery, pruning |
| `alert`, `burn` | The alert state machine; multiwindow SLO burn rates |
| `catalog`, `pins` | The fixed panel catalog per entity kind; panels a person pins |
| `cache` | The in-memory snapshot the UI and the tools read |
| `db` | SQLite: alert state and events, silences, tokens, pins, the notification outbox |
| `narrate` | Feed and notification sentences |
| `pushover`, `notify` | Pushover; webhook, Slack and email |
| `web`, `chart` | The axum server, Tera templates and inline SVG charts |
| `mcp`, `agents` | The read-only MCP endpoint; agent tokens and the admin socket |
| `report`, `capture` | Services' status reports; failed systemd units' journals |
| `doctor` | The `curlew doctor` checks |
| `relay`, `backup` | `curlew relay` (alerts to their owners through a messenger command) and `curlew backup` |

`curlew run` is one tokio process. At start it binds `bind` (so a second copy stops before touching anything),
opens the database, starts the admin socket, runs one discovery and one poll pass so the first page has data, then
runs these side by side:

- the poll loop: one pass per `[poll] cadence`; each pass refreshes discovery when due, queries the backends within
  `max_queries_per_pass`, steps every alert, writes the snapshot, delivers due outbox messages and prunes old rows;
- a watchdog that raises `curlew_backend_stale` when the pass loop itself stalls;
- the web server on `bind`, and on the `[sign_in]` socket when one is set.

SIGTERM checkpoints the database and exits. Templates, CSS, JS, fonts and the panel catalog are compiled into the
binary; it needs nothing beside its config and its data folder at run time.

## 0. What Curlew actually is

Not a stateless reader over HTTP APIs. Curlew is a **small stateful evaluation engine with a web front end**:

```
backends (Prometheus / VictoriaLogs / Tempo or VictoriaTraces)
        │  HTTP APIs
        ▼
┌──────────────────────── Curlew (one Rust binary) ────────────────────────┐
│ discovery ──► poller ──► cache (memory + SQLite) ──► web UI             │
│   (entities)   (cadence)    └──► alert engine (state machine) ─► notify │
└──────────────────────────────────────────────────────────────────────────┘
```

The **background poller is the core of the product**. The web UI mostly reads the cache; only deep-zoom, raw series requests outside the cached range, and drill-down (logs/traces) hit backends directly. If this layer doesn't exist, neither the sub-second UI, the SLO maths, nor restart-surviving alert state can exist.

## 1. Pinned decisions

Carried from the proposal (2026-09-18): new front end (not a Perses shell); Prometheus for metrics in phase 0/1 (VictoriaMetrics later, behind the same boundary); Pushover primary alert channel; Apache 2.0 (since December 2026, MIT OR Apache-2.0); name Curlew; single admin login; no owned storage; no panel grid.

Fixed in this spec (2026-09-19):

| # | Decision |
|---|---|
| D1 | Core = discovery + poller + cache. UI reads cache. Poll cadence default 30 s, configurable. |
| D2 | UI = server-rendered shell + server-generated SVG sparklines + one batched JSON series endpoint per entity page + ~~**uPlot** (~45 KB, vendored, no build step) for full charts~~ **SVG-only charts (D11, 2026-09-20)**. The time scrubber operates **client-side** on the already-fetched range; leaving the range triggers one fetch. No htmx for chart interaction. |
| D3 | Mobile access = **Tailscale/Headscale mesh + LAN only**. UI is never exposed publicly; no public TLS termination. Pushover deep links point at the mesh IP and use signed single-use tokens. |
| D4 | Testing = in-repo **docker-compose fixtures** (Prometheus + VictoriaLogs + Tempo, seeded from recorded fixture data) run by CI. No dependency on the live fleet in the dev loop. |
| D5 | Silences + one-tap ack **moved up into phase 1**. An unsilenceable pager is not shippable. Exception: a rule may opt out with `silence = "never"`; see §4.1. |
| D6 | Phase 1 success criterion (testable): the operator performs daily ops on Curlew from a phone (check status, ack, silence, one drill-down) for two consecutive weeks without opening Grafana. |
| D7 | Design language is codified in `docs/DESIGN.md` (tokens extracted from the design's HTML mock-up). Theme follows the OS with manual override — both themes first-class (supersedes "dark by default"). Fonts: IBM Plex Sans/Mono **self-hosted**, no CDN. `docs/DESIGN.md` is the canonical reference for layout, feed grammar and the time model. |
| D8 | The feed is the home and the differentiator: feed items are narrated prose, rendered from one structured event + template source that also feeds Pushover messages and deep-link landing lines. Phase 1 event classes: threshold firing/resolved, deploy, entity stale, backend stale. |
| D9 | Deploy events are real data with a source, not free: per-host watched JSONL + `curlew event deploy …` CLI, in phase 1. Powers feed items, chart deploy lines, and phase-3 profile diff. Transport is `POST /events/deploy`. Secondary source (2026-09-25): a change in a catalog-named timestamp or `build_info` series is read as a deploy event (D13); the POST stays primary. |
| D10 | The demo's ASCII chart mode is dropped; SVG only. (superseded in detail by D11). |
| D11 | **uPlot is removed (2026-09-20, supersedes the uPlot half of D2).** Every chart and sparkline is inline SVG in the DESIGN §2 grammar: Rust emits the first-paint SVG (sparklines are the same function with axes off); ~100 lines of client JS re-render entity charts from the embedded JSON as the scrubber moves. Reasons: the design has one time control and no pan/zoom, series are server-downsampled to ≤ 150 points, CSS-variable SVG switches theme for free (D7) where canvas needed a rebuild, SVG is assertable in tests and snapshots, and it removes ~50 KB and a version-specific library from a small build model's context. **Revisit trigger:** a chart that genuinely needs > ~2 000 points or pan/zoom (possible with Phase 2 log/trace views) — then re-evaluate uPlot behind the same `Panel` data shape. |
| D12 | **Services without a listener (2026-09-25).** Every service has an **ingress** — `scrape` (default) \| `relay` \| `push` — that decides which clock and which liveness signal Curlew trusts (§2.1, §4.1). Curlew never reads an application's own socket or protocol; a listener-less service reaches the backend through a host-local relay (node_exporter textfile) or a push, and meets the relay contract below. |
| D14 | **Liveness and relay gaps are built-in rules (2026-09-25).** For a service with an `alive` expression, Curlew synthesises one rule per service (like `curlew_backend_stale`): `alive = 0` fires it at `page` severity with no user rule, the entity is `down`, and the `reason` label fills the sentence ("scorer is down (socket refused)"). A relay gap (produced-at past the grace, D12) fires a second synthetic rule at the service's `stale_severity` (`page` \| `warn` \| `none`, default `warn`). Both travel through `alert::step`: `for`, ack (one primary per screen), silence, repeat, one notification per transition. `stale_severity` decides only whether a gap notifies; it never resolves or clears anything (§4.1 gap policy). |
| D15 | **Agents read Curlew, never production (2026-09-28).** An agent that needs to understand or troubleshoot a service (for example a coding agent's session building a service, which may not touch the production host) does it through Curlew: a read-only MCP endpoint (`/mcp`, Streamable HTTP, official Rust SDK `rmcp`) with task-shaped tools that return a narrated summary plus data, the queries they ran and a UI link; a bearer token per agent (managed with `curlew token add\|list\|revoke\|rotate` over a root-only admin socket), a per-token query budget separate from the poller's, an audit row per call, and log text marked untrusted. No write tools: ack and silence stay human. Phase 1 is `curl` against today's JSON endpoints with a skill doc. Design and build order: `docs/AGENT_INTERFACE.md`. |
| D16 | **Curlew stays generic: service-specific configuration lives only in modules (2026-09-29).** Curlew's code knows concepts (entity, rule, event, scheduled run, facts, units, jobs, SLO, panel), never a service. Everything specific to one service is a declarative module, `modules_dir/<service>.toml` (`[module]`, `[service]`, `[[slos]]`, `[[rules]]`): data, never code (no plugins), owned and generated by the service's own repo, merged at load with errors naming the file, checked by `doctor`. Services report their own runs and state through the documented contract `docs/contracts/status-report-1.md` (status/1, a JSON log line; D12 holds). Design: `docs/SERVICE_MODULES.md`. |
| D17 | **A service may be known by its systemd units alone (2026-11-06).** A module (D16) whose `[service]` names its `host` and `[service.units]` is a service on that host even when nothing it runs carries the `service` label: it is seen while its units' `node_systemd_unit_state` series are, and its liveness is the module's `alive` PromQL over the unit state (D14). The identity contract (§2.1) is unchanged for everything with series; series always win (discovery warns that the module's `host` should go). It renders as an ordinary service, kind `units`, with no charts until it exports metrics. Design: `docs/SERVICE_MODULES.md` §10. |
| D13 | **Events from timestamp-valued series (2026-09-25).** The catalog / `[[services]]` names a `*_timestamp_seconds` series as an **event source** with an event class and a status expression. Each pass, a changed value becomes one event stored at *that value's* time (not detection time), deduplicated on `(entity, source, value)` in SQLite — restart-safe, no history kept in Curlew. New feed class **`run`** (finished ok / failed at stage / crashed); deploy is one event source of this kind (D9). |

## 2. Entity model and identity contract

Everything keys on entities. Two kinds: **host** and **service**. A service may be a child of a host (when knowable) or standalone.

### 2.1 Identity contract (phase-0 gate)

- Prometheus label `service` (or `job` for uninstrumented scrapes) names the service; `instance` / `host.name` names the host.
- OTel `service.name` resource attribute is the same string in logs and traces.
- Host name is the short hostname, identical in node_exporter `instance` parsing and OTel `host.name`.
- The OTel Collector config pins these via relabel rules and lives in this repo (`deploy/collector/`), versioned.
- *A service without a listener is still a service (D12).* Each service has an **ingress**
  (`scrape | relay | push`, default `scrape`), declared per service in `curlew.toml`
  (`[[services]]`: `name`, `profile`, `ingress`, `produced_at`, `alive`), with catalog defaults
  per ingress. A **relayed** service meets the relay contract: (1) atomic writes (temp + rename)
  that always happen, a failed probe included; (2) `service` label from the source; (3) a
  `*_generated_timestamp_seconds` produced-at gauge; (4) a `*_up{reason}` liveness gauge from a
  real probe of the service; (5) timestamps as `*_timestamp_seconds` values in Unix seconds.
  Curlew never reads an application's own socket or protocol. `curlew doctor` checks the
  contract per service, and fails a service with no scrape target of its own declared `scrape`.
- **Contract test (phase-0 exit gate, also a Curlew subcommand `curlew doctor`):** assert that the set of `service` label values in Prometheus equals the set of `service.name` attributes in VictoriaLogs and the trace backend. Report mismatches; fail non-zero on CI fixture.

Consequences of the contract:

- Discovery is pure backend reads: `label_values(service, {})` etc., refreshed every 15 min (configurable), cached in SQLite with first-seen/last-seen timestamps.
- Entity silence: an entity whose telemetry stops is marked **stale** after a configurable grace (default 10 min), kept in the database indefinitely (hidden from the main list after 7 days), and its alerts go stale — they do **not** auto-resolve.
- Unknown metrics that don't map to the catalog land in a visible "uncategorised" section on the entity page, never silently dropped.

### 2.2 View auto-generation: curated catalog, not inference

Metric panels are driven by a **versioned metric catalog** (TOML in repo, overridable per deployment): `name pattern → panel type, unit, expected metric type (counter/histogram/gauge/native histogram), aggregation, key labels, top-N dimension`.

Rules:

- Cross-check against Prometheus `/api/v1/metadata` where available; mismatch degrades the panel to a plain line chart, never crashes.
- Every label-dimensioned panel renders **top-N (default 8) + "other"**, N configurable.
- Catalog ships with two mapping sets: OBI-emitted names and SDK/semconv names (they differ). Semconv churn is handled by editing a file, not by changing code.
- The demo's six UI principles remain the product model, but **compare** and **questions** are explicitly phase 4+ / exploratory and are not in the phase 1–2 commitment.

## 3. Poller and cache

A single sequential tokio task (no overlapping evaluations) per concern:

- **Discovery refresh** (15 min): entity sets, label inventory.
- **Evaluation pass** (30 s default): for each entity, compute latest values, trend, SLO error-burn rates (phase 2), and status `ok | degraded | down | stale`; for each configured threshold/SLO alert, advance the alert state machine (§4).
- **Writes**: in-memory cache (Arc-swap) for the UI; SQLite for restart-durable state (alert states, entity history summaries, last-evaluated timestamps, ack tokens, silences).

Query discipline:

- One evaluation pass issues a **bounded, batched set of PromQL queries** (recording-style expressions per entity, one `query_range` per panel expression with a shared step). Target: < 30 queries per pass for a 3-host fleet; hard config cap with a warning log.
- `step` derived from panel type: 30 s–1 m for sparklines, `max_data_points`-style downsampling applied server-side before the UI ever sees points.
- UI requests outside the cached window (`/api/entities/{id}/series?from=&to=`) go to the backend directly, with the same batching and a per-endpoint rate limit.
- Backend health: each backend's freshness (newest sample timestamp) is tracked and surfaced in the UI header and drives the stale policy below.

## 4. Alert engine

### 4.1 State machine

```
absent ──cond true──► pending ──for_duration elapses──► firing
                        │                                 │
                        └──cond false─────────────────────► resolved (notify)
firing ──ack────────────► firing (acked) ──cond false──► resolved (notify)
```

- States: `absent, pending, firing, acked, resolved`. Persistence: current state per alert instance in SQLite (`alert_states`), append-only history in `alert_events`.
- `for_duration`: thresholds 2 min default; ratio SLOs burn in sloth's four window pairs (1 h/5 m above 14.4, 6 h/30 m above 6, 1 d/2 h above 3, 3 d/6 h above 1; `docs/SLO_RATIO.md` §3).
- **Clock source**: evaluation advances on the entity's **produced-at** timestamp, not wall clock: the newest scrape of its own target (`scrape`), the value of its generated-timestamp gauge (`relay`), or the newest sample timestamp (`push`). A relay that keeps serving an old file is a data gap, not fresh data; the entity is `stale` when produced-at is older than the grace, whether or not its series still exist (D12). Wall-clock drift between hosts never creates phantom gaps. `last_evaluated_at` (wall) stored for staleness of the engine itself.
- **Data-gap policy (non-negotiable):**
  - A data gap **never resolves or clears** a pending/firing alert.
  - Synthetic alert `curlew_backend_stale` fires when any backend's newest sample is older than X (default 5 min); also fires when Curlew's own evaluation loop stalls.
  - Synthetic alert `curlew_query_budget` (warn, entity `curlew`) fires when a pass needs 99% or more of `max_queries_per_pass` (demand counts what the cap skipped): "Curlew's query budget is 99% used: a pass needs 159 of 160 queries". It resolves when demand drops below.
  - UI shows entity status `stale`, never green, during a gap.
- **Restart reconciliation:** on boot, for each persisted `firing`/`acked` alert, re-evaluate against current data; if recovered, emit the missed resolve notification. `pending` alerts keep counting from the persisted timestamp.
- **The one-sample contract:** an alert expression returns exactly one sample per entity in both states: a positive value when breaching, a non-positive value (usually 0) when healthy. Use `bool` on comparisons and `or vector(0)` after `absent()`. An empty result is a data gap and holds the current state. When several rows belong to one entity (one per mountpoint, stage, …) the value is their **max** — a rule is true when any of its series breaches — and the deciding row's labels can name it in the sentence (`{{stage}}`). `curlew doctor` fails a rule instance that returns no sample (a warning instead when the rule says `gap = "hold"`: its input is absent by design at times) and reports how many rows decide (the earlier "> 1 row fails" predated max semantics).
- **Flap guard:** minimum-sample-count check (`sum(rate(<total>[window]))` < N, default 20 requests) holds the alert in `pending`/`absent` instead of firing. Plus standard grouping per service, and a repeat-notification interval (default: re-notify unacked firing alerts every 4 h).
- **Ack semantics:** one-tap ack (Pushover deep link or UI) marks `acked`, suppresses repeat notifications until resolve or until the repeat interval, whichever the operator prefers (config: `on_ack = "suppress" | "continue"`). A rule marked `silence = "never"` cannot be silenced: the web form refuses it, a wildcard silence skips it, and an ack records but never holds its repeats. A rule with `renotify = "on_display_change"` (off by default) sends a fresh push when its display value changes while firing or acked; a data gap is not a change, and the value from before the gap is kept for the comparison. Use it only with a count or step display (a continuous one pages on every change).

### 4.2 Delivery and deep links

- Pushover first (primary), then webhook, Slack, email (phase 2). Per-alert and per-entity routing in config.
- **Severities and quiet windows.** Severity is `page | warn | info`. `info` is Pushover priority −1, may use its own Pushover application (`info_app_token`), never repeats, is never a primary action and never changes an entity's status. Routes key on rule id, then entity, then `severity:<sev>`. A route's `quiet` window (`from`/`to` local time, IANA `tz`) applies to `info` only: a held notification is queued to the window's end, never dropped — a dropped page is the failure this design exists to prevent. The one-tap ack and repeat semantics are unchanged.
- Deep links: `https://<tailscale-host>/alerts/{id}/ack?token=…` — the token is a random 128-bit, single-use, 5-minute-TTL value, stored in SQLite as its SHA-256 hash at notification time. No credentials in links. The ack endpoint requires mesh/LAN source; public requests get 403.
- **Grouping.** Messages due together for one entity go out as one message when they share kind (firing/repeat vs resolved), severity class (info never groups with page/warn) and routed channels. The title is the worst sentence plus "and N more", the body lists every sentence, the priority is the highest, and the one deep link acks exactly the alerts listed.
- Pushover quota: per-account since 2026-05-01 (10k messages/mo free individual). Fine; the notifier logs daily usage.

### 4.3 SLO objects (phase 2)

- **Window SLOs.** A scheduled service's promise is counted in days, not requests: *the run finishes ok before a deadline (local time) on at least N of the last M days* (for example 07:00 Europe/London, 29 of 30 trading days; failed or partial = bad). Declared as `[[slos]]` in `curlew.toml` (sloth has no window SLI, so these are not YAML), evaluated from the run events (D13) kept 40 days and backfilled once from Prometheus history; a day with no readable status, or before the first recorded run, is not counted. Out of budget fires a built-in rule at the SLO's severity.

- **Ratio SLOs** are `[[ratio_slos]]` entries in the service's module (D16), with sloth-style `errors`/`total` queries; no YAML, no SLO editor in the UI. Design: `docs/SLO_RATIO.md`.
- Burn-rate maths is Curlew's own (`src/burn.rs`, about 40 lines with golden tests); no `slokit` dependency.
- One alert group per SLO ("you will exhaust your error budget in N hours") with the four workbook windows underneath, not four separate pages.

## 5. Web UI

### 5.1 Stack

- axum + tokio; Tera (or Askama) for the shell; SQLite (WAL, r2d2 pool, separate writer for alert state); `sqlx`-style migrations.
- Static assets vendored at build time (~250 lines of app JS for theme, scrub track and SVG chart re-render; the built-in look's fonts, Instrument Sans and JetBrains Mono as latin woff2; no chart library (D11); no build step, no npm in the repo). Full design tokens, chart grammar and the review checklist live in `docs/DESIGN.md` — it is the acceptance bar for every UI change.
- Theme follows the OS, manual override, both themes designed; one column mobile, 2–3 desktop.
- An optional theme kit (`[ui] theme_dir`: kit.css, kit-theme.js, kit.js, fonts, birds, read at start) replaces the built-in look at run time, so one binary serves both.

### 5.2 Pages and the time cursor

- **Triage feed (home):** narrated prose items per DESIGN.md §4 — threshold firing/resolved, **deploy** (D9), entity stale, backend stale (phase 1), **run** (finished ok / failed at stage / crashed, read from timestamp-valued series and placed at the series' value, not at detection — D13); SLO burn and log-pattern/anomaly items in phase 2. Capped, grouped, resolved collapsed. Each item deep-links to the entity at that moment (`?at=`).
- **Entity page (service or host):** per DESIGN.md §5 — breadcrumb, one card that matters (SLO objective card with the only primary action, Acknowledge), layers (overview · logs · traces · profile), labelled drill-down buttons.
- **Time model:** one cursor in the URL plus two ranges (span ≈6 h for charts, window 15 m/1 h/6 h for logs/traces/profile), per DESIGN.md §3. The sticky 24 h scrub track shows the precomputed burn band + deploy ticks; scrubbing re-renders the SVG charts client-side from the embedded series and only fetches when leaving the loaded span. There is no pan/zoom; the scrubber and the window toggle are the only time controls (D11).
- **Drill-down (phase 2, gated on §2.1 contract test):** chart point → LogsQL predicate (`service` + window, level filter only for error-rate failures); chart point → trace search (`service.name` + duration bucket, via Tempo API — accept the experimental risk, boundary is swap-able); trace → profile is **time-bucketed only** (span-level join doesn't exist for eBPF profiles) and documented as such.

### 5.3 Auth

Single admin login (session cookie, Argon2id). Everything else is mesh/LAN network-level trust per D3. Deep-link tokens as above.

### 5.4 Agent interface (D15)

Agents use `/mcp` with a per-agent bearer token (`cwa_…`, stored as its SHA-256, managed by the running service over a 0600 Unix socket, `[agents] admin_socket`); the UI's `/api/*` stays token-free on the mesh (D3). Read-only tools, per-token query budget, audit log, untrusted-text envelope. See `docs/AGENT_INTERFACE.md`.

## 6. Configuration

- `curlew.toml` (single file): backend URLs + auth, discovery label contract, poll cadence, cache TTLs, alert routing, top-N, retention. Env overrides (`CURLEW_*`) and a few CLI flags.
- `catalog.toml` metric catalog (shipped default + user override).
- `curlew doctor` subcommand: connectivity, identity contract, BTF presence on the host doctor runs on (run it on each host to check that host), backend freshness. This is also the phase-0 gate tool.
- State in SQLite (WAL). Migrations versioned in-repo.

## 7. Failure-mode table (design requirements)

| Failure | Behaviour |
|---|---|
| Metrics backend down | Alerts never clear; `curlew_backend_stale` fires; UI header red; entities `stale` |
| Log/trace backend down | Entity page sections show unavailable; metrics/SLO unaffected |
| Curlew restart | Reconcile §4.1; discovery cache rebuilds in < 1 min; no duplicate pages (dedupe by state transition timestamp) |
| Low-traffic service | Min-sample guard holds fast-burn alerts |
| High cardinality label | Top-N + "other"; hard cap on series per panel (default 50) |
| NTP drift on a host | Data-timestamp clock source (§4.1) makes drift invisible |
| Relay stops writing (timer dead, writer hung, disk read-only) | produced-at ages → entity `stale` with "last produced HH:MM"; alerts hold (D12); the relay-gap rule notifies at the service's `stale_severity` (D14) |
| Listener-less service down, relay healthy | `alive = 0` → built-in liveness rule fires (page), entity `down`, sentence from `reason`; no user rule required (D14) |
| Host down | host stale; its relayed services inherit `stale` (unknown is not down) |
| Pushover rate limit / down | Queue in SQLite, retry with backoff, webhook fallback if configured |

## 8. Phases (revised)

**Phase 0 — fleet infra (operator deploys, repo ships config).** OTel Collector + OBI on logs-1 and the build machine; **Pi: no eBPF on stock Pi OS kernels (no BTF) — Pi gets node_exporter + SDK/textfile metrics, revisit with a BTF kernel later**; Prometheus stays; VictoriaLogs + Tempo (not VictoriaTraces yet — it is v0.9.x with an experimental Tempo API and a 0.x breaking-change history; Tempo is the fallback and the safer primary at our scale) in docker. Identity contract pinned in collector relabeling. Exit gate: `curlew doctor` contract test green.

**Phase 1 — Curlew MVP (this is the build).**
- Discovery + poller + cache (§2.1, §3) — the first code artifact.
- Deploy event source: per-host JSONL + `curlew event deploy …` CLI (D9); events feed the feed, chart deploy lines and entity descriptions.
- Host + service views from the catalog, narrated triage feed (threshold + deploy + stale items, D8), time cursor + 24 h scrub track, SVG charts (D11); design tokens/fonts per D7.
- Threshold alerting with the full state machine: `for_duration`, SQLite persistence, restart reconciliation, data-gap policy, min-sample guard, **silences, one-tap ack, Pushover delivery + deep links** (D5).
- 90-day `alert_events` retention + nightly prune; backend health in the UI; self-metrics; `curlew doctor`.
- Testing: burn-rate/threshold/state-machine as pure functions with golden tests against SRE-workbook numbers; docker-compose fixtures (D4); HTML snapshot tests for generated views.
- Exit: D6 — two weeks of phone-only daily ops.

**Phase 2 — SLOs and drill-down.** ratio-SLO burn-rate alerts, SLO objects, error-budget views, silences refinements; log + trace drill-down (gated on contract test); Slack/email/webhook channels; compare-now-vs-yesterday for key series.

**Phase 3 — profiles.** Pyroscope 2.0 + eBPF profiler; flame graphs and profile diff in the service view; time-bucketed trace→profile link.

**Phase 4 — assistant and release.** Investigation loop (local llama-server or Anthropic API), transcript attached to alert, human in the loop, no auto-remediation; Perses spec export; compare and questions UI (the two deferred principles); public repo + docs + one-line install; trademark search (UK IPO / USPTO).

## 9. Test strategy

- Unit: alert maths and state machine as pure functions; golden tests with SRE-workbook worked examples; catalog mapping tests.
- Integration: docker-compose fixture (Prometheus 3 + VictoriaLogs + Tempo) seeded with a recorded, deterministic dataset in `fixtures/` (generated once from a synthetic workload, not from the live fleet). `wiremock` for Pushover.
- Snapshot: HTML of one service page and one host page per catalog version, so catalog edits are diffable in review.
- E2e smoke: boot Curlew against the fixture, drive one page and one alert transition over HTTP in CI.
- Live check (manual, not CI): `curlew doctor` against the real fleet before each deploy.
- **The fake is honest (D4 restated).** `tests/fake_backend.py` evaluates a PromQL subset over its own inventory of real metric names and **refuses** anything else with HTTP 422. It never recognises a Curlew query string or returns a canned value; the real-Prometheus job proves rule expressions, the fake proves plumbing. Never re-add a canned answer to make a test pass.

## 10. Open items

1. Pi BTF kernel: try `rpi-btf-kernel`-style builds on a spare SD card in phase 0; non-blocking.
2. VictoriaTraces vs Tempo final choice: re-check at phase 2 start (if VT has hit 1.0 with a stable Tempo API, swap behind the existing boundary).
3. ~~slokit~~: not used; the burn maths is vendored.
4. Trademark search before phase 4 public release (not a build blocker).
5. ~~Exact uPlot config for the scrubber/linked-views pattern~~ Closed by D11 (2026-09-20): SVG charts re-render on scrub; the demo's `svgChart` is the reference implementation.
