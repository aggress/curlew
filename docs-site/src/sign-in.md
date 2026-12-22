# A reverse proxy's sign-in

Curlew has no login of its own. Without `[sign_in]`, anyone who can reach `bind` can acknowledge alerts, add
silences and pin panels. That suits one person on a private network. When more people or devices can reach it, put
the writes behind a reverse proxy that signs people in.

```toml
[sign_in]
socket = "/run/curlew-web/web.sock"
user   = "alice"                          # the one signed-in user allowed to write
url    = "https://curlew.example.net"     # named when someone tries to write on `bind`
```

With `[sign_in]` set:

- Curlew serves the whole UI on a Unix socket at `socket`, mode 0660, as well as on `bind`.
- Writes are accepted only on that socket, and only when the request's `Remote-User` header is `user`. `bind`
  refuses every write and names `url` instead.
- `[agents] require_token = true` becomes possible: every route on `bind` then needs an agent token, except
  `/healthz`, `/mcp`, `/events/deploy` and `/units/capture`, which check their own.

What the proxy must do:

1. Sign the person in (for example with a forward-auth server), then set `Remote-User` itself on every request it
   passes to the socket, replacing any `Remote-User` the browser sent.
2. Be the only thing that can open the socket. Make the socket's folder setgid to a group that only the proxy is
   in, so the socket gets that group; Curlew needs write access to the folder.

Requests from another site's page are refused whatever the proxy does: a browser's `Sec-Fetch-Site` must be
`same-origin` or `none` for a write.
