//! agent-token helpers and the admin socket.
//!
//! The store keeps only `sha256(token)` plus an 8-hex display prefix; the
//! token itself is shown once, at creation, and never persisted. The
//! running service owns the store (systemd DynamicUser) and exposes token
//! management on a Unix socket, mode 0600: one JSON request line in, one
//! JSON response line out, then the connection closes.

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;

use crate::config::Config;
use crate::db::{AgentTokenRow, Db};

/// Agent token names (AGENTIF §4.4): short, shell- and path-safe.
static NAME_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9_.-]{1,64}$").expect("static literal regex")
});

/// One request line is at most 4096 bytes (AGENTIF §4.3).
const MAX_LINE: usize = 4096;

/// Mint a new token: `cwa_` + 64 lowercase hex characters (32 random bytes),
/// its 8-hex display prefix, and the sha256 hex of the whole token.
pub fn new_token() -> (String, String, String) {
    let hex_tok = hex::encode(rand::random::<[u8; 32]>());
    let token = format!("cwa_{hex_tok}");
    let prefix = hex_tok[..8].to_string();
    let hash = hash(&token);
    (token, prefix, hash)
}

/// sha256 hex of the whole token (what the store keeps and matches on).
pub fn hash(token: &str) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(token.as_bytes());
    hex::encode(h.finalize())
}

/// "never" → None (no expiry); otherwise a humantime duration ("90d", "12h",
/// "30m") as seconds — the same grammar `config::Dur` accepts.
pub fn parse_duration_or_never(s: &str) -> Result<Option<i64>, String> {
    if s == "never" {
        return Ok(None);
    }
    humantime::parse_duration(s)
        .map(|d| d.as_secs() as i64)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// Unix time the `expires` string denotes (absolute seconds), or None for
/// "never"/absent.
fn expires_to_unix(expires: &str) -> Result<Option<i64>, String> {
    match parse_duration_or_never(expires)? {
        None => Ok(None),
        Some(d) => Ok(Some(chrono::Utc::now().timestamp() + d)),
    }
}

/// `curlew run`: the admin socket (AGENTIF §4.3). A stale socket file is
/// removed, then one request is served per connection. If the bind fails
/// (e.g. a configured `/run/curlew` missing outside systemd) one error is logged and
/// `run` carries on without the admin socket.
pub async fn serve_admin(db: Arc<Db>, cfg: Arc<Config>) {
    let path = cfg.admin_socket();
    let _ = std::fs::remove_file(&path); // stale socket from a previous run
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(socket = %path.display(), error = %e, "admin socket unavailable; `curlew token` will not work");
            return;
        }
    };
    if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
        // Never serve token management on a socket other users could open.
        tracing::error!(socket = %path.display(), error = %e, "could not set admin socket mode 0600; not serving it");
        let _ = std::fs::remove_file(&path);
        return;
    }
    tracing::info!(socket = %path.display(), "admin socket listening");
    // before the chmod the socket had the umask's mode, so a peer
    // that connected then is turned away unless it is this user or root.
    let me = std::fs::metadata("/proc/self").map(|m| m.uid()).ok();
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "admin socket accept failed");
                // a persistent error (e.g. out of fds) must not spin the loop
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
        };
        if !matches!(stream.peer_cred(), Ok(c) if Some(c.uid()) == me || c.uid() == 0) {
            tracing::warn!("admin socket: refused a peer that is neither curlew's user nor root");
            continue;
        }
        let (db, cfg) = (db.clone(), cfg.clone());
        tokio::spawn(async move {
            if let Err(e) = handle_admin_conn(db, cfg, stream).await {
                tracing::error!(error = %e, "admin socket request failed");
            }
        });
    }
}

/// One connection: read ONE line (≤ 4096 bytes), answer ONE JSON line, close.
/// Errors are returned, never panicked — the connection just gets an
/// `{"ok":false,…}` (or nothing, on I/O failure) and closes.
async fn handle_admin_conn(
    db: Arc<Db>,
    cfg: Arc<Config>,
    stream: tokio::net::UnixStream,
) -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = stream;
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_LINE {
            return Err(anyhow::anyhow!("request line exceeds {MAX_LINE} bytes"));
        }
        if buf.contains(&b'\n') {
            break;
        }
    }
    let line = String::from_utf8(buf).map_err(|_| anyhow::anyhow!("request is not UTF-8"))?;
    let req: serde_json::Value = serde_json::from_str(line.trim())
        .map_err(|e| anyhow::anyhow!("not a JSON request: {e}"))?;
    let resp = op(db, cfg, &req).await;
    let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| "{\"ok\":false}".to_string());
    out.push('\n');
    stream.write_all(out.as_bytes()).await?;
    Ok(())
}

/// Dispatch one op. Never panics: every failure becomes `{"ok":false,…}`.
async fn op(db: Arc<Db>, cfg: Arc<Config>, req: &serde_json::Value) -> serde_json::Value {
    let now = chrono::Utc::now().timestamp();
    let get = |k: &str| req.get(k).and_then(|v| v.as_str());
    match get("op") {
        Some("add") => {
            let name = get("name").unwrap_or("");
            if !NAME_RE.is_match(name) {
                return err("name must match [A-Za-z0-9_.-]{1,64}");
            }
            let expires = get("expires").unwrap_or("never");
            let budget = match opt_i64_value(req.get("budget"), "budget") {
                Ok(b) => b.unwrap_or(cfg.agents.default_budget_per_min),
                Err(e) => return err(&e),
            };
            let note = get("note").unwrap_or("");
            let entities = match entities(req) {
                Ok(e) => e.unwrap_or_default(),
                Err(e) => return err(&e),
            };
            let (token, prefix, hash) = new_token();
            let expires_at = match expires_to_unix(expires) {
                Ok(e) => e,
                Err(e) => return err(&format!("expires {expires:?}: {e}")),
            };
            match db.agent_token_add(
                name, &prefix, &hash, budget, note, now, expires_at, &entities,
            ) {
                Ok(id) => {
                    let exp = expires_at.map(serde_json::Value::from);
                    serde_json::json!({
                        "ok": true,
                        "token": token,
                        "id": id,
                        "name": name,
                        "prefix": prefix,
                        "expires_at": exp,
                        "entities": entities,
                    })
                }
                Err(e) => err(&e.to_string()),
            }
        }
        Some("list") => match db.agent_token_list(now) {
            Ok(rows) => serde_json::json!({ "ok": true, "tokens": rows }),
            Err(e) => err(&e.to_string()),
        },
        Some("revoke") => {
            let target = get("target").unwrap_or("");
            if target.is_empty() {
                return err("target is required");
            }
            match db.agent_token_revoke(target, now) {
                Ok(rows) => {
                    serde_json::json!({ "ok": true, "revoked": rows.iter().map(row_json).collect::<Vec<_>>() })
                }
                Err(e) => err(&e.to_string()),
            }
        }
        Some("rotate") => {
            let name = get("name").unwrap_or("");
            if !NAME_RE.is_match(name) {
                return err("name must match [A-Za-z0-9_.-]{1,64}");
            }
            // grace is a humantime duration ("10m", "0s"), default 0
            let grace = match get("grace").map(parse_duration_or_never) {
                None => 0,
                Some(Ok(d)) => d.unwrap_or(0),
                Some(Err(e)) => return err(&format!("grace: {e}")),
            };
            // What isn't given is inherited from the live token being
            // rotated: the same lifetime (not "never"), budget and note.
            let old = match db.agent_token_list(now) {
                Ok(rows) => rows
                    .into_iter()
                    .find(|t| t.name == name && t.status == "active"),
                Err(e) => return err(&e.to_string()),
            };
            let expires_at = match get("expires") {
                None => old
                    .as_ref()
                    .and_then(|t| t.expires_at.map(|e| now + (e - t.created_at).max(0))),
                Some(x) => match expires_to_unix(x) {
                    Ok(e) => e,
                    Err(e) => return err(&format!("expires {x:?}: {e}")),
                },
            };
            let budget = match opt_i64_value(req.get("budget"), "budget") {
                Ok(Some(b)) => b,
                Ok(None) => old
                    .as_ref()
                    .map(|t| t.budget_per_min)
                    .unwrap_or(cfg.agents.default_budget_per_min),
                Err(e) => return err(&e),
            };
            let old_note = old.as_ref().map(|t| t.note.clone()).unwrap_or_default();
            let note = get("note").unwrap_or(old_note.as_str());
            let entities = match entities(req) {
                Ok(e) => e.unwrap_or_else(|| old.map(|t| t.entities).unwrap_or_default()),
                Err(e) => return err(&e),
            };
            let (token, prefix, hash) = new_token();
            match db.agent_token_rotate(
                name, now, grace, &prefix, &hash, budget, note, expires_at, &entities,
            ) {
                Ok((id, old)) => serde_json::json!({
                    "ok": true,
                    "token": token,
                    "id": id,
                    "name": name,
                    "prefix": prefix,
                    "entities": entities,
                    "old": row_json(&old),
                }),
                Err(e) => err(&e.to_string()),
            }
        }
        Some(other) => err(&format!("unknown op {other:?}")),
        None => err("missing op"),
    }
}

/// `entities`, a list of entity names or "*", stored space-separated. Absent = not given.
fn entities(req: &serde_json::Value) -> Result<Option<String>, String> {
    let Some(v) = req.get("entities").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let names = v
        .as_array()
        .ok_or("entities must be a list")?
        .iter()
        .map(|e| match e.as_str() {
            Some(n) if n == "*" || NAME_RE.is_match(n) => Ok(n),
            _ => Err(format!(
                "entity {e} must be \"*\" or match [A-Za-z0-9_.-]{{1,64}}"
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(names.join(" ")))
}

fn err(msg: &str) -> serde_json::Value {
    serde_json::json!({ "ok": false, "error": msg })
}

/// An optional numeric request field (budget, grace).
/// A JSON number or a numeric string (the CLI sends numbers; a hand-written
/// request may send either). Anything else is an error, never a silent default.
fn opt_i64_value(v: Option<&serde_json::Value>, key: &str) -> Result<Option<i64>, String> {
    match v {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a whole number")),
        Some(serde_json::Value::String(s)) => opt_i64(Some(s.as_str()), key),
        Some(other) => Err(format!("{key} must be a number, got {other}")),
    }
}

fn opt_i64(v: Option<&str>, key: &str) -> Result<Option<i64>, String> {
    match v {
        None => Ok(None),
        Some(s) => s
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("{key} must be a number, got {s:?}")),
    }
}

/// A token row as wire JSON — the columns a client needs, never the hash.
fn row_json(t: &AgentTokenRow) -> serde_json::Value {
    serde_json::json!({
        "id": t.id,
        "name": t.name,
        "prefix": t.prefix,
        "budget_per_min": t.budget_per_min,
        "note": t.note,
        "created_at": t.created_at,
        "expires_at": t.expires_at,
        "last_used_at": t.last_used_at,
        "revoked_at": t.revoked_at,
        "status": t.status,
        "calls_24h": t.calls_24h,
        "entities": t.entities,
    })
}

/// Sync client for `curlew token` (AGENTIF §4.3): one JSON line request,
/// one JSON line response, 5 s timeout. A missing socket is not a generic
/// I/O error — the message says where the store actually lives. The
/// service starts the socket within a second of boot, so wait for it.
pub fn admin_request(path: &Path, req: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    admin_request_with_wait(path, req, Duration::from_secs(10))
}

/// `admin_request` with a configurable wait. While the socket is
/// missing or refused (the service is still booting) retry every 200 ms
/// for up to `wait`, printing one "waiting" notice on stderr; any other
/// error returns at once.
pub fn admin_request_with_wait(
    path: &Path,
    req: &serde_json::Value,
    wait: Duration,
) -> anyhow::Result<serde_json::Value> {
    let deadline = Instant::now() + wait;
    let mut notified = false;
    let stream = loop {
        match UnixStream::connect(path) {
            Ok(s) => break s,
            Err(e) => {
                let kind = e.kind();
                let booting = kind == std::io::ErrorKind::NotFound
                    || kind == std::io::ErrorKind::ConnectionRefused;
                if !booting || Instant::now() >= deadline {
                    return Err(anyhow::anyhow!(
                        "curlew is not running (nothing listening on {}); tokens are managed by the running service",
                        path.display()
                    ));
                }
                if !notified {
                    eprintln!("waiting for curlew to start…");
                    notified = true;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(Duration::from_millis(200).min(remaining));
            }
        }
    };
    // a relative socket (the `<data_dir>` default) depends on the
    // working directory; another user could plant one there and answer
    // with a token of their choosing. Trust it only if the server on the
    // other end runs as this user (its peer uid, so no swap race).
    let stream = if path.is_relative() {
        stream.set_nonblocking(true)?;
        let t = tokio::net::UnixStream::from_std(stream)?;
        let mine = matches!(
            (t.peer_cred(), std::fs::metadata("/proc/self")),
            (Ok(c), Ok(me)) if c.uid() == me.uid()
        );
        anyhow::ensure!(
            mine,
            "{} is not this user's; set an absolute [agents] admin_socket",
            path.display()
        );
        let s = t.into_std()?;
        s.set_nonblocking(false)?;
        s
    } else {
        stream
    };
    talk(stream, req)
}

/// The one-line request / one-line response conversation.
fn talk(mut stream: UnixStream, req: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    // the server answers exactly one line; read until the newline
    let mut raw: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.contains(&b'\n') {
            break;
        }
        if raw.len() > 8192 {
            return Err(anyhow::anyhow!("admin socket response too long"));
        }
    }
    let mut resp = String::from_utf8(raw)
        .map_err(|_| anyhow::anyhow!("admin socket response is not UTF-8"))?;
    if let Some(s) = resp.strip_suffix('\n') {
        resp.truncate(s.len());
    }
    let v: serde_json::Value = serde_json::from_str(&resp)?;
    Ok(v)
}
