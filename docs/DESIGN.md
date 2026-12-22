# Curlew — Design Language

Status: canonical · 2026-09-19 (ASCII chart mode dropped; the demo's `CHART_MODE='ascii'` stays demo-only)
Reference implementation: the original HTML demo (self-contained, zero-dependency). Where this doc and the demo disagree, this doc wins and the demo is a fixture to update.

Three words govern every choice: **lightweight, simple, beautiful.**

## 1. Tokens

Now the tokens are the look's (the built-in `assets/plain/plain.css`, or a theme kit's `kit.css` from `[ui] theme_dir`): **Paper** by
default (today's values below, renamed to the kit's names: `--muted` → `--ink-2`, `--sel` → `--recessed`,
`--control` → `--control-line`, `--font` → `--font-sans`, `--mono` → `--font-mono`) and, with a kit, its other looks
in its theme menu; `assets/app.css` uses tokens only, with Curlew's own `--rail` and `--warn-text`. The mark is
`#2563EB`; a 4 px top bar in `--app-colour`. The values below are the earlier record.

Before the kit's tokens: single source of truth, in `assets/app.css` (`:root`). Extracted from the demo.

### Colour

These are the theme kit's tokens,
shared by every app that uses the kit; Curlew's own is the accent. Light and dark only: graphite went with the kit.

```css
:root {
  --bg: #FFFFFF;     --surface: #F7F6F3;   --ink: #151517;
  --muted: #57565D;  --line: #E3E1DB;      --rail: #FFFFFF;
  --accent: #2457D6; --sel: #EDECE7;    --control: #76746E;   /* control borders, 3:1 */
  --good: #186E45;   --warn: #8D5307;      --bad: #B4302C;   --ghost: #94928D;
  --warn-text: #8D5307;
}
:root[data-theme="dark"] {   /* and the OS's dark, unless the toggle chose light */
  --bg: #0F1211;     --surface: #171B19;   --ink: #EFF3F1;
  --muted: #9EA8A3;  --line: #29302C;      --rail: #0F1211;
  --accent: #89B3FF; --sel: #202623;    --control: #75807A;
  --good: #5BC791;   --warn: #EBB252;      --bad: #F17974;   --ghost: #6C7671;
  --warn-text: #EBB252;
}
```

Rules:

- **Theme follows the OS** (`prefers-color-scheme`), overridable with a manual toggle, remembered per browser, at the top right of every page and size. Its icon is the light/dark circle (the same in every app that uses the kit). The toggle cycles light → dark (navy) → graphite (a neutral near-black alternate dark, 2026-10-02) → light. Every theme is first-class and must be designed, not inverted. (Supersedes "dark mode by default".)
- **Contrast:** in every theme, text tokens clear 4.5:1 on the backgrounds they sit on (`--ink` and `--muted` on bg, surface, rail and sel; `--good`, `--warn-text` and `--bad` on bg and surface only: status words never sit on the rail or a selected row). Amber words use `--warn-text`; `--warn` is for shapes, which need 3:1. The UI suite checks this.
- Only four semantic colours carry meaning: `--good`, `--warn`, `--bad`, plus `--ghost` for compare/neutral. `--accent` is for interaction (links, focus, the primary series), never for status.
- No other saturated colours exist in the app. No gradients, no rainbow multi-series palettes — multiple series differ by shade and by a highlight-on-tap rule, not by hue.

### Type

- **The stacks: Instrument Sans, then JetBrains Mono, with the system fonts behind them.** Curlew serves a latin woff2 of each (OFL; 61 KB, `font-display: swap`), so a phone draws them rather than its system font. To fit them in the 150 KB budget the comments in app.js and app.css were cut down (chosen over raising the budget).
- Body 15 px / line-height 1.45. `font-variant-numeric: tabular-nums` on everything numeric. Mono at 12–12.5 px for logs, span names, queries, and chart axes.
- Type scale: 12 (meta), 13 (secondary copy, buttons), 15 (body), 16 (card value), 22 (headline/stat), 18 (question). Nothing else.
- Radii are 6 px (controls, menu rows, counts) and 8 px (cards, the menu, the search box).

### Shape and space

- 4 px base grid. Cards: 12 px radius, 14/16 px padding, 1 px `--line` border, flat `--surface`. Buttons: 8 px radius; buttons, inputs, selects, the search box, "+ Add a metric" and the picker search take a 1 px `--control` border (3:1 against `--bg` and `--surface`); buttons step to `--line` while pressed and dim to 60 % with their action in progress ("Acknowledging…") while disabled; the search box, the metric picker search and the New silence fields are 16 px below 900 px, so a phone does not zoom on focus. Chips: 999 px. Feed bars: 3 px radius.
- **No `box-shadow` anywhere.** Depth is borders and background steps (`--bg` → `--surface` → `--rail`).
- Layout: `grid-template-rows: auto 1fr auto` (header / main / scrubber); 360 px rail + stage from 900 px; two-column chart grid from 1180 px; single column below. Sticky scrubber at the bottom with `env(safe-area-inset-bottom)` padding. Mobile: the rail becomes a tab, one panel visible at a time; the Feed tab hides the scrubber, since nothing there scrubs; a cursor set off live still shows as the feed's "at" and the moment in the rows' own form ("at Fri 06:48 GMT"), and End returns to live. The track's last 12 px are live, as a finger rarely lands on the very end.

### Logo

- The mark is the 02 head badge (`docs/media/curlew-logo.svg`), chosen 2026-09-26. It uses ONE colouring on both themes: disc `#2457D6` (light `--accent`), bird `#FFFFFF`, eye `#2457D6`. The dark-theme accent is deliberately not used (dark variant V1). It is the favicon (`/assets/favicon.svg`) and a 28 px mark at the top left of the header, followed by the name. The 10 lockup (badge + wordmark, the wordmark in `--ink`) is for the README and docs, not the app.
- **Top bar:** a 2 px accent line; the bird and "Curlew" link home; behind `[sign_in]`, with a theme kit, a chevron opens the kit's app menu for the signed-in domain (arrow keys, Escape); tabs Fleet, the entity on its page, Alerts with its count, Catalog, the current one underlined in the accent; the signed-in user; the theme icon, unboxed. A phone keeps the bird (no wordmark), Alerts, Catalog, a search icon that shows the search row (hidden by default on a phone) and the theme, and a slim time panel with no hint line; its bottom bar (icon over label, current in the accent) has Feed, Hosts, Services, Jobs and the entity. The release, commit and schema sit in the footer only.

### Motion

- Transitions only on state change, ≤ 150 ms (hover, selected, status colour). No load-in animations, no animated chart draws. `prefers-reduced-motion: reduce` disables all of it. The app looks alive because the data moves when you scrub — never because pixels do.

## 2. Chart grammar

Every chart, every page, obeys the same marks. Implement once in Rust (first paint and sparklines) and once in the client (re-render on scrub), from the same mark table. There is no chart library (ARCHITECTURE D11, 2026-09-20); the demo's `svgChart` is the reference for the client side.

| Mark | Style | Meaning |
|---|---|---|
| Series line | `--accent` 1.75 px; area fill at 8 % opacity | the metric |
| Series line (breach) | recoloured `--bad` / `--warn` / `--good` | value outside objective |
| Objective | dashed `--line`, labelled "objective 800 ms" | the SLO threshold |
| Threshold | dashed line; its label names the number ("comfort line 68.0 °C") at the left edge, clear of the live cursor; a y label it would touch is dropped (2026-10-02) | the limit a rule fires at |
| Deploy | dashed `--warn` 1.5 px; its label in the time row at the tick's foot, so the top of the plot holds only the axis value; of two labels that would touch the later stays (each tick names itself on hover), and a start or end time a label touches is left out | a deploy event landed; on a host, a reboot or kernel change ("reboot", "kernel 7.0.0-34"). The legend item ("deploy", or "change" on a host) shows only when the chart has one |
| Compare ghost | dashed `--ghost` 1.5 px | same window, previous day |
| Cursor | solid `--ink`, 60 % opacity, dot at the value | the time cursor |
| Axes | 12 px mono, `--ink`, drawn at the chart's real width so it renders at 12 px on a phone; max/min inside the plot at its left edge over a `--surface` halo (no gutter), in `--ink`; times bottom in `--muted` | nothing else |
| Scale | Gauges (°C, %, rates, latency) fit their data and threshold, padded 10 %, never narrower than 5 % of the top or 1 unit, never below 0 for non-negative data; sizes, counts and budget durations (B…TB, no unit, min) read from 0 | a line that only looks flat because the axis starts at 0 |

Card anatomy: `h2` title (muted, 14 px) + current value (right, 16 px, semibold, semantic colour) + chart (height 120 px). One metric per card: a per-device host chart (disk write) is a card per device, "disk write · nvme1n1", each on its own scale (catalog `split`). A chart the query budget left out keeps its card, value "—", with one muted centred sentence in place of the chart: "Not drawn this pass: Curlew's 160 queries per pass were all used. `curlew doctor` shows where they went." (a pass at 99% of the budget also warns, ARCHITECTURE §4). One key above the chart grid (now, deploy/change when any chart has one, yesterday) instead of a legend per card ("now" is each chart's line, drawn in its status colour when the card is toned); a lines panel keeps its legend of labels.

**Sparklines**: the home/feed and list contexts use ≤ 100-point inline SVG sparklines generated in Rust, same palette, no axes.

## 3. The time model — one cursor, two ranges

- **Cursor**: one instant, in the URL (`?at=`), shared by every layer.
- **Span** (chart range): ~6 h around the cursor; charts draw the series over it.
- **Window** (detail range): 15 m / 1 h / 6 h, one global toggle, applies to logs, patterns, trace lists, flame graphs.
- Copy always names both, because the demo proves users need it: "Patterns in the 15 min before 14:35", "Traces ending before 14:35", "CPU flame graph, 5 min ending 14:35".
- **The scrubber is the one control**: sticky 44 px track, full 24 h, showing the 24 h health band (each alert's firing time: page `--bad`, warn `--warn`, at 35 %; from its acknowledgement on, `--ghost`), deploy ticks, hour labels, and the window fill. Scrub on the track *or on any chart*; arrow keys step; `End` = now. To a screen reader the track is a slider that reads the cursor's time ("Fri 06:48 GMT", "…, live"). Everything on the page re-renders to the cursor; only data outside the already-fetched span triggers a network fetch.
- The poller precomputes, per entity: latest values, the 24 h burn series (~150 points, for the track band), and the 24 h sparkline series. The track is the single most information-dense element in the product — 24 h of SLO health in 44 px.

## 4. The feed — prose, not metric names

Feed items are **narrated sentences written for a phone at 3 a.m.**:

> **scorer is burning its error budget 14× faster than allowed**
> p95 1.7 s against an 800 ms objective · budget exhausted in ~2 h at this rate

Rules:

- Item shape: 8 px severity dot ("no nail strip"; was a bar) + title (500 weight) + one supporting line (muted, 13 px) + time (right, 12 px). Severities: `page` (red), `warn` (amber), `info` (accent), `ok` (green).
- Acked items: strikethrough in `--muted` (no opacity: it failed contrast), title only, folded under one line below "Needs you": "3 acknowledged, still firing; oldest 32 days" (one: "1 acknowledged, still firing for 5 h"), in the "+ N more" style; a tap opens or closes the rows, and a search looks through them. The feed is a triage list, not an event log; the event log is SQLite and lives behind it.
- Times: "14:50 GMT" inside 24 h, "Thu 14:50 GMT" inside the week, "6 Oct 14:50 BST" beyond it.
- **Two tiers** (the API feed stays one raw item per event, the tiers are an HTML view):
  - **Needs you** — never capped or dimmed; only acknowledged alerts fold, into the line beneath it. Backend stale first (it folds entity-stale rows into its support line); then unacked page, unacked warn, stale entities (one row at ≥ 3), info alerts still firing; newest first in each band. With only acknowledged alerts left it says "Quiet. Nothing needs you." over their line, as the badge already leaves them out. Open crashed/failed runs (until a later ok run) and reboot-required (until a reboot, or the host stops flagging one: "db-1 no longer needs a reboot" then sits in Last 24 h) belong here, unless an active alert on that entity already says it. Empty → "Quiet."
  - **Last 24 h** — routine: one row per entity summarising what happened ("2 alerts resolved, rebooted, kernel 6.12.47"), tap → the entity at its newest event. A resolved page keeps its own sentence row. The same events on ≥ 3 entities within 2 h are one row ("25 hosts: rebooted, kernel 6.12.47", the hosts on its supporting line). Max 12 rows, then "+ N more" expanding in place.
- **Badge** = unacked page/warn alerts + backend stale — what Pushover delivered at priority ≥ 0. It reads "● 2 Alerts" ("● 1 Alert") and is the way to /alerts from every page (a bare count didn't say where it goes).
- **Narration is an engine concern**: the alert/state layer emits structured events; a template layer (one sentence per event class, values interpolated) renders the feed, the Pushover message, and the deep-link landing line from the *same* template. One source, three surfaces. No metric name ever appears alone in a notification.
- Feed item click → the entity page **at that moment** (cursor pinned to the item's time, `?at=` in the URL).

Phase 1 event classes: `slo_burn` (phase 2; replaced by threshold breaches in phase 1), `threshold` (firing/resolved), `deploy` (info), `entity_stale`, `backend_stale`, and `run` (ARCH D13; `ok` bar when finished ok, `page` or `warn` per the service's rule when failed or crashed): "scorer's nightly run finished ok at 02:47 (47 min)", "scorer's nightly run failed at stage recommend at 02:31". The demo's "new error pattern" and "baseline anomaly" items are phase 2+ (they need the log-pattern and seasonal-baseline detectors).

## 5. Entity page

One scrolling page per service or host. Top to bottom:

1. Breadcrumbs (kind / name / host) — the only navigation.
2. `h1` + one-line description + deploy pill when a deploy landed inside the span ("deployed 2.3.1 at 14:05").
3. **The one card that matters**: for services, the SLO objective card — objective sentence, semantic status, three stats (budget left / exhausted in / bad requests last 1 h), and the only weighted actions on the page: **Acknowledge page**, **Ask why**, **Open slow traces**. For hosts, and services without an SLO: a health card with its headline and alerts, and no stats row: the charts carry the numbers (2026-10-26). An acknowledged alert leaves the card to its headline and the feed; a chart with no data is one sentence under the grid. For **scheduled** services (2026-09-25) — a daemon that does its work in runs — the card is the run: *last run ok at 02:47 in 47 min · next run 02:00 · sources fresh 4/4 · scheduler armed*, three stats (last run duration against its budget, sources fresh, next run), a stage strip (the sparkline function with a categorical y: one cell per stage, ok/skipped/failed/partial; only a stage that is not ok shows its name) and a per-source freshness panel listing only stale sources (none when all are fresh). The facts card is one line that opens on a tap.
4. **Layers** as a tab strip: service = overview · logs · traces · profile (profile is phase 3); host = overview · logs · services. Badges on tabs carry counts (error count on logs, trace count on traces).
5. Layer content as cards, two columns from 1180 px.
6. **Adding and removing charts (2026-09-25).** A quiet *+ Add a metric* row after the cards opens a sheet (full-screen on a phone, a drawer on desktop): suggestions, then everything the entity exports by family, a 6 h preview, scope *all hosts* or *this one*. Every card has a `⋯` menu: remove or hide, move up or down, each instant with a 10 s Undo toast. No drag and drop, no free layout, no per-viewer boards: a pin is a catalog entry.

Drill-down is **labelled buttons at the moment of relevance**, never per-point gestures: a slow trace gets "See what the CPU was doing" (→ profile) and "Logs at 14:35" (→ logs with the cursor pinned). One "logs →" / "traces →" link per chart section where the join is honest (phase 2, gated on the identity-contract test).

### Layer grammar

- **Logs**: patterns first (numbers → template with `#` for digits, counts, "new since deploy" flags), then raw lines (mono 12.5 px, time + level + message grid).
- **Traces**: list (name · time · duration, slow ones in red, "3.2× the p50 trace"), then a selected trace rendered as horizontal span bars: accent = work, warn = db, bad = wait.
- **Profile** (phase 3): flame rows, mono 11 px, `--sel` frames, `--bad` hot, `--warn` warm, red outline = new since the deploy; then a diff table (`fn · before → now · delta`).
- **Empty states are written prose**: "No log lines in this window.", "Nothing here.", "No services run here." Stale/missing data is a designed greyed state with a timestamp, never an error page.

### Operational cards ("UI too", 2026-09-29)

Four kinds of card, built from the same data the agent tools read (see `docs/AGENT_INTERFACE.md`). Each is a
normal overview-layer card (`.card`, 12 px radius, tokens only, both themes) placed **after the
charts and before "+ Add a metric"**. A card appears only when it has something to show, or when
the entity is configured for it. It never shows as an empty frame.

- **Changes** (hosts and services; host change events plus deploys and runs). The title is
  "Changes" with `.v` = the count in the span. Rows are sentences with a time, newest first, at
  most 5, then "+ N more" linking to the feed filtered to the entity: "Rebooted at 21:56 (up 12 min)",
  "Kernel 7.0.0-34 (was 7.0.0-33)", "Needs a reboot (pending since 06:10)", "Deployed 67dc437 at
  18:05". "Needs a reboot" uses `--warn`; everything else `--muted` for the time and ink for the
  sentence. The deploy pill (§5 item 2) stays; this card is the history behind it.
- **Units** (hosts: failed units; services: the units in `[services.units]`). The title is
  "Units" with `.v` = "all running" (`--good`) or "1 failed" (`--bad`) / "1 overdue" (`--warn`).
  When all is well the body is one sentence ("12 units running; timers on time"). Otherwise one
  row per problem: "scorer-backup.service failed at 03:12", "scorer-backup.timer last fired 26 h ago
  (expected every 24 h)". A healthy unit is never listed one by one.
- **Facts** (services with a facts source). The title is "What <service> reports" with `.v` = the age ("2 min ago"; `--warn`
  past `max_age`, with the prose "Facts are 3 h old; the service may have stopped reporting.").
  The body is a two-column key/value list: keys `--muted` 13 px, values ink 13 px, lists shown as
  "PRN.L, ROSE.L +2 more". All values are escaped text: they come from the service, never markup.
- **Jobs** (when configured). One sentence per job: "prom-1 backup of db-1: last
  good 6 h ago, 2.1 GB, verified". Past `every` the sentence turns `--warn` with "overdue by 3 h".

Scrubbing moves these cards with the cursor like everything else. Changes and Jobs read "at the
cursor"; Facts shows the newest snapshot at or before the cursor with its age. Mobile: the same
cards, single column, in the same order.

## 6. Actions and the question box

- **One weighted action per screen.** The Acknowledge button is the only primary (`--ink` background) button in the app. Everything else is secondary or navigation.
- **Every write answers and can be undone**. Silence answers with the 10 s Undo toast the chart actions use; Undo ends the silence. Acknowledge answers on the item itself, with no toast (the toast was cramped). On /alerts the item reads as a muted line, "Acknowledged at 18:30 GMT", not a green chip (green means healthy, and the alert still fires), with an Undo button beside it for as long as it stays acknowledged. Undo puts the alert back to firing, without paging again. After either, /alerts reloads with the item where it was on screen, not at the top. The entity card leaves an acknowledged alert to its headline. On a phone an alert's buttons sit under its sentence.
- **An acknowledged alert asks for nothing.** With only acknowledged alerts the summary headline is `--ink` ("3 alerts acknowledged"); its numbers keep their tones, as they are facts.
- **New silence names its reach.** The button follows the form: "Silence every alert for 4 h", "Silence web-1 for 4 h", "Silence host.temp.high on web-1 for 4 h", so the whole fleet is never silenced by accident.
- **Touch and keyboard.** On a phone every control has a 44 px hit area (padding, not a larger look). Each page opens with a skip link to its content, shown only on focus; "Needs you" is a heading, like "Last 24 h"; the alert badge reads "1 alert needs you".
- **Question box**: under the top bar on every page, above the rail and the page so a phone's feed has it, with the fleet's counts beside it (once in the header). Phase 1 wires it to plain entity/series search (jumps the cursor, filters the feed, opens an entity); the phase-4 LLM answer view (answer + charts + "queries this view ran" + save question + chips) ships with the assistant. The demo's question view is the template for that final shape, including showing the generated queries — that transparency is the point.

## 7. Budgets (enforced in CI)

- Total static payload (CSS + JS + fonts) **≤ 200 KB** uncompressed for the built-in look (`tests/budget.sh`; 153 KB today).
- The app menu is a theme kit's: its `kit.js` fills an empty menu from the deployment's list, `[ui] apps`, served at `/theme/apps.js` (unset, or no kit, means no menu). Curlew never edits the kit or the list; a change comes from the kit upstream, and the kit's size is its own budget.
- Home page = 1 HTML request; entity page = 1 HTML + 1 JSON series request; nothing else on load.
- First paint < 300 ms from the mesh on an Intel N100-class host (manual check in `curlew doctor`).
- CI checks the asset budget and the request counts against the docker-compose fixture.

## 8. Checklist for reviews

A UI change is approved only if all hold:

1. No new colour outside the token set; status uses only good/warn/bad.
2. No shadow, no new radius value, no new type size.
3. The change works on a 360 px viewport with the rail hidden.
4. The scrubber still moves everything; nothing needs a second time control.
5. Feed/notifications read as a sentence a tired human can act on, with a number, not a metric name.
6. Static payload budget still passes.
7. `prefers-reduced-motion` and both themes render it.
8. On a phone, its controls have a 44 px hit area, and a screen reader can name them.
