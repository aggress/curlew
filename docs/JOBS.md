# Jobs: is a scheduled job still succeeding? (proposal)

Status: **decided, 2026-10-02** (adopted as a generic module concept; overdue or unverified is a **warn**, not a page).
Built: `[[services.jobs]]` (also from a module's `[service]`), a Jobs card after the
Facts card, and the `curlew.job.<service>.<name>` warn rule. A job's own metric names stay in the module;
the poller keeps no job-specific code.

## 1. The need

"Did this job succeed recently, and what did it produce?" Today the answer for a service's
nightly backup needs a raw query (`sc_mirror_last_success_timestamp_seconds`), and nothing says
when it stops. A job that silently stops is the classic thing a monitor should catch, and it is
not specific to one service: certbot renewals, apt mirrors and database dumps all have the same shape.

So Curlew gets one generic concept, a **job**: something that should succeed every so often.
Each service declares its own jobs in its module (D16). No job-specific code.

## 2. The metric convention (what a job exports)

A job exports, through its service's normal metrics (a textfile collector is fine):

| metric | required | meaning |
|---|---|---|
| `<prefix>_last_success_timestamp_seconds` | yes | unix time of the last successful run |
| `<prefix>_last_attempt_timestamp_seconds` | no | unix time of the last run, success or not |
| `<prefix>_bytes` | no | what the last success produced (size) |
| `<prefix>_items` | no | what it produced (count) |
| `<prefix>_verified` | no | 1 if the last success was verified (e.g. a checksum re-read), 0 if verification failed |

The names are free: the module maps them (§3). The convention exists so new jobs don't need
inventing. The example service, scorer, already follows it for its mirror (`sc_mirror_last_success_timestamp_seconds`).

## 3. The module section (what the service's owner writes)

```toml
[[service.jobs]]
name     = "nightly backup to db-1"          # how the card and alerts name it
every    = "24h"                            # how often it should succeed
last_success = 'sc_mirror_last_success_timestamp_seconds{service="{entity}"}'
bytes    = 'sc_mirror_bytes{service="{entity}"}'       # optional
verified = 'sc_mirror_verified{service="{entity}"}'    # optional
alert    = true                             # default: warn when overdue or unverified
```

`doctor` checks that each expression returns exactly one sample. A job whose metric has never existed
is a doctor warning, not a silent "ok".

## 4. What Curlew does with it

- **Jobs card** on the service's page (DESIGN §5), one sentence per job:
  - "nightly backup to db-1: last good 6 h ago, 2.1 GB, verified".
  - Past `every` plus a grace of min(every/2, 1 h), the sentence turns `--warn` and reads "overdue by 3 h". With `verified = 0`, it reads "last run not verified".
  - The card follows the cursor like the others.
- **Rule `curlew.job.<service>.<job>`** (warn), firing on the same two conditions. Its sentence names the job and the age: "scorer's nightly backup to db-1 last succeeded 31 h ago (expected every 24 h)".
- **Data gaps:** a gap (query failed or budget spent) holds the rule; it never resolves it, the same rule as everywhere.
- **MCP:** the `entity_overview` tool gains a `jobs` list, so agents see the same sentences.
- **Cost:** one query per declared expression per pass, counted in doctor's budget. For one job that is 1 to 3 queries.

## 5. What the service does (scorer as the example)

1. Add the `[[service.jobs]]` block above to its generated module, with `last_success` as
   today's `sc_mirror_last_success_timestamp_seconds`. That alone gives the card and the alert.
2. Optional, for the richer sentence: have `sc-backup.service` also write `sc_mirror_bytes` (the
   generation's size) and `sc_mirror_verified` (1 after the checksum re-read on db-1 passes) to its
   textfile. Both are scorer's code, on its own host, inside its own unit.

Nothing changes on the Curlew host, and nothing new is installed anywhere.

## 6. Decisions asked

1. **Adopt jobs as a generic module concept** (the module section, the card and the warn rule)?
   Recommended: it is the generic form of the "backups tool" a service asked for, and it catches
   a stopped job, which nothing does today.
2. **Severity when a job is overdue or unverified:** warn (recommended; the data is safe until the next
   run is also missed) or page?
