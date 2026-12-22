# Notifications

Every notification goes through an outbox in SQLite: it is retried with backoff and survives a restart. Each one
goes to the channels its route names.

## Channels

- **Pushover** (primary): every user in `[pushover] users` gets it. Pages use `page_priority` and `device`;
  `severity = "info"` is priority −1 and goes to `info_app_token` when that is set. A page carries a one-tap
  acknowledge link built from `public_url`; it works once, within 300 seconds, from a LAN or tailnet address.
- **Webhook**: `[notifications.webhook] url` receives a JSON document. It is also the fallback when Pushover fails
  or is not configured.
- **Slack**: `[notifications.slack] webhook_url`, an incoming webhook.
- **Email**: `[notifications.email] command` is an argv run without a shell (default `["sendmail", "-t", "-i"]`),
  with the message on stdin.

## Routes

A route picks channels by rule id, then entity, then `"severity:page"`, `"severity:warn"` or `"severity:info"`,
else `default_channels` (Pushover alone by default). A route's `quiet = { from, to, tz }` holds `info` messages
until the window ends; it never drops a message and never holds a page or a warning.

```toml
[notifications]
default_channels = ["pushover"]

[notifications.routes."severity:info"]
channels = ["pushover", "email"]
quiet = { from = "23:00", to = "07:00", tz = "Europe/London" }
```

## Secrets

The secrets are `CURLEW_PUSHOVER_APP_TOKEN`, `CURLEW_PUSHOVER_INFO_APP_TOKEN`, `CURLEW_PUSHOVER_USERS`
(comma-separated user keys), `CURLEW_DEPLOY_TOKEN` and `CURLEW_METRICS_AUTH`. Keep them out of `curlew.toml` and out
of plain environment variables: set `<NAME>_FILE` to a file holding the value, readable by Curlew's user and nobody
else, or to a systemd credential:

```ini
LoadCredential=pushover_app_token:/etc/curlew/secrets/pushover_app_token
Environment=CURLEW_PUSHOVER_APP_TOKEN_FILE=%d/pushover_app_token
```

The plain variables still work for now, except `CURLEW_METRICS_AUTH`, which must be a file. `curlew doctor` run from
a shell sees only that shell's environment: with metrics auth, run it as a user who can read the file, with
`CURLEW_METRICS_AUTH_FILE` set.
