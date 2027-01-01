# Prometheus, VictoriaMetrics and VictoriaLogs

Curlew stores no telemetry. It reads a metrics backend every pass and, when one is set, a logs backend for the
Logs tab, the log tools and failed units' journals.

## Metrics: Prometheus or VictoriaMetrics

Any server with the Prometheus HTTP API works. Curlew calls `/api/v1/query`, `/api/v1/query_range`,
`/api/v1/series` and `/api/v1/metadata`, all read-only.

```toml
[backends]
metrics = "http://127.0.0.1:9090"
```

If the API needs credentials, put them in a file, `user:pass` for basic auth or a bare token for a bearer, and point
`CURLEW_METRICS_AUTH_FILE` at it. Never put credentials in the URL.

### How Curlew finds hosts and services

Curlew builds its list of entities from label values; there is nothing to register.

- **Hosts** are the `instance` values of the scrape jobs in `[discovery] host_jobs` (default `["node"]`, i.e.
  node_exporter). If your scrape config sets a cleaner host name label, name it in `host_label`.
- **Services** are the values of the `service` label on any series.

Both label names can be changed in `[discovery]`. Run `curlew doctor` after any change: it prints the hosts and
services it found, which catalog panels return data for each, and what each rule returns (a rule with several rows
is decided by the worst).

### Rules

A rule is a PromQL instant expression; the alert is true while the result is above 0, and fires once it has been
true for `for`. `{entity}` in the expression is replaced by the entity's name.

```toml
[[alerts.rules]]
id       = "api.err.5xx"
summary  = "api is returning 5xx errors ({{value}})"
description = "error rate above threshold for 2m"
expr     = 'rate(http_errors_total{service="{entity}",code=~"5.."}[2m])'
entity   = "api"
severity = "page"
for      = "2m"
```

Rules can also live in their own files (`[alerts] rules_dir`), and a service's rules, events and schedule can live in
a module file (`modules_dir`), so another repository can own them.

## Logs: VictoriaLogs

```toml
[backends]
logs = "http://127.0.0.1:9428"
```

Curlew calls VictoriaLogs' `/select/logsql/query`. When some hosts' logs live in another store, list it in
`[[backends.logs_store]]` with its `url` (`http(s)://…` or `unix:/path/to.sock`) and its `hosts`.

Log lines are written by programs, so Curlew treats them as untrusted text: escaped in the UI, and marked as data
for agents.
