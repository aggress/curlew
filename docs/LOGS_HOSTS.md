# Logs from more hosts, design revision 4

Ship two more hosts' logs to Curlew: prom-1 (where Curlew runs) and web-1 (a shared host with many user accounts).
The root and host side belongs to the hosts' admin. This revision passed an adversarial review of the root, key and
secret steps; the release checks pin the VictoriaLogs and collector builds named below.

## 0. Where we start

- **logs-1 only.** otelcol-contrib ships one service's units and logs-1's own journal at warning and above to
  VictoriaLogs on logs-1. Only localhost and prom-1 can reach it.
- **Curlew** runs on prom-1 and reads one backend, `logs = "http://logs-1:9428"`. The Logs tab and the `logs` and
  `explain_alert` tools query it by `service.name` (a service) or `host.name` (a host). Curlew's :8787 also proxies
  log reads, with no token yet, and is open to web-1's users and the tailnet.
- **prom-1 and web-1 ship nothing.** Their only log path is Curlew's capture of a listed unit's failed run, on
  prom-1.

## 1. What to ship

- **Listed units** at info and above: a unit in a loaded module's `[units]` for a service on that host. Each line
  carries `service.name` and `host.name`.
- **Host journals** at warning and above, filtered as below. **prom-1's host journal waits for the bearer token on
  :8787**, with web-1's: it carries failed sign-in lines from the sign-in services (typed usernames, sometimes
  passwords, client IPs), and :8787 would show them to every web-1 user. Until then prom-1 ships its listed units
  only.
- **Two receivers per host:** `journald/units` (listed units by `_SYSTEMD_UNIT`, priority 0–6) and
  `journald/host` (priority 0–4). The host pipeline drops every listed unit, so no line ships twice.
- **The host filter.** Agent and user sessions run inside a user's manager (`user@1000.service/app.slice/…`), and
  a setuid program they start (sudo-rs) can log the session's own text with `_UID=0`. So `_UID` alone isn't
  enough. In the host pipeline's `filter` processor, an entry ships only if **all** of:
  1. `_SYSTEMD_SLICE` doesn't start with `user-`, and `_SYSTEMD_OWNER_UID` is absent;
  2. either `_TRANSPORT == "kernel"`, or `_UID` is present and below 1000.

  journald's fields are body keys. The filter drops an entry unless it is shipped, so a missing field fails
  closed: in the pinned release a comparison with nil is false, `IsMatch(nil, …)` is false, and `and`/`or`
  short-circuit. `Int()` on nil gives nil, not an error, but a non-numeric string errors, and under
  `error_mode: ignore` an erroring entry is kept. So the numeric check comes before `Int()`, and `_UID` never reaches
  it unless it is digits. `HasPrefix` errors on nil, so the slice test uses `IsMatch`. `error_mode: propagate` would
  fail the whole batch, which with retry would retry it forever, so the filter keeps `ignore`. journald's matches are
  equality only, so the `_UID` test is the processor's, not the receiver's.
  ```yaml
  filter/host:
    error_mode: ignore
    log_conditions:
      - 'not ((log.body["_SYSTEMD_OWNER_UID"] == nil and not IsMatch(log.body["_SYSTEMD_SLICE"], "^user-")) and (log.body["_TRANSPORT"] == "kernel" or (log.body["_UID"] != nil and IsMatch(log.body["_UID"], "^[0-9]+$") and Int(log.body["_UID"]) < 1000)))'
  ```
  - Fixtures, run against the collector config in a test: a `_UID=1009` line (dropped); a `_UID=0` line from
    `user@1000.service` (dropped); a `_UID=0` line with no slice or owner fields (shipped); a kernel line
    (shipped); a line with no `_UID` and no kernel transport (dropped); a `_UID="abc"` line (dropped).
  - The same filter runs on prom-1, which has mesh ssh accounts.
- **Trusted fields:** Curlew's rules and pages key on `_SYSTEMD_UNIT`, `_HOSTNAME` and `_UID`, shipped as
  `systemd.unit`, `host.hostname` and `process.uid`. They never key on `SYSLOG_IDENTIFIER`. MESSAGE is untrusted
  data, as today: fenced in the tools, escaped on the page.
- **PRIORITY isn't trusted for units that run other projects' code:** a build runner, a deploy tool's check units
  and a lint runner print other projects' output, and with `SyslogLevelPrefix=yes` a `<2>` prefix makes a line
  crit. Curlew raises no alert on PRIORITY for those units.
- **Not shipped:** user units, sessions' journals (`user@*.service` and everything under `user-*.slice`), and lines
  below warning from units that aren't listed.

### Which listed units ship at info

Each service's owner decides. A unit whose error lines can carry unredacted text (a backup tool's failing
rclone/age/tar/rsync stderr, a restore rehearsal's output) ships at warning until its owner has checked it. A unit
with no secrets and no request logging, whose lines hold identifiers only (ids, names, byte counts, a failed step's
last lines, git's error text with no credentials), ships at info.

## 2. Where they go

- **prom-1 and web-1: one new VictoriaLogs store on prom-1.**
- **logs-1: stays on logs-1's store** (not now; revisit once the web-1 path is proven). So Curlew reads two stores
  (§4).

## 3. The store, the door and the read group

**The store on prom-1:**
- **Flags:**
  - `-retentionPeriod=30d` (with its suffix: a bare number is months)
  - `-retention.maxDiskSpaceUsageBytes=20GiB`
  - `-storage.minFreeDiskSpaceBytes=50GiB` (the default stops writing only at 10 MB free)
  - `-memory.allowedBytes=384MiB`, under the unit's `MemoryMax=512M`
  - `-opentelemetry.maxRequestSize=16MiB`, the decompressed limit, under `-memory.allowedBytes`. It is
    enforced on decompressed bytes for gzip, deflate, zstd and snappy. `client_max_body_size` caps only the
    compressed size, so a gzip bomb is stopped here.
- **Pinned release:** VictoriaLogs v1.51.1, as on logs-1, sha256 `8ad85811…5a83`. Every flag above exists in it.
- **No TCP port in the host's namespace.** v1.51.1 listens on TCP only, and on that port
  `/internal/force_merge`, `force_flush` and `partition/*` are open. So:
  - `victorialogs.service` has `PrivateNetwork=yes` and `-httpListenAddr=127.0.0.1:9428`. That address exists only
    inside the unit's own network namespace, so no local user can reach it.
  - `victorialogs-proxy.socket`: `ListenStream=/run/victorialogs/vl.sock`, `SocketUser=victorialogs`,
    `SocketGroup=vl-access`, `SocketMode=0660`. It starts `systemd-socket-proxyd 127.0.0.1:9428` with
    `JoinsNamespaceOf=victorialogs.service` and `PrivateNetwork=yes`.
  - Curlew and nginx keep the unix socket as designed. No nft rule, no new release.
  - A host check confirms that the host's 127.0.0.1:9428 refuses.
- **The unit:** `User=victorialogs`, `Group=vl-access`, `UMask=0007`, `StateDirectory=victorialogs`,
  `StateDirectoryMode=0700`. No `RuntimeDirectory=`: stopping the store would delete the proxy's socket. The socket
  unit owns `/run/victorialogs` (0750) and makes the socket 0660 `victorialogs:vl-access`. `vl-access` holds only
  Curlew's user and nginx's user (`www-data`).
- **Expected size:** tens of MB a month. logs-1's store takes about 0.8 MB a day raw, and the new hosts are guessed
  at under 1 MB a day.

**The door: nginx on prom-1.** Both hosts' collectors write through it, prom-1's too, so every writer has a
credential and the host stamp below.
- **Name and address:** `logs.example.com` on 10.0.0.10:443. The collector verifies the server certificate against
  that name.
- **The host side (the hosts' admin builds it):** the certificate's name list; a new local DNS record; a server
  block of its own that includes no other app's config.
- **Locations:**
  - One exact `location = /insert/opentelemetry/v1/logs`, `POST` only, with the target written out:
    `proxy_pass http://unix:/run/victorialogs/vl.sock:/insert/opentelemetry/v1/logs;`.
  - `set $args "";`
  - **`proxy_pass_request_headers off`**, with `Content-Type` and `Content-Encoding` passed explicitly. That
    also drops `Authorization`, `AccountID`, `ProjectID` and every `VL-*` header the sender could set
    (`VL-Ignore-Fields`, `VL-Stream-Fields`, `VL-Msg-Field`, `VL-Time-Field`, `VL-Debug`).
  - Every other path returns 404.
- **Auth:** `auth_basic` against a `{SSHA}` file, exactly one line per host. Each password is a 256-bit random
  secret. No bcrypt: a bcrypt check blocks the worker, and this nginx is every app's sign-in front.
  - `limit_req_zone` keyed on `$binary_remote_addr`, never `$remote_user`, which isn't verified before auth.
    10r/s burst 50 in the same location.
  - `client_max_body_size 4m`.
- **Host stamp:** nginx sets `VL-Extra-Fields: host.name=$remote_user` (after auth, so `$remote_user` is
  verified here) and `VL-Stream-Fields: host.name,service.name`.
  - In v1.51.1 an extra field overrides the sender's `host.name` (`log_rows.go:637-642`). But it joins `_stream`
    only when `VL-Stream-Fields` names it (658-664). Without that header, `_stream` would have no `host.name`.
  - Query arguments beat headers, so `set $args ""` is required.
  - nginx sets `Content-Type: application/x-protobuf` itself: a form-encoded body would be read as arguments.

**Curlew's read path is an allow-list.** Curlew is in `vl-access`, so through the socket it holds the whole API,
`/delete` and `/internal/*` included, and :8787 is open to web-1's users and the tailnet.
- Curlew's client sends only `GET` to the `/select/logsql/…` paths it uses (`query`, `hits`, `field_values`; the
  list is fixed in code, not taken from the request).
- :8787's logs proxy forwards only those, by exact path, and answers anything else 404.
- Test: `/delete/run_task` and `/internal/force_merge` through :8787 return 404, and a `POST` to an allowed path
  returns 405 or 404. Both are confirmed against the released build before prom-1's step 2.

**The secret:**
- **Made on each host by root** with a reviewed credential script, `logs-cred.sh`. Under `umask 077` it:
  - reads 32 bytes from `/dev/urandom` and writes them as hex (64 characters) with **no trailing newline**;
  - installs the password as `/etc/otelcol-contrib/vl-pass` with `install -m 0400 -o <collector user>`;
  - writes its `{SSHA}` value to `/etc/otelcol-contrib/vl-pass.ssha`, `root:root 0444`.
- **Run again,** it refuses unless given `rotate`, which writes `vl-pass.next` and `vl-pass.ssha.next` and leaves the
  live pair alone until the swap (§5).
- **The collector reads it** with `client_auth.password_file: /etc/otelcol-contrib/vl-pass` in its `basicauth`
  extension. It's never in `Environment=` or argv. `password_file` trims whitespace and watches the file, but
  `${file:}` keeps a trailing newline, so it isn't used. The file has no newline either way.
- **web-1's `.ssha` reaches prom-1 by the existing admin channel.** One line, run on web-1 by the admin: it refuses
  unless `/etc/otelcol-contrib/vl-pass.ssha` is `root:root 0444`, adds the file to the staged tar it sends to prom-1
  over ssh, then runs the installer there with `ssh -t … sudo …`. There is no new key or account and no path from
  prom-1 to web-1. ssh host keys authenticate the source, so there's no printed sha256 to compare. Rotation reuses
  the same line.
- **The prom-1 installer:** `logs-writer <host>` writes `<host>:` itself and ignores any user field in the `.ssha`
  file. It accepts the value only if it matches `^\{SSHA\}[A-Za-z0-9+/]+={0,2}$` and decodes to at least 24 bytes.
  It rewrites the writers file with exactly one line per host (nginx uses the first match), runs `nginx -t` and
  reloads.

**Delivery that doesn't lose lines:**
- **Pinned release:** otelcol-contrib 0.161.0, as on logs-1, sha256 `9ea10aff…ee5b`.
- Each collector keeps its journald cursor in `file_storage` (the receiver's `storage` option), with
  `compaction.on_start` and `on_rebound` on.
- **No `memory_limiter` on these pipelines.** The journald receiver saves its cursor before it passes an entry on,
  so an entry refused downstream would be dropped silently. Instead:
  - the receiver has `retry_on_failure: {enabled: true}`;
  - `otlp_http` has `sending_queue: {storage: file_storage, sizer: bytes, queue_size: 1073741824, block_on_overflow:
    true}`. A full queue blocks the pipeline rather than refusing, so the receiver stops reading and lines wait in
    the journal. The queue is held **on disk** (`/var/lib/otelcol-contrib/storage`, on the host's /), at most
    1 GiB;
  - `retry_on_failure: {max_elapsed_time: 0}` on the exporter, which retries with no time limit;
  - the batch processor's `send_batch_max_size` is set well under nginx's 4m cap, because a 413 is permanent;
  - the unit's drop-in `MemoryMax=256M` is the hard bound.
- **The loss, stated plainly:** a crash or OOM kill loses at most one batch that was read but not yet queued (100
  entries / 100 ms). These are logs, not records, and the alternative silently drops every refused entry.
- **otlp_http retries only 429, 502, 503, 504 and transport errors.** 401, 400, 413 and 500 are permanent and drop
  the batch. The order in §5 keeps the collector from meeting a 401 in normal use.
- **Curlew alerts when a host's lines stop.** Each host runs `curlew-logs-beat.timer`, a system unit, as listed,
  that logs one info line every 15 minutes. A rule fires when a shipping host's newest beat is over 1 h old. It reads
  "no log lines from web-1 for 74 minutes", never "no problems".

**Who reads the journal:**
- The collector's user is in `systemd-journal` only.
- `adm` (syslog, the admin user) also reads the journal. Nothing here changes who reads it.

## 4. What changes in Curlew

- **Two stores (option C).**
  - Config gains `[[backends.logs_store]]` entries, each with `url` and `hosts`; a host in none reads `[backends] logs`.
  - logs-1 stays on `http://logs-1:9428`. prom-1 and web-1 are on `unix:/run/victorialogs/vl.sock`.
  - A read goes to the store that holds the entity's host, so there is no fan-out, because an entity has one host.
  - The client needs unix-socket support, and sends only the allow-listed `GET`s (§3, the read path).
  - Curlew's unit gains `SupplementaryGroups=vl-access`.
- **The :8787 proxy allow-list and its 404 test** (§3).
- **The beat rule** (§3).
- **No PRIORITY alert for units that run other projects' code** (§1).
- **web-1, and prom-1's host journal, wait on the bearer token.** :8787's logs proxy has no token. They ship only
  after a bearer token is required on every Curlew route. Today it isn't. prom-1's listed units can go first.

## 5. Order

1. **Curlew:** the two-store config, the socket client, the allow-list and its test, the beat rule, built and
   released. Confirm the 404s on the released build. No reader change goes live until a store exists.
2. **prom-1 (the admin's steps), in this order:**
   1. the VictoriaLogs unit in its own network namespace, `victorialogs-proxy.socket` and `vl-access`; check that the host's 127.0.0.1:9428 refuses;
   2. `logs-cred.sh` on prom-1;
   3. the nginx site with prom-1's writer line, the certificate name and the DNS record;
   4. then start the collector, listed units only, with its beat.
3. **web-1, after the bearer token:** `logs-cred.sh`; the admin line sends its `.ssha` and installs it; then start
   the collector and its beat. prom-1's host pipeline starts in the same step.
4. **Rotation:** `logs-cred.sh rotate` writes the `.next` pair; the prom-1 step installs the new `.ssha` line; only
   then does the host swap `vl-pass.next` into place and restart its collector.

## 6. Questions

None open. Units that ship at warning move to info when their owner says the check is done (§1).

## 7. Undo

Each host's collector, its beat and its credential come out with one undo script. On prom-1 it also removes the
store's unit and folder, the nginx site, the writers file, the `logs.` DNS record, and `www-data` and Curlew's
user from `vl-access`. Curlew then shows "no logs" for those hosts. It never reads a missing store as "no
problems".
