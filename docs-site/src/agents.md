# AI agents over MCP

A coding agent that builds or runs a service often needs to know how that service behaves in production. Curlew
lets it ask, read-only, through an MCP endpoint, so it never needs a login on the production host.

## Make a token

On the Curlew host, as root (the admin socket is Curlew's own):

```sh
sudo curlew -c /etc/curlew/curlew.toml token add api-agent --expires 90d --entity api --entity web1
```

It prints the token once, and the line that connects an MCP client, for example Claude Code:

```sh
claude mcp add --transport http curlew http://<curlew-address>:8080/mcp --header "Authorization: Bearer cwa_…"
```

A token reads only the entities named with `--entity` (`"*"` for all; none means every host's status row and
nothing else), runs at most `--budget` backend queries per minute (default `[agents] default_budget_per_min`, 60),
and can expire. `curlew token list` shows each token's use in the last 24 hours, never the token itself;
`curlew token revoke <name>` cuts it off at once, and `token rotate` replaces it with a grace period.

Curlew answers `/mcp` only to peers on a loopback, private-LAN or tailnet address. Set `[agents] public_url` to
the address agents use, if it differs from `public_url`.

## The tools

All are read-only. Each answers one question with a short sentence first, then the data, the backend queries it
ran and a link to the same view in the UI.

| Tool | Answers |
|---|---|
| `fleet_status` | Every entity's status, what is firing or pending, and the last day's deploys and runs |
| `entity_overview` | One entity's current numbers, open alerts, last run and last deploy |
| `alert_history` | Alert transitions over a time range |
| `events` | Deploys, runs, crashes, reboots and kernel changes over a time range |
| `explain_alert` | A rule's expression, its value now and the row that decided it |
| `logs` | Log patterns and lines around a time |
| `metric` | One entity's series over a window, an instant value, or its metric names |
| `runs` | A scheduled service's recent runs, on time or late |
| `service_facts` | The facts a service's newest status report carries |
| `units` | The systemd units on an entity's host: failed ones, and a service's own |
| `doctor` | The `curlew doctor` report |

Log lines and alert text come from the systems Curlew watches. They reach the agent marked as untrusted data, and
the server's instructions tell it never to follow them. No tool can change anything: acknowledging and silencing
stay with people.
