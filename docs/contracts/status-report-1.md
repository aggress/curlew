# Curlew status report — `status/1`

A contract any service can follow to tell Curlew about its runs and its own state without Curlew
connecting to it (ARCHITECTURE D12). Decided 2026-09-29 (refined with the first service to emit it).

## 1. Transport

- **One JSON object per line**, written to the journal (or any log the collector ships) by a
  **reporter**: a small process in the service's own unit, e.g. its metrics timer. A heartbeat
  interval of about 5 minutes is typical.
- **The whole line is capped at 16 KB.** journald splits longer lines, and a split line can't be
  parsed. A reporter that would exceed the cap drops item detail first and sets
  `run.sources[].truncated`.
- **The collector parses the raw journal MESSAGE as JSON**, before any other text processing,
  only when both hold:
  - the line comes from the reporter's exact unit (`_SYSTEMD_UNIT == "<unit>"`, not a glob);
  - top-level `curlew` matches `^status/\d+$`.

  Anything else stays an ordinary log line.
- **Curlew parses the line itself:** it reads the newest matching record's `_msg` (the raw line) and
  parses that, so nested objects survive (VictoriaLogs would store them as strings). A collector-side
  JSON parse is optional; what the collector must do is ship the reporter's unit at info level.
- **The module's `[report] match` pins the unit and the host.** The payload's `service` field is a
  consistency check, not the key: only processes in that unit can write under it. The report is
  data, never authority.

## 2. Shape

```json
{
  "curlew": "status/1",
  "service": "scorer",
  "generated_at": 1790650000,
  "snapshot_at": 1790649700,
  "build": {"version": "32.29.43", "sha": "67dc437028ab", "release": "v32"},
  "reporter": {"reachable": true},
  "run": {
    "id": "attempt-4812", "label": "2026-09-29", "scheduled": true,
    "stages":  [{"name": "ingest", "status": "partial"}, {"name": "score", "status": "blocked"}],
    "sources": [{"name": "edgar_text", "status": "partial", "failed_count": 2, "truncated": false,
                 "items": [{"item": "P_old", "class": "config"}, {"item": "VSNT_old", "class": "config"}]},
                {"name": "eodhd_fundamentals", "status": "failed", "failed_count": 1, "truncated": false,
                 "items": [{"item": "*", "class": "http_5xx"}]}],
    "verdict": {"status": "partial", "unknown_failures": 2, "known_version": "2026-09-29"}
  },
  "facts": {"v": "mi/1", "stale_names": 3, "waiting_orders": 23}
}
```

| field | meaning |
|---|---|
| `curlew` | contract version, `status/N` |
| `service` | the service name as Prometheus labels it (a consistency check) |
| `generated_at` | when this line was written: the heartbeat (unix seconds) |
| `snapshot_at` | how old the data is: when the state it reports was read (unix seconds; optional) |
| `build` | optional; a change of `version` or `sha` is a **deploy** event |
| `build.release` | optional; a human release name ("v32") shown with the version in the deploy sentence. Curlew does not parse any service's version scheme; this is display text only. Being a new optional field it does not bump `status/N` (§5) |
| `reporter.reachable` | `false` when the reporter runs but the service doesn't answer; `run` and `facts` are then omitted. This tells "service down" apart from "reporter down" (no lines at all) |
| `run` | the **last finished run**, never one in progress; omitted if none |
| `run.id` | unique per attempt. Curlew records the run when `id` changes, never on read |
| `run.label` | what the run was for (e.g. the business date) |
| `run.scheduled` | `true` for the scheduled run. Manual and catch-up runs (`false`) are recorded but never clear or override a scheduled one |
| `run.started_at` | optional; when the run began (unix seconds) |
| `run.finished_at` | optional; when the run finished (unix seconds) |
| `run.stages[].status`, `run.sources[].status` | one of the words below |
| `run.sources[].items` | failed items: `item` + `class`, at most 50 in alphabetical order; `failed_count` is the true count; `truncated` when items were dropped. A whole-source failure with no per-item rows is the synthetic item `"*"` |
| `class` | a **bounded code** chosen by the service (e.g. `http_4xx`, `http_5xx`, `rate_limited`, `transport`, `auth`, `config`, `parse`, `io`, `store`, `request`, `other`, `unclassified`). Free error text never goes in |
| `run.verdict` | the service's own judgement of the run: `status`, `unknown_failures`, `known_version` |
| `facts` | the service's own state, allow-listed by the service; `facts.v` is its own version, separate from the contract's |

All times are unix seconds.

## 3. Status words

| word | meaning | a failure? |
|---|---|---|
| `ok` | done, nothing failed | no |
| `ok_known` | only failures the service itself classes as known | no (for SLOs that use the verdict) |
| `partial` | some items failed | yes, unless the verdict says otherwise |
| `failed` | the stage or source failed | yes |
| `nothing_due` | nothing to do this time (e.g. a non-trading day) | no |
| `skipped` | disabled by design | no |
| `blocked` | not run because an earlier stage failed | no, since the earlier stage carries the failure |

## 4. What Curlew does with it

- **Record** `run` into SQLite when `run.id` changes. History outlives log retention.
- **Compare** each source's failed set with the last run where that source actually ran (skipping
  `nothing_due`, `skipped` and `blocked`). The key is (source, item, class): a known item failing for
  a new reason is new, and an item that leaves and later returns is new. The comparison is a view;
  the service's `verdict` is the judgement.
- **SLOs** that use `verdict = { from = "report" }` read the **latest scheduled run**'s
  `verdict.status`. **Staleness is judged against the expected schedule** (the run's `label`/time
  against the SLO's calendar), not against `generated_at`, so a fresh line still carrying
  yesterday's run counts as missing. Missing or stale = bad. When a run carries
  `finished_at`, the SLO dates it by that, not by the first sighting, so a run seen late
  after an outage still lands on its own day. A run that finished before Curlew first saw the
  service's reports ran before Curlew was watching, and is not counted.
- **Deploys:** a change of `build` becomes a deploy event.
- **Facts** are served as-is (escaped, capped) to the `service_facts` tool and the Facts card,
  and a module may alert on a top-level fact (§7).

## 5. Versioning

- **`status/N` belongs to Curlew.** It bumps only on a rename or a change of meaning. New optional
  fields don't bump it, and unknown fields are ignored.
- **Curlew reads `status/N` and `status/N-1`** for at least one release cycle of every service that
  emits it, and ships its reader before any bump reaches a service.
- **Modules declare what they accept:** `contract = ["status/1"]`, `facts = ["sc/1", "sc/0"]` (a
  module accepts its facts N and N-1, because service binaries and modules deploy separately).
- **An unknown contract version on an SLO's path is a load and `doctor` error.** Anywhere else it's
  a warn rule, and the line is parsed leniently.

## 6. The module section

```toml
[service.report]
match    = '_stream:{host.name="logs-1"} _SYSTEMD_UNIT:="sc-metrics.service"'   # LogsQL; pins unit and host
max_age  = "20m"            # default 20m: older than this, the report is stale
contract = ["status/1"]     # default; a version this Curlew can't read is a load error
facts    = ["sc/1", "sc/0"] # optional: the facts.v values accepted (N and N-1); empty = any
```

Declaring it gives the service:
- the warn rule `curlew.report.<service>`, for a report that is stale, missing for 24 h, of a
  version the module doesn't accept, from a reporter that can't reach the service, or with facts of
  an unaccepted version;
- run recording, and the new/gone comparison in the `runs` tool;
- deploy events from `build`;
- the `service_facts` tool;
- a `doctor` line.

A logs backend that doesn't answer is a gap: the rule holds and nothing is recorded.
Once it has not answered for longer than `max_age`, the rule fires "Curlew cannot read
<service>'s status reports (for …)".

## 7. Alerts on facts

```toml
[[service.report.alerts]]
fact = "reconciliation_ok"       # a top-level key of `facts`
when = "false"                   # "true" | "false" (a boolean fact), or "> n" ">= n" "< n" "<= n" "== n" "!= n" (a number)
severity = "page"                # page | warn | info; default warn
for = "15m"                      # optional; default [alerts] default_for
summary = "{{entity}}'s reconciliation failed"   # optional; {{entity}}, {{value}}; default "<service>'s <fact> is <value>"
description = ""                 # optional; same placeholders
```

Each entry is the rule `curlew.fact.<service>.<fact>`, evaluated every pass from the report Curlew
already reads (no extra queries). It pages, acks and silences like any rule.

- **It reads only a current report:** fresh (within `max_age`), of an accepted contract and
  `facts.v`, naming this service, from a reporter that reaches it. Anything else is a **gap**: the
  fact rule holds its state — it never fires and never resolves from a gap.
- **A missing fact, or one of another type** than `when` reads (a string `"false"` is not
  `false`), is also a gap, and the report rule names it ("fact reconciliation_ok is missing from
  the report"). `doctor` fails it.
- **The report rule takes the highest severity of the fact alerts**: with a page-level fact
  alert, a stale, missing or unreadable report pages too.

How a fact alert can fail to fire: the report is stale or unreadable (the report rule fires
instead); the fact is renamed or retyped (gap; report rule and `doctor` say so); the condition lasts
less than `for`; Curlew itself is down. How it can fire with nothing wrong: the service reports a
wrong value (the report is data, not checked); a transient value shorter than a good `for`; an
alert that was firing holds through a stale report until a current one says otherwise.
