// Integration tests for pushover ack-link minting/consumption (single-use,
// TTL) via the real Db. The Pushover HTTP delivery itself posts to a
// hardcoded api.pushover.net URL and is covered by the UI suite's
// disabled-delivery path instead.
#[path = "mods/config.rs"]
mod config;
#[path = "mods/db.rs"]
mod db;
#[path = "mods/narrate.rs"]
mod narrate;
#[path = "mods/notify.rs"]
mod notify;
#[path = "mods/pushover.rs"]
mod pushover;
#[path = "common/tmp.rs"]
mod tmp;

use std::sync::Arc;

use config::Config;
use db::Db;

fn setup(tag: &str, public_url: &str) -> (tmp::TmpDir, Arc<Db>, pushover::Pushover) {
    let dir = tmp::TmpDir::new(&format!("push-{}", tag));
    let db = Arc::new(Db::open(&dir.join("push.db")).unwrap());
    let mut cfg = Config {
        public_url: public_url.into(),
        ..Default::default()
    };
    cfg.pushover.app_token = "tok".into();
    cfg.pushover.users = vec!["u1".into()];
    let pover = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    (dir, db, pover)
}

#[test]
fn enabled_requires_token_and_recipients() {
    let (_p, db, p) = setup("enabled", "http://10.0.0.10:8787");
    assert!(p.enabled());
    let mut cfg = Config::default();
    cfg.pushover.app_token = "tok".into(); // no users
    let p2 = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    assert!(!p2.enabled());
}

#[test]
fn mint_link_format_and_single_use() {
    let (_p, _db, p) = setup("mint", "http://10.0.0.10:8787");
    let link = p.mint_ack_link("rule1", "web1").expect("link");
    // deep link shape: <public_url>/alerts/<rule>/<entity>/ack?token=<hex>
    let rest = link
        .strip_prefix("http://10.0.0.10:8787/alerts/rule1/web1/ack?token=")
        .expect("shape");
    assert_eq!(rest.len(), 32, "token must be 16 bytes of hex: {link}");
    assert!(rest.chars().all(|c| c.is_ascii_hexdigit()));

    // the link is single-use and maps back to the same rule/entity
    let first = p.consume_ack_token(rest);
    assert_eq!(first, Some((vec!["rule1".to_string()], "web1".to_string())));
    assert_eq!(p.consume_ack_token(rest), None);
}

#[test]
fn wrong_token_is_rejected() {
    let (_p, _db, p) = setup("wrong", "http://10.0.0.10:8787");
    p.mint_ack_link("rule1", "web1").unwrap();
    assert_eq!(p.consume_ack_token(&"0".repeat(32)), None);
    // a truncated / malformed token must not panic
    assert_eq!(p.consume_ack_token("zz"), None);
}

#[test]
fn token_expiry_enforced_by_store() {
    let (_p, db, p) = setup("expiry", "http://10.0.0.10:8787");
    // a token whose TTL already elapsed is never consumable
    let now = chrono::Utc::now().timestamp();
    db.insert_ack_token("expired-hash", "rule1", "web1", now - 4000, 300)
        .unwrap();
    assert_eq!(db.use_ack_token("expired-hash", now).unwrap(), None);

    // a fresh token still works in the same store
    let link = p.mint_ack_link("rule1", "web1").unwrap();
    let tok = link.split("token=").nth(1).unwrap();
    assert_eq!(
        p.consume_ack_token(tok),
        Some((vec!["rule1".to_string()], "web1".to_string()))
    );
}

#[test]
fn no_public_url_means_no_link() {
    let (_p, _db, p) = setup("nourl", "");
    assert!(p.mint_ack_link("r", "e").is_none());
}

/* ---------------- outbox, backoff, dedupe ---------------- */

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn outbox_harness(tag: &str, api: &str) -> (tmp::TmpDir, Arc<Db>, pushover::Pushover) {
    let dir = tmp::TmpDir::new(&format!("outbox-{}", tag));
    let db = Arc::new(Db::open(&dir.join("outbox.db")).unwrap());
    let mut cfg = Config::default();
    cfg.pushover.app_token = "tok".into();
    cfg.pushover.users = vec!["u1".into()];
    cfg.pushover.api_url = api.into();
    let pover = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    (dir, db, pover)
}

#[tokio::test]
async fn outbox_delivers_due_message_and_drops_it_from_due() {
    let push = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/1/messages.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "status": 1, "id": "m1" })),
        )
        .mount(&push)
        .await;
    let api = format!("{}/1/messages.json", push.uri());
    let (_t, db, pover) = outbox_harness("deliver", &api);
    let now = chrono::Utc::now().timestamp();
    db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    let (sent, failed) = pover.process_outbox(10).await;
    assert_eq!((sent, failed), (1, 0));
    let reqs = push.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "one HTTP delivery");
    assert!(
        db.due_pushes(now + 99_999, 10).unwrap().is_empty(),
        "delivered rows are not due"
    );
    // delivery is not repeated: a second sweep finds nothing
    let (sent2, _) = pover.process_outbox(10).await;
    assert_eq!(sent2, 0);
}

#[tokio::test]
async fn outbox_failure_waits_out_backoff_then_delivers() {
    // Failing API: the first attempt lands and fails.
    let bad = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/1/messages.json"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({ "status": 0 })))
        .mount(&bad)
        .await;
    let bad_api = format!("{}/1/messages.json", bad.uri());
    let (_t, db, pover_bad) = outbox_harness("backoff", &bad_api);
    let now = chrono::Utc::now().timestamp();
    db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    let (sent, failed) = pover_bad.process_outbox(10).await;
    assert_eq!((sent, failed), (0, 1));

    // The retry is scheduled 30 s out: nothing is due right now. This is
    // the deliberate replacement for the old accidental every-30 s retry.
    let due_now = db.due_pushes(now, 10).unwrap();
    assert!(
        due_now.is_empty(),
        "retry must not be due before its backoff"
    );
    let id = {
        let all = db.due_pushes(now + 29, 10).unwrap();
        assert_eq!(all.len(), 0, "still not due at 29 s");
        let all = db.due_pushes(now + 31, 10).unwrap();
        assert_eq!(all.len(), 1, "due at 31 s");
        all[0].id
    };
    assert_eq!(db.due_pushes(now + 31, 10).unwrap()[0].attempts, 1);

    // The backend comes back: make the retry due and deliver via a healthy
    // API — a fresh Pushover over the same outbox, as after a restart.
    db.outbox_fail(id, 1, now - 1).unwrap();
    let good = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/1/messages.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "status": 1, "id": "m2" })),
        )
        .mount(&good)
        .await;
    let mut cfg = Config::default();
    cfg.pushover.app_token = "tok".into();
    cfg.pushover.users = vec!["u1".into()];
    cfg.pushover.api_url = format!("{}/1/messages.json", good.uri());
    let pover = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    let (sent2, failed2) = pover.process_outbox(10).await;
    assert_eq!((sent2, failed2), (1, 0));
    assert!(db
        .due_pushes(chrono::Utc::now().timestamp() + 99_999, 10)
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn outbox_dedupes_a_pending_instance_but_not_other_states() {
    let (_t, db, _pover) = outbox_harness("dedupe", "http://127.0.0.1:1/1/messages.json");
    let now = chrono::Utc::now().timestamp();
    db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    // Same instance: the repeat path's second queue is skipped.
    let n = pushover::Pushover::new(
        {
            let mut c = Config::default();
            c.pushover.app_token = "t".into();
            c.pushover.users = vec!["u".into()];
            Arc::new(c)
        },
        Arc::clone(&db),
    );
    n.queue("r1", "web1", "firing", "s2", "m2", "page", None)
        .unwrap();
    assert_eq!(
        db.pending_pushes("r1", "web1", "firing").unwrap(),
        1,
        "no duplicate for a pending instance"
    );
    // A different state (the resolve notification) is not the same message.
    n.queue("r1", "web1", "resolved", "s3", "m3", "warn", None)
        .unwrap();
    assert_eq!(db.pending_pushes("r1", "web1", "resolved").unwrap(), 1);
}

#[tokio::test]
async fn outbox_is_persisted_across_reopen() {
    let (t, db, _pover) = outbox_harness("persist", "http://127.0.0.1:1/1/messages.json");
    let now = chrono::Utc::now().timestamp();
    db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    drop(db);
    let db2 = Arc::new(Db::open(&t.join("outbox.db")).unwrap());
    let due = db2.due_pushes(now + 10, 10).unwrap();
    assert_eq!(due.len(), 1, "the queue survives a restart");
    assert_eq!(due[0].summary, "s");
}

#[test]
fn group_link_points_at_first_rule_and_acks_every_id() {
    let (_p, _db, p) = setup("grouplink", "http://10.0.0.10:8787/");
    assert!(
        p.mint_group_ack_link("web1", &[]).is_none(),
        "no rules: no link"
    );
    let link = p
        .mint_group_ack_link("web1", &["r1".into(), "r2".into()])
        .expect("link");
    assert!(
        link.starts_with("http://10.0.0.10:8787/alerts/r1/web1/ack?token="),
        "the trailing slash is trimmed and the first rule leads: {link}"
    );
    let tok = link.split("token=").nth(1).unwrap();
    assert_eq!(
        p.consume_ack_token(tok),
        Some((vec!["r1".to_string(), "r2".to_string()], "web1".to_string()))
    );
}

#[tokio::test]
async fn send_rejects_http_200_with_a_zero_status_body() {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "status": 0, "errors": ["invalid token"] })),
        )
        .mount(&api)
        .await;
    let (_t, _db, pover) = outbox_harness("zerostatus", &api.uri());
    let err = pover
        .send("s", "m", "page", None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("rejected"), "{err}");
}

#[tokio::test]
async fn send_omits_the_url_fields_without_a_link() {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "status": 1 })))
        .mount(&api)
        .await;
    let (_t, _db, pover) = outbox_harness("urlfields", &api.uri());
    pover.send("s", "m", "page", None).await.unwrap();
    assert_eq!(
        pover
            .send("s", "m", "page", Some("http://x/ack"))
            .await
            .unwrap(),
        1
    );
    let reqs = api.received_requests().await.unwrap();
    assert!(
        !reqs[0].body.windows(4).any(|w| w == b"url="),
        "no link: no url field"
    );
    assert!(
        reqs[1].body.windows(9).any(|w| w == b"url_title"),
        "a link carries url and url_title"
    );
}

#[tokio::test]
async fn delivery_and_usage_counters_land_in_sqlite() {
    let good = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "status": 1 })))
        .mount(&good)
        .await;
    let (_t, db, pover) = outbox_harness("counters", &format!("{}/1/messages.json", good.uri()));
    let now = chrono::Utc::now().timestamp();
    db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    assert_eq!(pover.process_outbox(10).await, (1, 0));

    assert_eq!(
        db.counter(
            "curlew_notifications_total",
            "channel=\"pushover\",outcome=\"delivered\""
        )
        .unwrap(),
        1
    );
    // Per-day Pushover usage: messages x users reached — exactly one.
    let day_rows: Vec<(String, i64)> = db
        .counters()
        .unwrap()
        .into_iter()
        .filter(|(n, _, _)| n == pushover::PUSHOVER_DAY)
        .map(|(_, l, v)| (l, v))
        .collect();
    assert!(
        day_rows.iter().all(|(l, _)| l.starts_with("day=\"")),
        "{day_rows:?}"
    );
    assert_eq!(
        day_rows.iter().map(|(_, v)| v).sum::<i64>(),
        1,
        "{day_rows:?}"
    );
    assert_eq!(
        db.counter("curlew_pushover_messages_total", "severity=\"page\"")
            .unwrap(),
        1
    );

    // A failed attempt counts as failed, not delivered.
    let bad = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&bad)
        .await;
    let mut cfg = Config::default();
    cfg.pushover.app_token = "tok".into();
    cfg.pushover.users = vec!["u1".into()];
    cfg.pushover.api_url = bad.uri();
    let pover2 = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    db.queue_push(now, "r2", "web1", "firing", "s", "m", "warn", None, now)
        .unwrap();
    assert_eq!(pover2.process_outbox(10).await, (0, 1));
    assert_eq!(
        db.counter(
            "curlew_notifications_total",
            "channel=\"pushover\",outcome=\"failed\""
        )
        .unwrap(),
        1
    );
}
