// Integration tests for notification channels: routing (rule > entity > default),
// webhook/Slack/email senders, and the webhook-as-Pushover-fallback in the
// outbox. HTTP is faked with wiremock; email uses a stub MTA script.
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

use std::collections::BTreeMap;
use std::sync::Arc;

use config::{Config, EmailConfig, NotificationsConfig, RouteConfig, SlackConfig, WebhookConfig};
use db::Db;
use notify::Outbound;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn cfg_base() -> Config {
    let mut c = Config::default();
    c.pushover.app_token = "tok".into();
    c.pushover.users = vec!["u1".into()];
    c
}

fn outbound() -> Outbound {
    Outbound {
        rule_id: "host.temp.high".into(),
        entity: "web1".into(),
        state: "firing".into(),
        summary: "web1 is running hot (71.0 °C)".into(),
        message: "the temperature stayed above 68 °C for 5 minutes".into(),
        severity: "page".into(),
        link: Some("http://10.0.0.10:8787/alerts/r/web1/ack?token=ab".into()),
        at: 1_700_000_000,
    }
}

fn notif() -> NotificationsConfig {
    let mut n = NotificationsConfig {
        webhook: Some(WebhookConfig {
            url: "http://wh.example/hook".into(),
        }),
        ..Default::default()
    };
    n.slack = Some(SlackConfig {
        webhook_url: "http://slack.example/hook".into(),
    });
    n.email = Some(EmailConfig {
        command: vec!["/usr/bin/true".into()],
        from: "curlew@host".into(),
        to: "ops@example.com".into(),
    });
    n
}

/* ---------------- routing ---------------- */

#[test]
fn default_list_is_pushover() {
    let n = NotificationsConfig::default();
    assert_eq!(notify::resolve(&n, "r1", "web1", "page"), vec!["pushover"]);
}

#[test]
fn route_by_rule_beats_entity_and_default() {
    let mut n = notif();
    n.routes = BTreeMap::from([
        (
            "host.temp.high".to_string(),
            RouteConfig {
                channels: vec!["slack".into()],
                quiet: None,
            },
        ),
        (
            "web1".to_string(),
            RouteConfig {
                channels: vec!["webhook".into()],
                quiet: None,
            },
        ),
    ]);
    // rule wins
    assert_eq!(
        notify::resolve(&n, "host.temp.high", "web1", "page"),
        vec!["slack"]
    );
    // else entity
    assert_eq!(
        notify::resolve(&n, "other.rule", "web1", "page"),
        vec!["webhook"]
    );
    // else default
    assert_eq!(
        notify::resolve(&n, "other.rule", "other", "page"),
        vec!["pushover"]
    );
}

#[test]
fn unconfigured_and_unknown_channels_are_dropped() {
    let mut n = NotificationsConfig {
        // webhook/slack/email not configured; pagerduty unknown
        default_channels: vec![
            "webhook".into(),
            "pagerduty".into(),
            "slack".into(),
            "pushover".into(),
        ],
        ..Default::default()
    };
    assert_eq!(notify::resolve(&n, "r1", "web1", "page"), vec!["pushover"]);
    // duplicates collapse, order preserved
    n.webhook = Some(WebhookConfig {
        url: "http://x".into(),
    });
    n.default_channels = vec!["webhook".into(), "webhook".into(), "pushover".into()];
    assert_eq!(
        notify::resolve(&n, "r1", "web1", "page"),
        vec!["webhook", "pushover"]
    );
}

#[test]
fn any_active_reflects_any_configured_channel() {
    let mut c = Config::default();
    assert!(!notify::any_active(&c), "nothing configured");
    c.pushover.app_token = "tok".into();
    c.pushover.users = vec!["u1".into()];
    assert!(notify::any_active(&c), "pushover only");
    let mut c2 = Config::default();
    c2.notifications.webhook = Some(WebhookConfig {
        url: "http://x".into(),
    });
    assert!(notify::any_active(&c2), "webhook only");
    let mut c3 = Config::default();
    c3.notifications.email = Some(EmailConfig {
        command: vec!["true".into()],
        from: String::new(),
        to: "a@b".into(),
    });
    assert!(notify::any_active(&c3), "email only");
}

/* ---------------- webhook + slack senders ---------------- */

#[tokio::test]
async fn webhook_posts_event_json_and_accepts_2xx() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let out = outbound();
    notify::send_webhook(
        &reqwest::Client::new(),
        &format!("{}/hook", server.uri()),
        &out,
    )
    .await
    .expect("2xx is success");
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(body["rule_id"], "host.temp.high");
    assert_eq!(body["entity"], "web1");
    assert_eq!(body["state"], "firing");
    assert_eq!(body["severity"], "page");
    assert_eq!(body["title"], "web1 is running hot (71.0 °C)");
    assert_eq!(body["ts"], 1_700_000_000);
    assert!(body["link"].as_str().unwrap().contains("token="));
}

#[tokio::test]
async fn webhook_rejects_non_2xx() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    assert!(
        notify::send_webhook(&reqwest::Client::new(), &server.uri(), &outbound())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn slack_posts_text_block_and_requires_ok() {
    let ok = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&ok)
        .await;
    notify::send_slack(&reqwest::Client::new(), &ok.uri(), &outbound())
        .await
        .expect("200 ok");
    let reqs = ok.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    let text = body["text"].as_str().unwrap();
    assert!(
        text.contains("web1 is running hot (71.0 °C)"),
        "summary with a number: {text}"
    );
    assert!(text.contains("68 °C"), "description: {text}");

    // Slack's failure mode: 200 with an error body
    let err = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("invalid_payload"))
        .mount(&err)
        .await;
    assert!(
        notify::send_slack(&reqwest::Client::new(), &err.uri(), &outbound())
            .await
            .is_err()
    );
}

/* ---------------- email via a stub MTA ---------------- */

#[test]
fn email_pipes_rfc822_message_to_the_mta_command() {
    let dir = tmp::TmpDir::new("mail");
    let mta = dir.join("fake-sendmail");
    let sink = dir.join("mail.txt");
    // the stub records its argv, then dumps stdin to a fixed path
    let argv = dir.join("argv.txt");
    std::fs::write(
        &mta,
        format!(
            "#!/bin/sh\necho \"$@\" > {}\ncat > {}\n",
            argv.display(),
            sink.display()
        ),
    )
    .unwrap();
    // Run through sh, never exec'd: a parallel fork can hold the fresh file's
    // write fd and make the exec fail with ETXTBSY.
    let email_cfg = EmailConfig {
        command: vec![
            "sh".into(),
            mta.display().to_string(),
            "-t".into(),
            "-i".into(),
        ],
        from: "curlew@host".into(),
        to: "ops@example.com".into(),
    };
    notify::send_email(&email_cfg, &outbound()).expect("sendmail exit 0");
    let mail = std::fs::read_to_string(&sink).unwrap();
    assert!(mail.starts_with("From: curlew@host\n"), "{}", mail);
    assert!(mail.contains("To: ops@example.com"), "{}", mail);
    assert!(
        mail.contains("Subject: [curlew] web1 is running hot (71.0 °C)"),
        "{}",
        mail
    );
    assert!(
        mail.contains("the temperature stayed above 68 °C for 5 minutes"),
        "{}",
        mail
    );
    assert!(mail.contains("token=ab"), "deep link in body: {mail}");
    // the MTA gets its argv (sendmail needs -t to read recipients).
    assert_eq!(std::fs::read_to_string(&argv).unwrap().trim(), "-t -i");

    // CR/LF in a summary or address cannot inject a header.
    let mut evil = outbound();
    evil.summary = "hot\r\nBcc: attacker@example.com".into();
    let cfg2 = EmailConfig {
        to: "ops@example.com\nBcc: x@y".into(),
        ..email_cfg.clone()
    };
    notify::send_email(&cfg2, &evil).expect("sent");
    let mail = std::fs::read_to_string(&sink).unwrap();
    let headers = mail.split("\n\n").next().unwrap();
    assert!(
        !headers.lines().any(|l| l.starts_with("Bcc:")),
        "header injected: {headers}"
    );
    assert_eq!(
        headers.lines().count(),
        4,
        "From, To, Subject, Content-Type only: {headers}"
    );
}

#[test]
fn email_missing_recipient_or_command_is_a_clean_error() {
    let no_to = EmailConfig {
        command: vec!["true".into()],
        from: String::new(),
        to: String::new(),
    };
    assert!(notify::send_email(&no_to, &outbound()).is_err());
    let no_cmd = EmailConfig {
        command: vec!["/nonexistent/sendmail-xyz".into()],
        from: "a@b".into(),
        to: "ops@example.com".into(),
    };
    assert!(notify::send_email(&no_cmd, &outbound()).is_err());
}

/* ---------------- outbox: fan-out and webhook fallback ---------------- */

fn outbox_harness(tag: &str, api: &str) -> (tmp::TmpDir, Arc<Db>, pushover::Pushover) {
    let dir = tmp::TmpDir::new(&format!("outbox-{tag}"));
    let db = Arc::new(Db::open(&dir.join("outbox.db")).unwrap());
    let mut cfg = cfg_base();
    cfg.pushover.api_url = api.into();
    let pover = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    (dir, db, pover)
}

#[tokio::test]
async fn outbox_falls_back_to_webhook_when_pushover_fails() {
    // Pushover is down; a webhook is configured but not in the default
    // route — the fallback must carry the message.
    let bad = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&bad)
        .await;
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hook)
        .await;
    let (_t, db, _pover) = outbox_harness("fallback", &format!("{}/1/messages.json", bad.uri()));
    {
        // rebuild Pushover with the fallback webhook configured
        let mut cfg = cfg_base();
        cfg.pushover.api_url = format!("{}/1/messages.json", bad.uri());
        cfg.notifications.webhook = Some(WebhookConfig {
            url: format!("{}/hook", hook.uri()),
        });
        let pover = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
        let now = chrono::Utc::now().timestamp();
        db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
            .unwrap();
        let (sent, failed) = pover.process_outbox(10).await;
        assert_eq!((sent, failed), (1, 0), "webhook fallback delivers the row");
        let reqs = hook.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1, "exactly one webhook POST");
        assert!(db.due_pushes(now + 99_999, 10).unwrap().is_empty());
    }
}

#[tokio::test]
async fn outbox_retries_when_no_channel_succeeds() {
    let bad = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&bad)
        .await;
    let bad_hook = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&bad_hook)
        .await;
    let (_t, db, _unused) = outbox_harness("alloff", &format!("{}/1/messages.json", bad.uri()));
    let mut cfg = cfg_base();
    cfg.pushover.api_url = format!("{}/1/messages.json", bad.uri());
    // webhook both routed AND the fallback target; it fails too
    cfg.notifications.webhook = Some(WebhookConfig {
        url: bad_hook.uri().to_string(),
    });
    let pover = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    let now = chrono::Utc::now().timestamp();
    db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    let (sent, failed) = pover.process_outbox(10).await;
    assert_eq!((sent, failed), (0, 1));
    // The backoff counts from when the outbox ran, which may be a second after `now`.
    assert_eq!(
        db.due_pushes(chrono::Utc::now().timestamp() + 31, 10)
            .unwrap()[0]
            .attempts,
        1,
        "backoff schedules the retry"
    );
}

#[tokio::test]
async fn outbox_fans_out_to_routed_channels() {
    // Route the rule to webhook + slack; Pushover is not in the route.
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/h"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hook)
        .await;
    let slack = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
        .mount(&slack)
        .await;
    let (_t, db, _unused) = outbox_harness("fanout", "http://127.0.0.1:1/never");
    let mut cfg = cfg_base();
    cfg.pushover.api_url = "http://127.0.0.1:1/never".into();
    cfg.notifications.webhook = Some(WebhookConfig {
        url: format!("{}/h", hook.uri()),
    });
    cfg.notifications.slack = Some(SlackConfig {
        webhook_url: slack.uri(),
    });
    let mut routes = BTreeMap::new();
    routes.insert(
        "r1".to_string(),
        RouteConfig {
            channels: vec!["webhook".into(), "slack".into()],
            quiet: None,
        },
    );
    cfg.notifications.routes = routes;
    let pover = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    let now = chrono::Utc::now().timestamp();
    db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    let (sent, failed) = pover.process_outbox(10).await;
    assert_eq!((sent, failed), (1, 0));
    assert_eq!(
        hook.received_requests().await.unwrap().len(),
        1,
        "webhook reached"
    );
    assert_eq!(
        slack.received_requests().await.unwrap().len(),
        1,
        "slack reached"
    );
}

/* ---------------- one message per due group ---------------- */

/// Decode a Pushover form body (percent + '+') into a field map.
fn form_fields(body: &[u8]) -> std::collections::HashMap<String, String> {
    let pct = |s: &str| -> String {
        let b = s.as_bytes();
        let mut out: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                b'%' if i + 2 < b.len() => match u8::from_str_radix(
                    std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("xx"),
                    16,
                ) {
                    Ok(n) => {
                        out.push(n);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        i += 1;
                    }
                },
                c => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let mut map = std::collections::HashMap::new();
    for pair in String::from_utf8_lossy(body).split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(pct(k), pct(v));
    }
    map
}

#[tokio::test]
async fn grouped_firing_for_one_entity_is_one_message() {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/1/messages.json"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "status": 1, "id": "x" })),
        )
        .mount(&api)
        .await;
    let api_url = format!("{}/1/messages.json", api.uri());
    let (_t, db, _unused) = outbox_harness("group", &api_url);
    let mut cfg = cfg_base();
    cfg.pushover.api_url = api_url;
    cfg.public_url = "http://10.0.0.10:8787".into();
    let pover = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    let now = chrono::Utc::now().timestamp();
    // Three alerts due together for web1 (page + two warns), one for web-1,
    // plus an info row and a resolved row for web1.
    db.queue_push(
        now,
        "host.temp.high",
        "web1",
        "firing",
        "web1 is running hot (73.3 \u{00b0}C)",
        "the temperature stayed above 68 \u{00b0}C for 5 minutes",
        "page",
        None,
        now,
    )
    .unwrap();
    db.queue_push(
        now,
        "disk.full",
        "web1",
        "firing",
        "web1 disk is 91% full",
        "the root filesystem is close",
        "warn",
        None,
        now,
    )
    .unwrap();
    db.queue_push(
        now,
        "load.high",
        "web1",
        "firing",
        "web1 load is 7.2",
        "the load stayed above 4",
        "warn",
        None,
        now,
    )
    .unwrap();
    db.queue_push(
        now,
        "web.errors",
        "web-1",
        "firing",
        "web-1 is erroring (53 in 100)",
        "the error rate stayed high",
        "warn",
        None,
        now,
    )
    .unwrap();
    db.queue_push(
        now,
        "scrape.slow",
        "web1",
        "firing",
        "web1 scrape is slow (3.1 s)",
        "the scrape lagged",
        "info",
        None,
        now,
    )
    .unwrap();
    db.queue_push(
        now,
        "old.down",
        "web1",
        "resolved",
        "web1 is back up",
        "the probe recovered",
        "warn",
        None,
        now,
    )
    .unwrap();
    let (sent, failed) = pover.process_outbox(10).await;
    assert_eq!((sent, failed), (6, 0), "six rows delivered");
    let reqs = api.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 4, "one Pushover message per group");
    let fields: Vec<std::collections::HashMap<String, String>> =
        reqs.iter().map(|r| form_fields(&r.body)).collect();
    let find = |needle: &str| {
        fields.iter().find(|f| {
            f.get("message")
                .map(|m| m.contains(needle))
                .unwrap_or(false)
        })
    };
    // The web1 group: page first (worst), warns in queue order.
    let grouped = find("and 2 more").expect("the grouped web1 message");
    assert!(
        grouped["message"].starts_with("web1 is running hot (73.3 \u{00b0}C) and 2 more\n"),
        "{}",
        grouped["message"]
    );
    assert!(
        grouped["message"].contains("web1 disk is 91% full"),
        "{}",
        grouped["message"]
    );
    assert!(
        grouped["message"].contains("web1 load is 7.2"),
        "{}",
        grouped["message"]
    );
    // The deep link acks every rule in the group.
    let tok = grouped["url"]
        .split("token=")
        .nth(1)
        .expect("deep link with a token");
    let (rules, entity) = pover.consume_ack_token(tok).expect("group token consumed");
    assert_eq!(entity, "web1");
    assert_eq!(
        rules,
        vec!["host.temp.high", "disk.full", "load.high"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
    );
    // A 1-row group is exactly the old single message: summary + \n + message.
    let web = find("web-1 is erroring").expect("the web-1 message");
    assert_eq!(
        web["message"],
        "web-1 is erroring (53 in 100)\nthe error rate stayed high"
    );
    // The info and the resolved rows are their own messages.
    assert!(
        find("web1 scrape is slow (3.1 s)\n").is_some(),
        "info row is its own message"
    );
    assert!(
        find("web1 is back up\nthe probe recovered").is_some(),
        "resolved row is its own message"
    );
    assert_eq!(db.outbox_depth().unwrap(), 0, "every outbox row delivered");
}

#[tokio::test]
async fn grouped_failure_retries_every_row() {
    let bad = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&bad)
        .await;
    let (_t, db, _unused) = outbox_harness("groupfail", &format!("{}/1/messages.json", bad.uri()));
    let mut cfg = cfg_base();
    cfg.pushover.api_url = format!("{}/1/messages.json", bad.uri());
    let pover = pushover::Pushover::new(Arc::new(cfg), Arc::clone(&db));
    let now = chrono::Utc::now().timestamp();
    db.queue_push(
        now, "r-page", "web1", "firing", "s1", "m", "page", None, now,
    )
    .unwrap();
    db.queue_push(
        now, "r-warn1", "web1", "firing", "s2", "m", "warn", None, now,
    )
    .unwrap();
    db.queue_push(
        now, "r-warn2", "web1", "firing", "s3", "m", "warn", None, now,
    )
    .unwrap();
    let (sent, failed) = pover.process_outbox(10).await;
    assert_eq!((sent, failed), (0, 3), "the whole group failed");
    // Nothing is due before the backoff; at 31 s every row is due again
    // with its own attempts counter bumped to 1.
    assert!(
        db.due_pushes(now, 10).unwrap().is_empty(),
        "no row is due before the backoff"
    );
    let again = db.due_pushes(now + 31, 10).unwrap();
    assert_eq!(again.len(), 3, "all three rows stay in the outbox");
    for m in &again {
        assert_eq!(m.attempts, 1, "each row kept its own attempt count");
    }
    assert_eq!(
        db.outbox_depth().unwrap(),
        3,
        "outbox depth equals the rows queued"
    );
}

/* ---------------- info severity, severity routes, quiet windows ---------------- */

fn quiet_london() -> config::QuietWindow {
    config::QuietWindow {
        from: "23:00".into(),
        to: "07:00".into(),
        tz: "Europe/London".into(),
    }
}

#[test]
fn severity_route_applies_after_rule_and_entity() {
    let mut n = notif();
    n.routes.insert(
        "severity:info".into(),
        RouteConfig {
            channels: vec!["slack".into()],
            quiet: None,
        },
    );
    n.routes.insert(
        "web1".into(),
        RouteConfig {
            channels: vec!["webhook".into()],
            quiet: None,
        },
    );
    // entity route beats the severity route
    assert_eq!(notify::resolve(&n, "r1", "web1", "info"), vec!["webhook"]);
    // severity route beats the default
    assert_eq!(notify::resolve(&n, "r1", "db1", "info"), vec!["slack"]);
    assert_eq!(notify::resolve(&n, "r1", "db1", "page"), vec!["pushover"]);
}

#[test]
fn quiet_window_wraps_midnight_and_honours_dst() {
    use chrono::TimeZone;
    let q = quiet_london();
    let london = |y, m, d, h, mi| {
        chrono_tz::Europe::London
            .with_ymd_and_hms(y, m, d, h, mi, 0)
            .single()
            .unwrap()
            .timestamp()
    };
    // Summer (BST, UTC+1): 23:30 local is inside; ends 07:00 local next day.
    let t = london(2026, 7, 1, 23, 30);
    assert_eq!(q.end_if_inside(t), Some(london(2026, 7, 2, 7, 0)));
    // 02:00 local is inside; ends 07:00 the same day.
    assert_eq!(
        q.end_if_inside(london(2026, 7, 2, 2, 0)),
        Some(london(2026, 7, 2, 7, 0))
    );
    // 12:00 local is outside; 07:00 exactly is outside (the window is [from, to)).
    assert_eq!(q.end_if_inside(london(2026, 7, 2, 12, 0)), None);
    assert_eq!(q.end_if_inside(london(2026, 7, 2, 7, 0)), None);
    // Winter (GMT): 22:30 UTC = 22:30 local is outside; in summer 22:30 UTC
    // is 23:30 local and inside — the zone, not a fixed offset, decides.
    let winter_2230_utc = chrono::Utc
        .with_ymd_and_hms(2026, 1, 10, 22, 30, 0)
        .unwrap()
        .timestamp();
    let summer_2230_utc = chrono::Utc
        .with_ymd_and_hms(2026, 7, 10, 22, 30, 0)
        .unwrap()
        .timestamp();
    assert_eq!(q.end_if_inside(winter_2230_utc), None);
    assert!(q.end_if_inside(summer_2230_utc).is_some());
}

#[test]
fn quiet_holds_info_only() {
    let mut n = notif();
    n.routes.insert(
        "severity:info".into(),
        RouteConfig {
            channels: vec!["pushover".into()],
            quiet: Some(quiet_london()),
        },
    );
    n.routes.insert(
        "r-page".into(),
        RouteConfig {
            channels: vec!["pushover".into()],
            quiet: Some(quiet_london()),
        },
    );
    use chrono::TimeZone;
    let night = chrono_tz::Europe::London
        .with_ymd_and_hms(2026, 7, 2, 2, 0, 0)
        .single()
        .unwrap()
        .timestamp();
    let seven = chrono_tz::Europe::London
        .with_ymd_and_hms(2026, 7, 2, 7, 0, 0)
        .single()
        .unwrap()
        .timestamp();
    assert_eq!(notify::not_before(&n, "r1", "web1", "info", night), seven);
    // A page is never held, even on a route that has a quiet window.
    assert_eq!(
        notify::not_before(&n, "r-page", "web1", "page", night),
        night
    );
    assert_eq!(notify::not_before(&n, "r1", "web1", "warn", night), night);
}

#[test]
fn bad_quiet_or_severity_route_is_a_config_error() {
    let dir = tmp::TmpDir::new("quietcfg");
    let write = |body: &str| {
        let p = dir.join("c.toml");
        std::fs::write(&p, body).unwrap();
        Config::load(&p)
    };
    assert!(write("[notifications.routes.\"severity:info\"]\nchannels = [\"pushover\"]\nquiet = { from = \"23:00\", to = \"07:00\", tz = \"Europe/London\" }\n").is_ok());
    assert!(write("[notifications.routes.\"severity:info\"]\nchannels = [\"pushover\"]\nquiet = { from = \"25:00\", to = \"07:00\", tz = \"Europe/London\" }\n").is_err());
    assert!(write("[notifications.routes.\"severity:info\"]\nchannels = [\"pushover\"]\nquiet = { from = \"23:00\", to = \"07:00\", tz = \"Mars/Olympus\" }\n").is_err());
    assert!(
        write("[notifications.routes.\"severity:loud\"]\nchannels = [\"pushover\"]\n").is_err()
    );
}

#[tokio::test]
async fn info_uses_its_own_app_at_priority_minus_one() {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/1/messages.json"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "status": 1, "id": "x" })),
        )
        .mount(&api)
        .await;
    let mut c = cfg_base();
    c.pushover.api_url = format!("{}/1/messages.json", api.uri());
    c.pushover.info_app_token = "info-tok".into();
    c.pushover.page_priority = 2;
    let t = tmp::TmpDir::new("info");
    let db = Arc::new(Db::open(&t.join("curlew.db")).unwrap());
    let p = pushover::Pushover::new(Arc::new(c), db);
    p.send("s", "m", "info", None).await.unwrap();
    p.send("s", "m", "page", None).await.unwrap();
    p.send("s", "m", "warn", None).await.unwrap();
    let bodies: Vec<String> = api
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8(r.body.clone()).unwrap())
        .collect();
    assert!(
        bodies[0].contains("token=info-tok") && bodies[0].contains("priority=-1"),
        "{}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("token=tok") && bodies[1].contains("priority=2"),
        "{}",
        bodies[1]
    );
    assert!(
        bodies[2].contains("token=tok") && bodies[2].contains("priority=0"),
        "{}",
        bodies[2]
    );
}

#[tokio::test]
async fn quiet_info_is_queued_to_the_window_end_not_dropped() {
    let t = tmp::TmpDir::new("quietq");
    let db = Arc::new(Db::open(&t.join("curlew.db")).unwrap());
    let mut c = cfg_base();
    // A window that always contains "now": from = now + 1 min wraps around
    // to to = now, i.e. every minute except the one starting now.
    let now_local = chrono::Utc::now().with_timezone(&chrono_tz::UTC);
    let fmt = |t: chrono::DateTime<chrono_tz::Tz>| t.format("%H:%M").to_string();
    let q = config::QuietWindow {
        from: fmt(now_local - chrono::Duration::minutes(10)),
        to: fmt(now_local + chrono::Duration::minutes(30)),
        tz: "UTC".into(),
    };
    c.notifications.routes.insert(
        "severity:info".into(),
        RouteConfig {
            channels: vec!["pushover".into()],
            quiet: Some(q),
        },
    );
    let p = pushover::Pushover::new(Arc::new(c), Arc::clone(&db));
    let now = chrono::Utc::now().timestamp();
    p.queue("r-info", "web1", "firing", "s", "m", "info", None)
        .unwrap();
    p.queue("r-warn", "web1", "firing", "s", "m", "warn", None)
        .unwrap();
    let due_now: Vec<String> = db
        .due_pushes(now + 1, 10)
        .unwrap()
        .into_iter()
        .map(|m| m.rule_id)
        .collect();
    assert_eq!(due_now, vec!["r-warn"], "info is held, warn is not");
    let later = db.due_pushes(now + 31 * 60, 10).unwrap();
    assert!(
        later
            .iter()
            .any(|m| m.rule_id == "r-info" && m.severity == "info"),
        "info is still queued for the window end"
    );
}

/* ---------------- outbox without Pushover; every user reached ---------------- */

#[tokio::test]
async fn outbox_drains_with_webhook_only_config() {
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hook)
        .await;
    let t = tmp::TmpDir::new("whonly");
    let db = Arc::new(Db::open(&t.join("curlew.db")).unwrap());
    let mut c = Config::default(); // no Pushover credentials at all
    c.notifications.webhook = Some(WebhookConfig {
        url: format!("{}/hook", hook.uri()),
    });
    c.notifications.default_channels = vec!["webhook".into()];
    let p = pushover::Pushover::new(Arc::new(c), Arc::clone(&db));
    let now = chrono::Utc::now().timestamp();
    db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    assert_eq!(
        p.process_outbox(10).await,
        (1, 0),
        "webhook-only config delivers"
    );
    assert_eq!(hook.received_requests().await.unwrap().len(), 1);
    // The default route (pushover) with Pushover unconfigured still reaches
    // the webhook as the fallback instead of retrying forever.
    let mut c2 = Config::default();
    c2.notifications.webhook = Some(WebhookConfig {
        url: format!("{}/hook", hook.uri()),
    });
    let p2 = pushover::Pushover::new(Arc::new(c2), Arc::clone(&db));
    db.queue_push(now, "r2", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    assert_eq!(
        p2.process_outbox(10).await,
        (1, 0),
        "pushover unconfigured -> webhook fallback"
    );
}

#[tokio::test]
async fn pushover_reaches_every_user_and_survives_one_failing() {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/1/messages.json"))
        .and(wiremock::matchers::body_string_contains("user=bad"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({ "status": 0 })))
        .mount(&api)
        .await;
    Mock::given(method("POST"))
        .and(path("/1/messages.json"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "status": 1, "id": "x" })),
        )
        .mount(&api)
        .await;
    let t = tmp::TmpDir::new("users");
    let db = Arc::new(Db::open(&t.join("curlew.db")).unwrap());
    let mut c = cfg_base();
    c.pushover.api_url = format!("{}/1/messages.json", api.uri());
    c.pushover.users = vec!["alice".into(), "bob".into()];
    let p = pushover::Pushover::new(Arc::new(c.clone()), Arc::clone(&db));
    assert_eq!(
        p.send("s", "m", "page", None).await.unwrap(),
        2,
        "both users, not just the first"
    );
    c.pushover.users = vec!["bad".into(), "carol".into()];
    let p = pushover::Pushover::new(Arc::new(c.clone()), Arc::clone(&db));
    assert_eq!(
        p.send("s", "m", "page", None).await.unwrap(),
        1,
        "one failing user does not stop the next"
    );
    c.pushover.users = vec!["bad".into()];
    let p = pushover::Pushover::new(Arc::new(c), Arc::clone(&db));
    assert!(
        p.send("s", "m", "page", None).await.is_err(),
        "no user reached is an error"
    );
}

/* ---------------- channel predicates, text, header ---------------- */

#[test]
fn outbound_text_is_summary_then_message() {
    assert_eq!(
        outbound().text(),
        "web1 is running hot (71.0 \u{00b0}C) \u{2014} the temperature stayed above 68 \u{00b0}C for 5 minutes"
    );
}

#[test]
fn known_and_configured_gate_the_channels() {
    for c in ["pushover", "webhook", "slack", "email"] {
        assert!(notify::known(c));
    }
    assert!(!notify::known("pagerduty"));

    let n = NotificationsConfig::default();
    assert!(
        notify::configured(&n, "pushover"),
        "pushover is checked at send time"
    );
    assert!(!notify::configured(&n, "webhook"));
    assert!(!notify::configured(&n, "slack"));
    assert!(!notify::configured(&n, "email"));
    assert!(!notify::configured(&n, "pagerduty"));

    let mut n = n;
    n.webhook = Some(WebhookConfig { url: String::new() });
    assert!(
        !notify::configured(&n, "webhook"),
        "an empty url is not configured"
    );
    n.webhook = Some(WebhookConfig {
        url: "http://x".into(),
    });
    n.slack = Some(SlackConfig {
        webhook_url: String::new(),
    });
    n.email = Some(EmailConfig {
        command: vec!["true".into()],
        from: String::new(),
        to: String::new(),
    });
    assert!(notify::configured(&n, "webhook"));
    assert!(!notify::configured(&n, "slack"));
    assert!(
        !notify::configured(&n, "email"),
        "an empty recipient is not configured"
    );
}

#[test]
fn header_flattens_control_chars_and_trims() {
    assert_eq!(notify::header("a\r\nBcc: x"), "a  Bcc: x");
    assert_eq!(notify::header("  spaced\tout "), "spaced out");
    assert_eq!(notify::header("plain@host"), "plain@host");
}

#[test]
fn email_defaults_from_and_reports_the_exit_status() {
    let dir = tmp::TmpDir::new("mail-exit");
    // A binary, not a script written here: a parallel fork can hold a fresh
    // script's write fd and make its exec fail with ETXTBSY.
    let sink = dir.join("mail.txt");
    let cfg = EmailConfig {
        command: vec!["dd".into(), format!("of={}", sink.display())],
        from: String::new(),
        to: "ops@example.com".into(),
    };
    notify::send_email(&cfg, &outbound()).expect("dd exit 0");
    let mail = std::fs::read_to_string(&sink).unwrap();
    assert!(
        mail.starts_with("From: curlew@localhost\n"),
        "default from: {mail}"
    );

    // Drains stdin first, so the write can't hit EPIPE.
    let cfg2 = EmailConfig {
        command: vec!["sh".into(), "-c".into(), "cat >/dev/null; exit 3".into()],
        from: "a@b".into(),
        to: "ops@example.com".into(),
    };
    let err = notify::send_email(&cfg2, &outbound())
        .unwrap_err()
        .to_string();
    assert!(err.contains("exited with"), "names the failure: {err}");
}

#[test]
fn email_reports_the_exit_status_when_the_mta_dies_without_reading() {
    // An MTA that exits without reading: the write gets BrokenPipe, but the
    // error must still name the exit status. A >64 KiB body makes the pipe
    // break for sure, even if the child lingers past the first write.
    let big = Outbound {
        rule_id: "r1".into(),
        entity: "web1".into(),
        state: "firing".into(),
        summary: "web1 is running hot (71.0 \u{00b0}C)".into(),
        message: "x".repeat(120_000),
        severity: "page".into(),
        link: None,
        at: 0,
    };
    let cfg = EmailConfig {
        command: vec!["sh".into(), "-c".into(), "exit 3".into()],
        from: "a@b".into(),
        to: "ops@example.com".into(),
    };
    for _ in 0..20 {
        let err = notify::send_email(&cfg, &big).unwrap_err().to_string();
        assert!(
            err.contains("exited with"),
            "reports the exit, not the pipe: {err}"
        );
    }
    let cfg = EmailConfig {
        command: vec!["true".into()],
        ..cfg
    };
    let err = notify::send_email(&cfg, &big).unwrap_err().to_string();
    assert!(
        err.contains("without reading"),
        "exit 0 is not delivery: {err}"
    );
}

/// a webhook URL is its own secret, so a failed send's error, in
/// either form, never carries it.
#[tokio::test]
async fn a_failed_webhook_send_does_not_log_its_url() {
    // Nothing listens on port 1: the send fails before any answer.
    let url = "http://127.0.0.1:1/hooks/s3cret-path-token";
    let e = notify::send_webhook(&reqwest::Client::new(), url, &outbound())
        .await
        .unwrap_err();
    assert!(matches!(e, notify::NotifyError::Http(_)), "{e:?}");
    for text in [format!("{e}"), format!("{e:?}")] {
        assert!(!text.contains("s3cret-path-token"), "{text}");
    }
}
