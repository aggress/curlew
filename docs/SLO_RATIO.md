# Ratio SLOs: design

Status: accepted 2026-10-24.

ARCH §4.3 planned ratio SLOs ("99.5 % of requests succeed") as sloth YAML files in `slo/*.yaml`,
evaluated by the `slokit` crate. Two things have changed since: D16 (2026-09-29) puts everything
service-specific in TOML modules, and window SLOs were built as `[[slos]]` in TOML. This
note brings ratio SLOs into line with both.

## 1. Who would use it

A service that serves requests. A scheduled service's promise is a window SLO instead. The
metric names are confirmed with `curlew doctor` when such a service arrives, not guessed here.


## 2. Declaration: a module `[[ratio_slos]]` table

```toml
[[ratio_slos]]
id = "api.availability"             # under the module's prefix, unique across both SLO kinds
entity = "api"
objective = "99.5% of requests succeed over 30 days"
target = 0.995
window_days = 30
errors = 'sum(rate(http_server_request_duration_seconds_count{service="{entity}",http_response_status_code=~"5.."}[{window}]))'
total  = 'sum(rate(http_server_request_duration_seconds_count{service="{entity}"}[{window}]))'
severity = "page"
```

- **Its own table, with its own struct (`deny_unknown_fields`, every field required except
  `severity`).** Window SLOs (`[[slos]]`) keep their struct and defaults as they are, so
  neither kind needs optional fields to refuse the other's. Ids are unique across both tables,
  and both go through the prefix check. The SLO views (`slo_views`) learn the second kind.
- `errors` and `total` are sloth's `error_query` and `total_query`, with `{window}` filled in by
  Curlew. A sloth file therefore converts line for line. Both must contain `{window}`.
- **TOML in the module, not YAML:** D16 keeps one place for service config, and Curlew needs no
  YAML dependency.

## 3. Evaluation: multiwindow burn rates, vendored

Burn rate = (errors / total over a window) / (1 − target). These are sloth's four pairs. The
page rows and the 3 d one are the SRE workbook's table 5-8 (14.4 at 1 h, 6 at 6 h, 1 at 3 d);
sloth adds 1 d / 2 h at 3.

| pair | long window | short window | burn above |
|---|---|---|---|
| fast | 1 h | 5 m | 14.4 |
| fast | 6 h | 30 m | 6 |
| slow | 1 d | 2 h | 3 |
| slow | 3 d | 6 h | 1 |

A pair breaches when both its windows burn above the threshold (14.4 exactly does not breach).
ARCH §4.1 line 112 ("fast 5 m/1 h at 14.4×/3×, slow 30 m/6 h at 6×/1×") matches neither source.
That line now gives this table.

- **One alert per SLO, at one fixed severity** (ARCH §4.3: one group, not four pages). The
  built-in rule `curlew.slo.<id>` is made like the window SLO's out-of-budget rule (the same
  `SLO_RULE_PREFIX`), with the SLO's `severity` (default `warn`). Any breaching pair fires it;
  the pair table decides firing, never severity. Ack and repeat behave as for any rule.
  Its sentence names the fastest breaching pair and a number (DESIGN §4): "api is burning its
  error budget 15× too fast (1 h and 5 m); at this rate it runs out in 2 days".
- **The rule's value, and data gaps.** If any readable pair breaches, the value is that pair's
  burn (its long window's), and the alert can rise or stay. Otherwise, if every window was read and is fresh, the
  value is ≤ 0 and the alert can resolve. In every other case the value is None and the alert
  holds. A window counts as unreadable when its query fails, returns no sample, has a total of 0,
  or holds a cached value older than its refresh interval. So a missing window can never clear
  the alert (the invariant), while a readable breaching pair still raises it. The clocks are
  those of an ordinary PromQL rule.
- **Minimum samples:** the 1 h window also asks for `total` alone. Rate × 3600 is the request
  count, and that is the `samples` the state machine checks against `min_samples`. The existing
  SLO branch passes infinity; ratio SLOs don't.
- **Queries:** seven distinct windows (6 h is shared), each one expression of errors over total,
  plus the 1 h total and the budget. That is 9 at most.
  - The 5 m and 30 m windows run every pass.
  - The 1 h to 3 d windows and the 1 h total run every 10th pass (5 minutes at a 30 s cadence).
  - Budget left (the ratio over `window_days`) runs every 20th pass.
  - That averages about 2.6 per pass per SLO. Running some queries every Nth pass is a new poller
    mechanism, and doctor's budget line has to count the peak (9), not the average.
- **The maths is vendored** as a pure module, `src/burn.rs`: about 40 lines, with golden tests.
  ARCH §4.3 already allowed vendoring "if it stalls". It is small enough to start there, and that
  saves a young crate (`slokit`).

## 4. What the UI shows (already designed)

- **The service card:** the objective sentence, its status, and three stats: budget left,
  exhausted in, bad requests in the last 1 h (DESIGN §5 "the one card that matters").
- **The 24 h track band** becomes the burn band: the 1 h burn rate as about 150 points from one
  range query per discovery refresh. This is the band DESIGN already describes.

There is no new page, colour or chart type. "Open slow traces" stays a later task.

## 5. Tests

- **Golden burn numbers:** the workbook's examples, the threshold edges, a breach in only one
  window of a pair (which does not fire), and the gap cases from §3: a stale or missing window
  holds the alert, and a readable breaching pair still fires it.
- **Fake backend:** `tests/fake_backend.py` answers the ratio queries as Prometheus would. Its
  steady 5xx share (about 0.4 %, a burn of 0.8 at 0.995) needs new shapes for breach, recovery
  and gap.
- **Invariant:** `firing_holds_through_data_gap` gets a ratio-SLO sibling.
- **Config:** unknown fields and a query without `{window}` are refused, an id may not clash
  across the two SLO tables, and the prefix check covers both.

## 6. Size

About 1 to 2 days of build. The maths (§3) and the config (§2) are built first; the poller, alert
and UI follow. Its first live check is the first request-serving service.
