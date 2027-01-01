# Watching Curlew

`GET /metrics` is Prometheus text. Point the fleet Prometheus at it: Curlew is
the thing that pages, so something else has to watch Curlew. The counters are
stored in SQLite and survive restarts.

| series | type | meaning |
|---|---|---|
| `curlew_last_pass_timestamp_seconds` | gauge | wall time of the last completed pass |
| `curlew_pass_duration_seconds`, `curlew_pass_queries` | gauge | cost of the last pass |
| `curlew_backend_sample_age_seconds` | gauge | age of the newest sample in the backend |
| `curlew_passes_total{outcome}` | counter | passes, `ok` / `error` |
| `curlew_queries_total` | counter | backend queries issued |
| `curlew_notifications_total{channel,outcome}` | counter | delivery attempts, `delivered` / `failed` |
| `curlew_pushover_messages_total{severity}` | counter | Pushover messages × users reached |
| `curlew_pushover_messages_today` | gauge | today's Pushover usage (UTC), against the monthly quota |
| `curlew_outbox_depth` | gauge | notifications queued and not yet delivered |

A "Curlew is unwell" rule for the fleet Prometheus, written from these alone:

```yaml
- alert: CurlewUnwell
  expr: >
    (time() - curlew_last_pass_timestamp_seconds > 300)
    or (increase(curlew_passes_total{outcome="error"}[15m]) > 0)
    or (increase(curlew_notifications_total{outcome="failed"}[30m]) > 3)
    or (curlew_outbox_depth > 0 and curlew_outbox_depth offset 30m > 0)
  for: 5m
```

