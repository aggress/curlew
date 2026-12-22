// the admin socket and the token ops.
// One JSON line request, one JSON line response; the token is shown once;
// `list` never exposes a hash or a token; a missing socket is a
// "curlew is not running" error.
#[path = "mods/agents.rs"]
mod agents;
#[path = "mods/config.rs"]
mod config;
#[path = "mods/db.rs"]
mod db;
#[path = "common/tmp.rs"]
mod tmp;

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use db::Db;

/// A serve_admin task on a throwaway socket + db. The TmpDir outlives the
/// task so the socket and db file are removed with it.
async fn spawn_admin() -> (tmp::TmpDir, Arc<Db>, tokio::task::JoinHandle<()>) {
    let dir = tmp::TmpDir::new("ag");
    let mut cfg = config::Config::default();
    cfg.agents.admin_socket = Some(dir.join("admin.sock"));
    let cfg = Arc::new(cfg);
    let a = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let a2 = a.clone();
    let h = tokio::spawn(async move { agents::serve_admin(a2, cfg).await });
    // give the listener a moment to bind (await, so the current-thread
    // test runtime gets to run the spawned serve_admin task)
    tokio::time::sleep(Duration::from_millis(200)).await;
    (dir, a, h)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_add_list_lookup_revoke() {
    let (dir, db, h) = spawn_admin().await;
    let sock = dir.join("admin.sock");

    // add
    let r = agents::admin_request(
        &sock,
        &serde_json::json!({
            "op": "add",
            "name": "shop",
            "expires": "90d",
            "budget": 60,
            "note": "test",
        }),
    )
    .unwrap();
    assert_eq!(r["ok"], true);
    let token = r["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("cwa_"));
    assert_eq!(token.len(), 4 + 64);
    assert_eq!(r["name"], "shop");
    let prefix = r["prefix"].as_str().unwrap().to_string();
    assert_eq!(prefix, &token[4..12]);
    assert!(r["expires_at"].is_i64());

    // list: the token and the hash never appear anywhere
    let r = agents::admin_request(&sock, &serde_json::json!({ "op": "list" })).unwrap();
    let text = r.to_string();
    assert!(
        !text.contains("cwa_"),
        "list must not contain a token: {text}"
    );
    assert!(
        !text.contains(&agents::hash(&token)),
        "list must not contain the hash"
    );
    assert!(r["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "shop"));

    // the stored hash matches the token (the lookup is the auth path)
    assert!(db
        .agent_token_lookup(&agents::hash(&token), chrono::Utc::now().timestamp())
        .unwrap()
        .is_some());

    // a duplicate name is refused (use rotate)
    let r =
        agents::admin_request(&sock, &serde_json::json!({ "op": "add", "name": "shop" })).unwrap();
    assert_eq!(r["ok"], false);
    assert!(r["error"].as_str().unwrap().contains("already active"));

    // revoke: the token stops working at once; the name is free again
    let r = agents::admin_request(
        &sock,
        &serde_json::json!({ "op": "revoke", "target": "shop" }),
    )
    .unwrap();
    assert_eq!(r["ok"], true);
    assert_eq!(r["revoked"].as_array().unwrap().len(), 1);
    assert_eq!(r["revoked"][0]["prefix"], prefix);
    assert!(db
        .agent_token_lookup(&agents::hash(&token), chrono::Utc::now().timestamp())
        .unwrap()
        .is_none());

    // revoking again matches nothing (empty list, still ok)
    let r = agents::admin_request(
        &sock,
        &serde_json::json!({ "op": "revoke", "target": "shop" }),
    )
    .unwrap();
    assert_eq!(r["ok"], true);
    assert!(r["revoked"].as_array().unwrap().is_empty());

    h.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_rotate_grace_keeps_old_token_valid() {
    let (dir, db, h) = spawn_admin().await;
    let sock = dir.join("admin.sock");

    let r =
        agents::admin_request(&sock, &serde_json::json!({ "op": "add", "name": "mi" })).unwrap();
    let old_token = r["token"].as_str().unwrap().to_string();

    // grace 60 s: the old token stays valid for the grace, then dies
    let r = agents::admin_request(
        &sock,
        &serde_json::json!({ "op": "rotate", "name": "mi", "grace": "60s" }),
    )
    .unwrap();
    assert_eq!(r["ok"], true);
    let new_token = r["token"].as_str().unwrap().to_string();
    assert_ne!(new_token, old_token);
    assert_eq!(r["old"]["status"], "retiring");
    assert_eq!(r["id"], r["old"]["id"].as_i64().unwrap() + 1);

    let now = chrono::Utc::now().timestamp();
    assert!(
        db.agent_token_lookup(&agents::hash(&new_token), now)
            .unwrap()
            .is_some(),
        "new token valid at once"
    );
    assert!(
        db.agent_token_lookup(&agents::hash(&old_token), now + 30)
            .unwrap()
            .is_some(),
        "old token valid inside grace"
    );
    assert!(
        db.agent_token_lookup(&agents::hash(&old_token), now + 61)
            .unwrap()
            .is_none(),
        "old token dead after grace"
    );
    let rows = db.agent_token_list(now).unwrap();
    let old = rows.iter().find(|t| t.prefix == old_token[4..12]).unwrap();
    assert_eq!(old.status, "retiring");

    // grace 0 (default): the old token is revoked at once
    let r =
        agents::admin_request(&sock, &serde_json::json!({ "op": "rotate", "name": "mi" })).unwrap();
    assert_eq!(r["ok"], true);
    assert_eq!(r["old"]["status"], "revoked");
    assert!(db
        .agent_token_lookup(&agents::hash(&new_token), chrono::Utc::now().timestamp())
        .unwrap()
        .is_none());

    // rotating a name with no live token is an error
    let r = agents::admin_request(
        &sock,
        &serde_json::json!({ "op": "rotate", "name": "nope" }),
    )
    .unwrap();
    assert_eq!(r["ok"], false);

    h.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_socket_is_mode_0600() {
    let (dir, _db, h) = spawn_admin().await;
    let meta = std::fs::metadata(dir.join("admin.sock")).unwrap();
    let mode = meta.permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "socket must be 0600");
    h.abort();
}

#[tokio::test]
async fn admin_request_on_a_relative_socket_owned_by_this_user() {
    // the `<data_dir>` default is relative; the client checks the
    // server's uid and lets this user's own server answer.
    let (dir, _db, h) = spawn_admin().await;
    // Climb only to the common ancestor: under a deep cwd and TMPDIR the
    // path through / passes SUN_LEN (108 bytes).
    let cwd = std::env::current_dir().unwrap();
    let sock = dir.join("admin.sock");
    let common = cwd.ancestors().find(|a| sock.starts_with(a)).unwrap();
    let up = "../".repeat(cwd.strip_prefix(common).unwrap().components().count());
    let rel = std::path::PathBuf::from(up).join(sock.strip_prefix(common).unwrap());
    let r = tokio::task::spawn_blocking(move || {
        agents::admin_request(&rel, &serde_json::json!({ "op": "list" }))
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r["ok"], true, "{r}");
    h.abort();
}

#[test]
fn admin_request_missing_socket_is_a_not_running_error() {
    // with nothing to reach, the wait is exhausted (1.5 s here to
    // keep the suite fast; admin_request itself uses 10 s) and only then
    // the not-running error.
    let dir = tmp::TmpDir::new("ag");
    let start = std::time::Instant::now();
    let err = agents::admin_request_with_wait(
        &dir.join("admin.sock"),
        &serde_json::json!({ "op": "list" }),
        Duration::from_millis(1500),
    )
    .unwrap_err()
    .to_string();
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1400),
        "waited the full budget: {elapsed:?}"
    );
    assert!(
        err.starts_with("curlew is not running (nothing listening on"),
        "says where the store lives: {err}"
    );
    assert!(
        err.contains("tokens are managed by the running service"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_request_waits_for_a_late_socket() {
    // systemctl restart + `curlew token` immediately — the socket
    // appears ~0.7 s in; here it appears 1 s after the request starts and
    // the 1.5 s budget covers it.
    let dir = tmp::TmpDir::new("ag");
    let mut cfg = config::Config::default();
    cfg.agents.admin_socket = Some(dir.join("admin.sock"));
    let cfg = Arc::new(cfg);
    let db = Arc::new(Db::open(&dir.join("curlew.db")).unwrap());
    let (db2, cfg2) = (db.clone(), cfg.clone());
    let late = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        agents::serve_admin(db2, cfg2).await
    });
    // the request starts while the socket does not exist yet; run it on a
    // blocking thread so the runtime can run the delayed serve_admin
    let sock = dir.join("admin.sock");
    let res = tokio::task::spawn_blocking(move || {
        agents::admin_request_with_wait(
            &sock,
            &serde_json::json!({ "op": "add", "name": "mi" }),
            Duration::from_millis(1500),
        )
    });
    let r = res.await.unwrap().unwrap();
    assert_eq!(r["ok"], true, "the late socket serves the request: {r}");
    assert_eq!(r["name"], "mi");
    late.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_rejects_bad_names() {
    let (dir, _db, h) = spawn_admin().await;
    let sock = dir.join("admin.sock");
    let r = agents::admin_request(
        &sock,
        &serde_json::json!({ "op": "add", "name": "bad name/with:stuff" }),
    )
    .unwrap();
    assert_eq!(r["ok"], false);
    h.abort();
}

// Review fixes: revoke cuts off a retiring token too (revoke means now),
// and rotate inherits the old token's lifetime, budget and note.
#[tokio::test(flavor = "multi_thread")]
async fn admin_revoke_kills_retiring_and_rotate_inherits_settings() {
    let (dir, db, h) = spawn_admin().await;
    let sock = dir.join("admin.sock");

    let r = agents::admin_request(
        &sock,
        &serde_json::json!({ "op": "add", "name": "mi", "expires": "90d", "budget": 25, "note": "shop" }),
    )
    .unwrap();
    let old_token = r["token"].as_str().unwrap().to_string();

    let r = agents::admin_request(
        &sock,
        &serde_json::json!({ "op": "rotate", "name": "mi", "grace": "10m" }),
    )
    .unwrap();
    assert_eq!(r["ok"], true);
    let new_token = r["token"].as_str().unwrap().to_string();
    let now = chrono::Utc::now().timestamp();
    let rows = db.agent_token_list(now).unwrap();
    let new_row = rows.iter().find(|t| t.prefix == new_token[4..12]).unwrap();
    let lifetime = new_row.expires_at.expect("rotate keeps an expiry") - new_row.created_at;
    assert!(
        (90 * 86_400 - 5..=90 * 86_400 + 5).contains(&lifetime),
        "90 d lifetime inherited, got {lifetime}"
    );
    assert_eq!(new_row.budget_per_min, 25);
    assert_eq!(new_row.note, "shop");

    // revoke by name: the new AND the retiring old token die at once
    let r = agents::admin_request(
        &sock,
        &serde_json::json!({ "op": "revoke", "target": "mi" }),
    )
    .unwrap();
    assert_eq!(r["revoked"].as_array().unwrap().len(), 2, "{r}");
    let now = chrono::Utc::now().timestamp();
    assert!(
        db.agent_token_lookup(&agents::hash(&old_token), now)
            .unwrap()
            .is_none(),
        "retiring token cut off"
    );
    assert!(db
        .agent_token_lookup(&agents::hash(&new_token), now)
        .unwrap()
        .is_none());

    h.abort();
}

#[test]
fn new_token_is_cwa_plus_64_hex_and_hashes_the_whole_token() {
    let (token, prefix, hash) = agents::new_token();
    let hex_tok = token.strip_prefix("cwa_").expect("cwa_ prefix");
    assert_eq!(hex_tok.len(), 64, "32 random bytes: {token}");
    assert!(hex_tok
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert_eq!(prefix, &hex_tok[..8]);
    assert_eq!(
        hash,
        agents::hash(&token),
        "the store keeps sha256 of the whole token"
    );
    // two mints differ
    let (t2, p2, h2) = agents::new_token();
    assert_ne!(token, t2);
    assert_ne!(prefix, p2);
    assert_ne!(hash, h2);
}

#[test]
fn hash_is_deterministic_sha256_hex() {
    let a = agents::hash("cwa_00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff");
    let b = agents::hash("cwa_00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff");
    assert_eq!(a, b);
    assert_eq!(a.len(), 64);
    assert_ne!(
        a,
        agents::hash("cwa_00112233445566778899aabbccddeeff00112233445566778899aabbccddeef0")
    );
}

#[test]
fn parse_duration_or_never_rejects_garbage() {
    assert!(agents::parse_duration_or_never("banana").is_err());
    assert!(agents::parse_duration_or_never("").is_err());
    assert!(
        agents::parse_duration_or_never("NeveR").is_err(),
        "never is exact"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_budget_accepts_numeric_strings_and_rejects_garbage() {
    let (dir, db, h) = spawn_admin().await;
    let sock = dir.join("admin.sock");

    // a numeric string and a JSON number are both accepted
    for (name, b) in [("b1", serde_json::json!("5")), ("b2", serde_json::json!(7))] {
        let r = agents::admin_request(
            &sock,
            &serde_json::json!({ "op": "add", "name": name, "budget": b }),
        )
        .unwrap();
        assert_eq!(r["ok"], true, "{name} {b}: {r}");
    }
    let rows = db.agent_token_list(chrono::Utc::now().timestamp()).unwrap();
    let b1 = rows.iter().find(|t| t.name == "b1").unwrap();
    let b2 = rows.iter().find(|t| t.name == "b2").unwrap();
    assert_eq!(b1.budget_per_min, 5, "the string budget was stored");
    assert_eq!(b2.budget_per_min, 7);

    // garbage and non-integral numbers are errors, never a silent default
    for (b, why) in [
        (serde_json::json!("x"), "must be a number"),
        (serde_json::json!(2.5), "whole number"),
        (serde_json::json!(true), "a number"),
    ] {
        let r = agents::admin_request(
            &sock,
            &serde_json::json!({ "op": "add", "name": "bad", "budget": b }),
        )
        .unwrap();
        assert_eq!(r["ok"], false, "{b}");
        let e = r["error"].as_str().unwrap_or("");
        assert!(e.contains(why), "{b}: {e}");
    }
    h.abort();
}
