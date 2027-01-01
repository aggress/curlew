// Integration tests for the axum web layer, driven through the real router
// with tower::ServiceExt::oneshot (no network, no tokio::test needed).
#[path = "mods/agents.rs"]
mod agents;
#[path = "mods/alert.rs"]
mod alert;
#[path = "mods/burn.rs"]
mod burn;
#[path = "mods/cache.rs"]
mod cache;
#[path = "mods/capture.rs"]
mod capture;
#[path = "mods/catalog.rs"]
mod catalog;
#[path = "mods/chart.rs"]
mod chart;
#[path = "mods/config.rs"]
mod config;
#[path = "mods/db.rs"]
mod db;
#[path = "mods/discover.rs"]
mod discover;
#[path = "mods/doctor.rs"]
mod doctor;
#[path = "mods/logs.rs"]
mod logs;
#[path = "mods/mcp.rs"]
mod mcp;
#[path = "mods/narrate.rs"]
mod narrate;
#[path = "mods/notify.rs"]
mod notify;
#[path = "mods/pins.rs"]
mod pins;
#[path = "mods/poller.rs"]
mod poller;
#[path = "mods/prom.rs"]
mod prom;
#[path = "mods/pushover.rs"]
mod pushover;
#[path = "mods/report.rs"]
mod report;
#[path = "mods/theme.rs"]
mod theme;
#[path = "common/tmp.rs"]
mod tmp;
#[path = "mods/web.rs"]
mod web;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use std::sync::Arc;
use tower::ServiceExt;
use web::AppState;

struct Harness {
    app: axum::Router,
    db: Arc<db::Db>,
    cache: Arc<cache::Cache>,
    // declared last so the dir outlives the db (field drop order is
    // declaration order); the Drop removes it even on a panicking test.
    #[allow(dead_code)] // held only for its Drop
    tmp: tmp::TmpDir,
}

fn harness() -> Harness {
    harness_cfg(config::Config::default())
}

/// a harness with a custom config (used to point backends.logs at a
/// wiremock VictoriaLogs; every other test keeps the default config).
fn harness_cfg(cfg: config::Config) -> Harness {
    harness_with(cfg, None)
}

/// a harness serving a theme kit, as `curlew run` does with `[ui] theme_dir` set.
fn harness_kit(cfg: config::Config) -> Harness {
    let dir = tmp::TmpDir::new("web-kit");
    write_kit(&dir.join("kit"));
    let kit = theme::KitSource::start(&dir.join("kit"), &Default::default(), None).unwrap();
    harness_with(cfg, Some(kit))
}

/// A small kit as a deploy installs it: kit.css, kit-theme.js, kit.js, a font with its licence and a bird.
fn write_kit(dir: &std::path::Path) {
    let files: [(&str, &[u8]); 6] = [
        ("kit.css", b"/* kit */ :root { --ink: #111; }\n"),
        ("kit-theme.js", b"/* before paint */\n"),
        ("kit.js", b"/* kit */\n"),
        ("fonts/face-latin.woff2", b"wOF2"),
        ("fonts/OFL-face.txt", b"licence"),
        ("birds/curlew.svg", b"<svg/>"),
    ];
    for (name, bytes) in files {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, bytes).unwrap();
    }
}

fn harness_with(cfg: config::Config, kit: Option<theme::KitSource>) -> Harness {
    let dir = tmp::TmpDir::new("web");
    let db = Arc::new(db::Db::open(&dir.join("curlew.db")).unwrap());
    let cfg = Arc::new(cfg);
    let cache = Arc::new(cache::Cache::new());
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&db)));
    let app = AppState::new(cfg, Arc::clone(&db), Arc::clone(&cache), pushover)
        .with_kit(kit)
        .app();
    Harness {
        app,
        db,
        cache,
        tmp: dir,
    }
}

async fn get(h: &Harness, uri: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .uri(uri)
        .header("host", "localhost")
        .body(Body::empty())
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

async fn post_form(h: &Harness, uri: &str, form: &str) -> (StatusCode, ()) {
    let (status, _loc) = post_refer(h, uri, form, None).await;
    (status, ())
}

/// GET with a TCP peer attached, as `into_make_service_with_connect_info`
/// would provide it on a real socket.
fn req_peer(uri: &str, peer: std::net::IpAddr, xff: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().uri(uri).header("host", "localhost");
    if let Some(x) = xff {
        builder = builder.header("x-forwarded-for", x);
    }
    let mut req = builder.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
            peer, 51234,
        )));
    req
}

async fn oneshot_loc(h: &Harness, req: Request<Body>) -> (StatusCode, Option<String>) {
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let loc = resp
        .headers()
        .get(axum::http::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    drop(
        axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap(),
    );
    (status, loc)
}

async fn oneshot_status_body(h: &Harness, req: Request<Body>) -> (StatusCode, String) {
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// POST with an explicit Referer; returns (status, Location header).
async fn post_refer(
    h: &Harness,
    uri: &str,
    form: &str,
    referer: Option<&str>,
) -> (StatusCode, Option<String>) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/x-www-form-urlencoded");
    if let Some(r) = referer {
        builder = builder.header("referer", r);
    }
    let req = builder.body(Body::from(form.to_string())).unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let loc = resp
        .headers()
        .get(axum::http::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    drop(
        axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap(),
    );
    (status, loc)
}

fn publish_fleet(cache: &cache::Cache, age: Option<i64>, status: cache::BackendStatus) {
    let mut snap = cache::Snapshot::default();
    snap.generated_at = chrono::Utc::now().timestamp();
    snap.entities = vec![cache::EntitySnapshot {
        entity: db::Entity {
            name: "web".into(),
            kind: "service".into(),
            host: Some("web1".into()),
            desc: "".into(),
            first_seen: 0,
            last_seen: snap.generated_at,
            status: "ok".into(),
        },
        panels: vec![cache::Panel {
            left_out: false,
            id: "svc.err".into(),
            title: "error rate".into(),
            unit: "%".into(),
            current: Some(0.5),
            tone: "".into(),
            series: cache::PanelSeries {
                points: vec![prom_sample(1.0, 1.0), prom_sample(2.0, 0.5)],
                threshold: Some(1.0),
                threshold_label: Some("objective".into()),
                deploys: vec![],
                ghost: vec![],
                lines: vec![],
            },
        }],
        track: vec![],
        stale: status != cache::BackendStatus::Ok,
        produced_at: None,
        schedule: None,
        slos: vec![],
        ratio_slos: vec![],
        units: None,
        jobs: vec![],
    }];
    snap.backends = vec![cache::BackendHealth {
        name: "metrics".into(),
        url: "http://127.0.0.1:9090".into(),
        status,
        sample_age_secs: age,
        last_check: snap.generated_at,
        error: None,
    }];
    cache.publish(snap);
}

fn prom_sample(ts: f64, v: f64) -> cache::Sample {
    cache::Sample { ts, v }
}

/// a backend snapshot with no entities — the stage is the fleet
/// card (home.html), while the rail still lists the db's entities.
fn publish_empty_fleet(cache: &cache::Cache) {
    let now = chrono::Utc::now().timestamp();
    let mut snap = cache::Snapshot {
        generated_at: now,
        ..Default::default()
    };
    snap.backends = vec![cache::BackendHealth {
        name: "metrics".into(),
        url: "http://127.0.0.1:9090".into(),
        status: cache::BackendStatus::Ok,
        sample_age_secs: Some(3),
        last_check: now,
        error: None,
    }];
    cache.publish(snap);
}

#[tokio::test]
async fn healthz() {
    let h = harness();
    let (status, body) = get(&h, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    // which build is serving.
    assert!(body.starts_with("ok release="), "{body}");
    assert!(body.contains(" commit="), "{body}");
    assert!(
        body.ends_with(&format!(" schema={}", db::schema_step())),
        "{body}"
    );
    // once a pass has finished, its time: a tokenless liveness read
    publish_empty_fleet(&h.cache);
    let at = h.cache.get().generated_at;
    let (_, body) = get(&h, "/healthz").await;
    assert!(body.ends_with(&format!(" last_pass={at}")), "{body}");
}

#[tokio::test]
async fn snapshot_api_shape() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (status, body) = get(&h, "/api/snapshot").await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["backends"][0]["status"], "ok");
    assert_eq!(v["backends"][0]["sample_age_secs"], 3);
    assert_eq!(v["entities"][0]["entity"]["name"], "web");
    assert_eq!(v["entities"][0]["panels"][0]["id"], "svc.err");
    assert!(v.get("feed").is_some());
    assert!(v.get("alert_states").is_some());
    assert!(v.get("silences").is_some());
}

#[tokio::test]
async fn entity_page_renders_panels_and_data_blob() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (status, body) = get(&h, "/entity/web").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"data-panel="svc.err""#),
        "panel slot missing"
    );
    assert!(
        body.contains(r#"<script type="application/json" id="entity-data">"#),
        "data blob missing"
    );
    assert!(body.contains(r#""id":"svc.err""#));
    // the embedded blob is valid JSON with the panel points
    let marker = "entity-data\">";
    let start = body.find(marker).unwrap() + marker.len();
    let end = body[start..].find("</script>").unwrap() + start;
    let blob: serde_json::Value = serde_json::from_str(&body[start..end]).unwrap();
    assert_eq!(blob["panels"][0]["points"][0][0], 1.0);
    // the client's live edge is the server's now, not the last sample.
    let now = chrono::Utc::now().timestamp();
    let sent = blob["now"].as_i64().expect("the blob carries now");
    assert!(
        (now - 5..=now).contains(&sent),
        "now={sent}, wall clock {now}"
    );
    // scrub controls are present
    assert!(body.contains("id=\"track\""));
    // no span zoom buttons — changed deliberately.
    assert!(!body.contains("data-w="), "no span zoom buttons");
    assert!(body.contains("data-compare"), "the compare toggle stays");
}

// Label-written text in the data blob can't close its <script>.
#[tokio::test]
async fn entity_page_data_blob_escapes_script_breakout() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    let note = "</script><img src=x onerror=alert(1)>&";
    snap.entities[0].panels[0].series.deploys = vec![(1.5, note.into())];
    snap.entities[0].panels[0].title = note.into();
    h.cache.publish(snap);
    let (status, body) = get(&h, "/entity/web").await;
    assert_eq!(status, StatusCode::OK);
    let marker = "entity-data\">";
    let start = body.find(marker).unwrap() + marker.len();
    let end = body[start..].find("</script>").unwrap() + start;
    let blob = &body[start..end];
    assert!(
        !blob.contains('<') && !blob.contains('>') && !blob.contains('&'),
        "{blob}"
    );
    let v: serde_json::Value = serde_json::from_str(blob).unwrap();
    assert_eq!(v["panels"][0]["title"], note);
}

// the layer strip is a real tablist — every button is a tab
// and exactly one of them is selected, on services (1 tab) and hosts
// (overview + services).
#[tokio::test]
async fn entity_page_layer_buttons_are_tabs_with_one_selected() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (status, body) = get(&h, "/entity/web").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"role="tablist""#), "tablist missing");
    let tabs = body.matches(r#"role="tab""#).count();
    assert!(tabs >= 1, "no tabs");
    assert_eq!(
        body.matches(r#"aria-selected="true""#).count(),
        1,
        "exactly one selected tab"
    );
    assert_eq!(body.matches(r#"aria-selected="false""#).count(), tabs - 1);
    // A host carries the Services tab too; the same invariants hold.
    publish_host_now(&h.cache);
    let (status, body) = get(&h, "/entity/db1").await;
    assert_eq!(status, StatusCode::OK);
    let tabs = body.matches(r#"role="tab""#).count();
    assert!(tabs >= 2, "host should have overview + services: {tabs}");
    assert_eq!(
        body.matches(r#"aria-selected="true""#).count(),
        1,
        "exactly one selected tab"
    );
    assert_eq!(body.matches(r#"aria-selected="false""#).count(), tabs - 1);
}

// the deep-link landing line is the same composed
// feed item — one source, three surfaces.
#[tokio::test]
async fn entity_page_renders_deep_link_landing_line() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = h.cache.get().as_ref().clone();
    snap.feed.push(narrate::FeedItem {
        id: "threshold:web:123".into(),
        sev: "page".into(),
        at: 123,
        entity: "web".into(),
        title: "web is running hot (57.0 \u{b0}C)".into(),
        support: "sustained temperature above the comfort line".into(),
        link: "/entity/web?at=123".into(),
        acked: false,
        resolved: None,
        needs: false,
    });
    h.cache.publish(snap);
    let (status, body) = get(&h, "/entity/web?at=123").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("class=\"item page landing\""),
        "landing line missing: {body}"
    );
    assert!(
        body.contains("web is running hot (57.0 \u{b0}C)"),
        "landing sentence: {body}"
    );
    // No ?at=: no landing line. Mismatched ?at=: nothing matches.
    let (_, plain) = get(&h, "/entity/web").await;
    assert!(!plain.contains("landing"));
    let (_, miss) = get(&h, "/entity/web?at=999").await;
    assert!(!miss.contains("landing"));
}

// the summary card is the weighted action of the
// page — exactly one primary button — and an ack or silence posted from
// the entity page round-trips to the entity page, not /alerts. /alerts
// keeps the silence admin page but carries no primary.
#[tokio::test]
async fn entity_page_summary_card_is_the_weighted_action() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    let now = chrono::Utc::now().timestamp();
    h.db.set_alert_state(
        "r1",
        "web",
        "firing",
        now - 60,
        0,
        None,
        None,
        "web is running hot (57.0 \u{b0}C)",
        "sustained temperature",
        Some(57.0),
    )
    .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);

    let (status, body) = get(&h, "/entity/web").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("sumcard"), "summary card missing");
    assert!(
        !body.contains("All clear"),
        "firing alert not shown: {body}"
    );
    assert_eq!(
        body.matches("btn primary").count(),
        1,
        "exactly one primary per screen"
    );
    assert!(body.contains("Acknowledge"), "ack button missing");
    assert!(body.contains("Silence 4 h"), "silence button missing");

    // /alerts is the silence admin page, but no primary lives there.
    let (_, alerts) = get(&h, "/alerts").await;
    assert!(alerts.contains("New silence"));
    assert!(
        !alerts.contains("btn primary"),
        "alerts page gained a primary: {alerts}"
    );

    // Ack from the entity page returns to the entity page (referer path),
    // and the state actually flipped.
    let (status, loc) = post_refer(
        &h,
        "/alerts/r1/web/ack",
        "",
        Some("http://localhost:19080/entity/web"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(loc.as_deref(), Some("/entity/web"));
    let s = h.db.load_alert_states().unwrap()[0].clone();
    assert_eq!(s.state, "acked");

    // Silence from the card also round-trips (query string preserved).
    let (status, loc) = post_refer(
        &h,
        "/silences",
        "rule_id=r1&entity=web&duration=14400",
        Some("http://localhost:19080/entity/web?at=123"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(loc.as_deref(), Some("/entity/web?at=123"));

    // A Referer whose path would leave the site falls back.
    for referer in [
        "https://evil.example//evil.example/p",
        "https://a/\\evil.example",
        "https://a/\t/evil.example",
    ] {
        let (_, loc) = post_refer(
            &h,
            "/silences",
            "rule_id=r1&entity=web&duration=14400",
            Some(referer),
        )
        .await;
        assert_eq!(loc.as_deref(), Some("/alerts"), "{referer}");
    }
}

#[tokio::test]
async fn entity_page_unknown_is_404() {
    let h = harness();
    let (status, _) = get(&h, "/entity/ghost").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn entity_page_in_db_but_not_cached_renders_empty() {
    let h = harness();
    h.db.upsert_entity("ghost2", "service", None, "", 100)
        .unwrap();
    let (status, body) = get(&h, "/entity/ghost2").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("No panels available"));
}

#[tokio::test]
async fn entity_page_rejects_bad_names() {
    let h = harness();
    let (status, _) = get(&h, "/entity/bad%20name").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&h, "/entity/../../etc").await;
    // axum normalizes the path; either way it must not render a page
    assert!(status == StatusCode::NOT_FOUND, "{status}");
}

// the Changes card on the entity page.
/// A host snapshot whose newest sample is now, so the page cursor is now.
fn publish_host_now(cache: &cache::Cache) {
    let now = chrono::Utc::now().timestamp();
    let mut snap = cache::Snapshot {
        generated_at: now,
        ..Default::default()
    };
    snap.entities = vec![cache::EntitySnapshot {
        entity: db::Entity {
            name: "db1".into(),
            kind: "host".into(),
            host: None,
            desc: "".into(),
            first_seen: 0,
            last_seen: now,
            status: "ok".into(),
        },
        panels: vec![cache::Panel {
            left_out: false,
            id: "host.cpu".into(),
            title: "cpu".into(),
            unit: "%".into(),
            current: Some(12.0),
            tone: "".into(),
            series: cache::PanelSeries {
                points: vec![
                    prom_sample((now - 1800) as f64, 10.0),
                    prom_sample(now as f64, 12.0),
                ],
                threshold: None,
                threshold_label: None,
                deploys: vec![],
                ghost: vec![],
                lines: vec![],
            },
        }],
        track: vec![],
        stale: false,
        produced_at: None,
        schedule: None,
        slos: vec![],
        ratio_slos: vec![],
        units: None,
        jobs: vec![],
    }];
    snap.backends = vec![cache::BackendHealth {
        name: "metrics".into(),
        url: "http://127.0.0.1:9090".into(),
        status: cache::BackendStatus::Ok,
        sample_age_secs: Some(3),
        last_check: now,
        error: None,
    }];
    cache.publish(snap);
}

#[tokio::test]
async fn entity_page_changes_card_lists_the_last_24h_newest_first() {
    let h = harness();
    publish_host_now(&h.cache);
    let now = chrono::Utc::now().timestamp();
    h.db.insert_service_event("db1", "reboot", now - 7200, "ok", "")
        .unwrap();
    h.db.insert_service_event("db1", "kernel", now - 3600, "ok", "7.0.0-34 (was 7.0.0-33)")
        .unwrap();
    h.db.insert_service_event("db1", "deploy", now - 1800, "ok", "v1.2.3")
        .unwrap();
    // Another entity's event and one beyond the span stay out of the card.
    h.db.insert_service_event("web", "reboot", now - 900, "ok", "")
        .unwrap();
    h.db.insert_service_event("db1", "reboot", now - 90_000, "ok", "")
        .unwrap();
    let (status, body) = get(&h, "/entity/db1").await;
    assert_eq!(status, StatusCode::OK);
    // The card sits after the charts and before "+ Add a metric".
    let card = body
        .find(r#"<div class="card changes">"#)
        .expect("changes card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    assert!(
        card.contains(r#"<span class="v">3</span>"#),
        "count is not 3: {card}"
    );
    let deploy = card.find("Deployed v1.2.3").expect("deploy row");
    let kernel = card
        .find("now on kernel 7.0.0-34 (was 7.0.0-33)")
        .expect("kernel row");
    // the sentence drops " at HH:MM" — the clock column says when.
    let reboot = card.find("Rebooted (up 2 h)").expect("reboot row");
    assert!(
        deploy < kernel && kernel < reboot,
        "newest first: {deploy} {kernel} {reboot}"
    );
    assert!(
        !card.contains(" at "),
        "the clock appears once, in its column: {card}"
    );
    assert!(
        !card.contains("chg warn"),
        "only reboot_required rows are warn"
    );
    assert!(!card.contains("chgmore"), "no + N more for 3 rows");
}

/// on the Changes card a pending reboot is warn until a later reboot
/// or cleared flag; the open one stays warn.
#[tokio::test]
async fn changes_card_pending_reboot_is_warn_only_while_open() {
    let h = harness();
    publish_host_now(&h.cache);
    let now = chrono::Utc::now().timestamp();
    let ev = |class: &str, at: i64, status: &str| {
        h.db.insert_service_event("db1", class, at, status, "")
            .unwrap();
    };
    ev("reboot_required", now - 7200, "ok");
    ev("reboot_required", now - 3600, "cleared");
    let (_, body) = get(&h, "/entity/db1").await;
    assert!(body.contains("No longer needs a reboot"), "{body}");
    assert!(!body.contains("chg warn"), "cleared: nothing is warn");
    ev("reboot_required", now - 1800, "ok");
    let (_, body) = get(&h, "/entity/db1").await;
    assert_eq!(body.matches("chg warn").count(), 1, "the open one only");
}

#[tokio::test]
async fn entity_page_has_no_changes_card_without_events() {
    let h = harness();
    publish_host_now(&h.cache);
    let (status, body) = get(&h, "/entity/db1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains(r#"class="card changes""#),
        "no card when the entity has no events"
    );
    assert!(!body.contains("chgmore"));
}

// the Units card on the entity page.

/// A host snapshot with a Units card on the entity.
fn publish_host_units(cache: &cache::Cache, units: Option<cache::UnitsView>) {
    let now = chrono::Utc::now().timestamp();
    let mut snap = cache::Snapshot {
        generated_at: now,
        ..Default::default()
    };
    snap.entities = vec![cache::EntitySnapshot {
        entity: db::Entity {
            name: "db1".into(),
            kind: "host".into(),
            host: None,
            desc: "".into(),
            first_seen: 0,
            last_seen: now,
            status: "ok".into(),
        },
        panels: vec![],
        track: vec![],
        stale: false,
        produced_at: None,
        schedule: None,
        slos: vec![],
        ratio_slos: vec![],
        units,
        jobs: vec![],
    }];
    snap.backends = vec![cache::BackendHealth {
        name: "metrics".into(),
        url: "http://127.0.0.1:9090".into(),
        status: cache::BackendStatus::Ok,
        sample_age_secs: Some(3),
        last_check: now,
        error: None,
    }];
    cache.publish(snap);
}

#[tokio::test]
async fn entity_page_units_card_lists_the_problems() {
    let h = harness();
    publish_host_units(
        &h.cache,
        Some(cache::UnitsView {
            status: "1 failed".into(),
            tone: "bad".into(),
            rows: vec!["mi-backup.service failed".into()],
            summary: String::new(),
        }),
    );
    let (status, body) = get(&h, "/entity/db1").await;
    assert_eq!(status, StatusCode::OK);
    // The card sits after the charts and before "+ Add a metric".
    let card = body
        .find(r#"<div class="card units">"#)
        .expect("units card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    assert!(
        card.contains(r#"<span class="v bad">1 failed</span>"#),
        "title: {card}"
    );
    assert!(
        card.contains("mi-backup.service failed"),
        "the failed unit's row: {card}"
    );
    assert!(card.contains("chg bad"), "the problem row is bad: {card}");
}

// a failed unit's captured journal sits under its row, closed; a
// failed capture and a missing record each say so in one sentence.
#[tokio::test]
async fn entity_page_units_card_shows_a_failed_runs_captured_journal() {
    let dir = tmp::TmpDir::new("capture-card");
    let h = harness_cfg(config::Config {
        unit_capture_dir: Some(dir.join("")),
        ..Default::default()
    });
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("db1", "host", None, "", now).unwrap();
    std::fs::write(
        dir.join("mi-backup.service.json"),
        serde_json::json!({"v": 1, "host": "db1", "unit": "mi-backup.service", "failed_at": now,
            "result": "exit-code", "exit_status": "4",
            "lines": ["2026-11-24T12:03:47Z <3> rclone: 503 <b>Service Unavailable</b>",
                      "2026-11-24T12:04:05Z <6> using token [redacted]"],
            "redacted": 1, "lossy": 0})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("mi-tests.service.json"),
        serde_json::json!({"v": 1, "host": "db1", "unit": "mi-tests.service",
            "failed_at": now, "error": "journalctl exited 1"})
        .to_string(),
    )
    .unwrap();
    // An earlier run's record: older than the alert that is open now.
    std::fs::write(
        dir.join("mi-old.service.json"),
        serde_json::json!({"v": 1, "host": "db1", "unit": "mi-old.service", "failed_at": now,
            "lines": ["2026-11-01T09:00:00Z <3> last month's failure"], "redacted": 0, "lossy": 0})
        .to_string(),
    )
    .unwrap();
    // A forged record whose fields aren't strings: never rendered raw.
    std::fs::write(
        dir.join("mi-xss.service.json"),
        serde_json::json!({"v": 1, "host": "db1", "unit": "mi-xss.service", "failed_at": now,
            "result": ["<script>alert(1)</script>"], "exit_status": {"a": "<b>"},
            "lines": ["2026-11-24T12:00:00Z <6> x"], "redacted": 0, "lossy": 0})
        .to_string(),
    )
    .unwrap();
    for (unit, since) in [
        ("mi-backup.service", now - 60),
        ("mi-tests.service", now - 60),
        ("mi-brief.service", now - 60),
        ("mi-old.service", now + 3_600),
        ("mi-xss.service", now - 60),
    ] {
        h.db.set_alert_state(
            &format!("r.{unit}"),
            "db1",
            "firing",
            since,
            0,
            None,
            None,
            &format!("db1: {unit} failed"),
            "",
            None,
        )
        .unwrap();
    }
    publish_host_units(
        &h.cache,
        Some(cache::UnitsView {
            status: "5 failed".into(),
            tone: "bad".into(),
            rows: vec![
                "mi-backup.service failed".into(),
                "mi-tests.service failed".into(),
                "mi-brief.service failed".into(),
                "mi-old.service failed".into(),
                "mi-xss.service failed".into(),
            ],
            summary: String::new(),
        }),
    );
    let (status, body) = get(&h, "/entity/db1").await;
    assert_eq!(status, StatusCode::OK);
    let start = body
        .find(r#"<div class="card units">"#)
        .expect("units card");
    let end = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[start..end];
    assert!(
        card.contains(r#"<details class="journal"><summary>Journal of that run · 2 lines, 1 redacted</summary>"#),
        "closed journal block: {card}"
    );
    assert!(
        card.contains("exit-code, status 4"),
        "result and status: {card}"
    );
    assert!(
        card.contains(r#"<span>12:03:47</span><span class="lv error">error</span>"#),
        "time and level split out: {card}"
    );
    assert!(
        card.contains("503 &lt;b&gt;Service Unavailable&lt;") && !card.contains("<b>Service"),
        "log text is escaped: {card}"
    );
    assert!(
        card.contains("No captured journal: the capture failed (journalctl exited 1)."),
        "a failed capture: {card}"
    );
    assert!(
        !card.contains("last month"),
        "an earlier run's record isn't shown: {card}"
    );
    assert_eq!(
        card.matches("No captured journal for this run.").count(),
        2,
        "no record, and only an earlier run's: {card}"
    );
    assert!(
        !card.contains("<script") && !card.contains("<b>"),
        "non-string fields: {card}"
    );
    assert_eq!(
        card.matches("<details").count(),
        2,
        "backup and xss have lines: {card}"
    );
}

#[tokio::test]
async fn entity_page_units_card_all_well_shows_the_summary() {
    let h = harness();
    publish_host_units(
        &h.cache,
        Some(cache::UnitsView {
            status: "all running".into(),
            tone: "good".into(),
            rows: vec![],
            summary: "No failed units".into(),
        }),
    );
    let (status, body) = get(&h, "/entity/db1").await;
    assert_eq!(status, StatusCode::OK);
    let card = body
        .find(r#"<div class="card units">"#)
        .expect("units card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    assert!(
        card.contains(r#"<span class="v good">all running</span>"#),
        "title: {card}"
    );
    assert!(
        card.contains("No failed units"),
        "the all-well sentence: {card}"
    );
    assert!(
        !card.contains("chg bad") && !card.contains("chg warn"),
        "no problem rows: {card}"
    );
}

#[tokio::test]
async fn entity_page_has_no_units_card_when_the_snapshot_has_none() {
    // A data gap: the poller leaves the view None and the card must not
    // appear — never "all running" on missing data.
    let h = harness();
    publish_host_now(&h.cache);
    let (status, body) = get(&h, "/entity/db1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains(r#"class="card units""#),
        "no card when the snapshot has no units data"
    );
}

// the Facts card on the entity page.

/// A service snapshot (the facts live in report_state, not the cache).
fn publish_service_now(cache: &cache::Cache, name: &str) {
    let now = chrono::Utc::now().timestamp();
    let mut snap = cache::Snapshot {
        generated_at: now,
        ..Default::default()
    };
    snap.entities = vec![cache::EntitySnapshot {
        entity: db::Entity {
            name: name.into(),
            kind: "service".into(),
            host: Some("web1".into()),
            desc: "".into(),
            first_seen: 0,
            last_seen: now,
            status: "ok".into(),
        },
        panels: vec![],
        track: vec![],
        stale: false,
        produced_at: None,
        schedule: None,
        slos: vec![],
        ratio_slos: vec![],
        units: None,
        jobs: vec![],
    }];
    snap.backends = vec![cache::BackendHealth {
        name: "metrics".into(),
        url: "http://127.0.0.1:9090".into(),
        status: cache::BackendStatus::Ok,
        sample_age_secs: Some(3),
        last_check: now,
        error: None,
    }];
    cache.publish(snap);
}

// --- the Jobs card on the entity page -------------------

/// A service snapshot carrying the given Jobs-card rows.
fn publish_service_jobs(cache: &cache::Cache, name: &str, jobs: Vec<cache::JobRow>) {
    let now = chrono::Utc::now().timestamp();
    let mut snap = cache::Snapshot {
        generated_at: now,
        ..Default::default()
    };
    snap.entities = vec![cache::EntitySnapshot {
        entity: db::Entity {
            name: name.into(),
            kind: "service".into(),
            host: Some("web1".into()),
            desc: "".into(),
            first_seen: 0,
            last_seen: now,
            status: "ok".into(),
        },
        panels: vec![],
        track: vec![],
        stale: false,
        produced_at: None,
        schedule: None,
        slos: vec![],
        ratio_slos: vec![],
        units: None,
        jobs,
    }];
    snap.backends = vec![cache::BackendHealth {
        name: "metrics".into(),
        url: "http://127.0.0.1:9090".into(),
        status: cache::BackendStatus::Ok,
        sample_age_secs: Some(3),
        last_check: now,
        error: None,
    }];
    cache.publish(snap);
}

#[tokio::test]
async fn entity_page_jobs_card_lists_the_rows() {
    // One job on time, one overdue: the title counts the warnings, the
    // warn row gets the warn colour, the rows are sentences with a number.
    let h = harness();
    publish_service_jobs(
        &h.cache,
        "shop",
        vec![
            cache::JobRow {
                sentence: "nightly backup to web1: last good 6 h ago, 2.1 GB, verified".into(),
                warn: false,
            },
            cache::JobRow {
                sentence: "apt mirror: overdue by 3 h (expected every 24 h)".into(),
                warn: true,
            },
        ],
    );
    let (status, body) = get(&h, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    let card = body
        .find(r#"<div class="card jobs">"#)
        .expect("jobs card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    assert!(
        card.contains(r#"<span>Jobs</span> <span class="v warn">1 overdue</span>"#),
        "title: {card}"
    );
    assert!(
        card.contains("nightly backup to web1: last good 6 h ago"),
        "row: {card}"
    );
    assert!(card.contains("apt mirror: overdue by 3 h"), "row: {card}");
    assert!(card.contains("chg warn"), "the warn row: {card}");
}

#[tokio::test]
async fn entity_page_jobs_card_reads_on_time_when_nothing_warns() {
    let h = harness();
    publish_service_jobs(
        &h.cache,
        "shop",
        vec![
            cache::JobRow {
                sentence: "nightly backup to web1: last good 6 h ago, 3 items, verified".into(),
                warn: false,
            },
            cache::JobRow {
                sentence: "apt mirror: last good 2 h ago, 412 items".into(),
                warn: false,
            },
        ],
    );
    let (status, body) = get(&h, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    let card = body
        .find(r#"<div class="card jobs">"#)
        .expect("jobs card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    assert!(
        card.contains(r#"<span class="v good">on time</span>"#),
        "title: {card}"
    );
    assert!(!card.contains("warn"), "no warn anywhere: {card}");
}

#[tokio::test]
async fn entity_page_has_no_jobs_card_without_jobs() {
    // No declared jobs (and no rows for them): no card, not an empty frame.
    let h = harness();
    publish_service_now(&h.cache, "shop");
    let (status, body) = get(&h, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains("card jobs"),
        "no jobs card: the page must not grow an empty frame"
    );
}

/// A config with one service that has a `[report]` (the report shape; the
/// idea copied from `report_cfg` in mcp_test).
fn facts_cfg() -> config::Config {
    config::Config {
        services: vec![config::ServiceConfig {
            host: None,
            name: "shop".into(),
            ingress: config::Ingress::Scrape,
            produced_at: None,
            alive: None,
            alive_for: None,
            stale_severity: None,
            events: vec![],
            profile: config::Profile::Requests,
            schedule: None,
            units: None,
            report: Some(config::ReportConfig {
                r#match: "_stream:{host.name=\"db1\"}".into(),
                max_age: config::Dur::from_secs(1200),
                contract: vec!["status/1".into()],
                facts: vec![],
                alerts: vec![],
            }),
            known_logs: vec![],
            jobs: vec![],
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn entity_page_facts_card_lists_the_report_rows() {
    let h = harness_cfg(facts_cfg());
    publish_service_now(&h.cache, "shop");
    let now = chrono::Utc::now().timestamp();
    h.db.set_report_state(
        "shop",
        now - 120,
        "status/1",
        Some("0.31.0"),
        true,
        Some(
            r#"{"v":"mi/1","b_wait":23,"a_list":["PRN.L","ROSE.L","APLN.L"],"c_note":{"deep":1}}"#,
        ),
        now,
    )
    .unwrap();
    let (status, body) = get(&h, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    let card = body
        .find(r#"<div class="card facts">"#)
        .expect("facts card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    assert!(card.contains("What shop reports"), "title: {card}");
    assert!(
        card.contains(r#"class="v">2m ago</span>"#),
        "age in .v: {card}"
    );
    // Rows in the object's order (b_wait, a_list, c_note), "v" skipped.
    let b = card.find("b_wait").expect("b_wait row");
    let a = card.find("a_list").expect("a_list row");
    let c = card.find("c_note").expect("c_note row");
    assert!(b < a && a < c, "object order, not alphabetical: {card}");
    assert!(
        !card.contains(">v<"),
        "the v facts-version key is skipped: {card}"
    );
    // A scalar reads as text, the array as "A, B +N more", the nested
    // object as compact JSON.
    assert!(card.contains(">23<"), "scalar: {card}");
    assert!(card.contains(">PRN.L, ROSE.L +1 more<"), "array: {card}");
    assert!(
        card.contains(">{&quot;deep&quot;:1}<"),
        "nested object: {card}"
    );
}

#[tokio::test]
async fn entity_page_facts_card_escapes_service_values() {
    let h = harness_cfg(facts_cfg());
    publish_service_now(&h.cache, "shop");
    let now = chrono::Utc::now().timestamp();
    h.db.set_report_state(
        "shop",
        now - 60,
        "status/1",
        None,
        true,
        Some(r#"{"v":"mi/1","note":"hello <script>alert(1)</script>"}"#),
        now,
    )
    .unwrap();
    let (status, body) = get(&h, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    let card = body
        .find(r#"<div class="card facts">"#)
        .expect("facts card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    // Tera's escaper also writes "/" as "/".
    assert!(
        card.contains("hello &lt;script&gt;alert(1)&lt;"),
        "escaped: {card}"
    );
    assert!(!card.contains("<script>"), "never raw markup: {card}");
}

#[tokio::test]
async fn entity_page_facts_card_reads_timestamps_as_times() {
    let h = harness_cfg(facts_cfg());
    publish_service_now(&h.cache, "shop");
    let now = chrono::Utc::now().timestamp();
    let ts = now + 1800;
    h.db.set_report_state(
        "shop",
        now - 120,
        "status/1",
        Some("0.31.0"),
        true,
        Some(
            &serde_json::json!({"v":"mi/1","pipeline_next_run_at":ts,"finished_at":100})
                .to_string(),
        ),
        now,
    )
    .unwrap();
    let (status, body) = get(&h, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    let card = body
        .find(r#"<div class="card facts">"#)
        .expect("facts card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    // a *_at key holding unix seconds reads as a clock time (the
    // display zone is UTC in tests), not digits.
    let expect = chrono::DateTime::from_timestamp(ts, 0)
        .unwrap()
        .format("%H:%M")
        .to_string();
    assert!(card.contains(&expect), "time: {card}");
    assert!(!card.contains(&ts.to_string()), "raw digits: {card}");
    // A number outside the 2001..2096 unix range stays digits.
    assert!(card.contains(">100<"), "not a timestamp: {card}");
}

#[tokio::test]
async fn entity_page_has_no_facts_card_without_report_state() {
    // The service is configured for reports but has not sent one Curlew
    // could read: no card, not an empty frame.
    let h = harness_cfg(facts_cfg());
    publish_service_now(&h.cache, "shop");
    let (status, body) = get(&h, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains(r#"class="card facts""#),
        "no card without report state"
    );
    // A service with state but no [report] section is the same.
    let h2 = harness();
    publish_service_now(&h2.cache, "shop");
    let now = chrono::Utc::now().timestamp();
    h2.db
        .set_report_state(
            "shop",
            now - 60,
            "status/1",
            None,
            true,
            Some(r#"{"v":"mi/1"}"#),
            now,
        )
        .unwrap();
    let (status, body) = get(&h2, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains(r#"class="card facts""#),
        "no card without [report]"
    );
}

#[tokio::test]
async fn entity_page_facts_card_warns_when_older_than_max_age() {
    let h = harness_cfg(facts_cfg());
    publish_service_now(&h.cache, "shop");
    let now = chrono::Utc::now().timestamp();
    // max_age is 20 m; two hours old is stale.
    h.db.set_report_state(
        "shop",
        now - 7200,
        "status/1",
        None,
        true,
        Some(r#"{"v":"mi/1","b_wait":23}"#),
        now,
    )
    .unwrap();
    let (status, body) = get(&h, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    let card = body
        .find(r#"<div class="card facts">"#)
        .expect("facts card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    assert!(
        card.contains(r#"class="v warn">2h ago</span>"#),
        "stale age is warn: {card}"
    );
    assert!(
        card.contains("Facts are 2h old; the service may have stopped reporting."),
        "warn prose: {card}"
    );
}

#[tokio::test]
async fn entity_page_facts_card_says_so_when_the_reporter_could_not_reach() {
    let h = harness_cfg(facts_cfg());
    publish_service_now(&h.cache, "shop");
    let now = chrono::Utc::now().timestamp();
    h.db.set_report_state("shop", now - 60, "status/1", None, false, None, now)
        .unwrap();
    let (status, body) = get(&h, "/entity/shop").await;
    assert_eq!(status, StatusCode::OK);
    let card = body
        .find(r#"<div class="card facts">"#)
        .expect("facts card missing");
    let addmetric = body.find(r#"class="addmetric""#).expect("add-metric row");
    let card = &body[card..addmetric];
    assert!(
        card.contains("The reporter could not reach the service."),
        "the one line: {card}"
    );
    assert!(!card.contains("kv"), "no rows: {card}");
}

#[tokio::test]
async fn home_page_lists_entities_and_backend_word() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", 100).unwrap();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"href="/entity/web""#));
    assert!(body.contains(r#"href="/entity/web1""#));
    // the fleet counts line carries "N service(s) · M host(s) · ok" (singular
    // for one — changed deliberately from "1 services").
    assert!(body.contains("1 service ·"), "{body}");
    assert!(!body.contains("1 services"), "{body}");
    assert!(
        body.contains("· ok</small>"),
        "brand status missing: {body}"
    );
    // no stale banner while ok
    assert!(
        !body.contains("class=\"banner\""),
        "unexpected banner: {body}"
    );
}

// --- the rail in four sections: the bottom bar buttons ----

#[tokio::test]
async fn home_rail_has_the_sections_in_order() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", 100).unwrap();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    let events = body.find(r#"id="sec-events""#).unwrap();
    let hosts = body.find(r#"id="sec-hosts""#).unwrap();
    let services = body.find(r#"id="sec-services""#).unwrap();
    assert!(events < hosts && hosts < services, "sections out of order");
    // no jobs in this snapshot: the section is omitted, not emptied
    assert!(!body.contains(r#"id="sec-jobs""#), "no jobs here");
    // the header's jump button is gone
    assert!(!body.contains("data-jump"), "jump button removed");
}

/// a bottom-bar button's inner HTML (an icon, then its label), found by an attribute.
fn bar_button<'a>(body: &'a str, attr: &str) -> &'a str {
    let at = body.find(attr).unwrap_or_else(|| panic!("no {attr}"));
    let inner = &body[at..];
    let inner = &inner[inner.find('>').unwrap() + 1..];
    &inner[..inner.find("</button>").unwrap()]
}

#[tokio::test]
async fn bottom_bar_has_the_section_buttons() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", 100).unwrap();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_empty_fleet(&h.cache);
    let (status, page) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    // the top bar has page tabs, not section links
    // (the desktop rail shows the sections).
    let tabs = &page[page.find(r#"<nav class="navtabs""#).unwrap()..];
    let tabs = &tabs[..tabs.find("</nav>").unwrap()];
    assert!(!tabs.contains("data-goto"), "{tabs}");
    let body = &page[page.find(r#"<nav class="tabs""#).unwrap()..];
    // the home bar: Feed · Hosts · Services — a button per present
    // section, in the rail's order, nothing else
    let feed = body.find(r#"data-tab="feed""#).unwrap();
    let hosts = body.find(r#"data-goto="sec-hosts""#).unwrap();
    let services = body.find(r#"data-goto="sec-services""#).unwrap();
    assert!(feed < hosts && hosts < services, "bar order");
    assert!(
        bar_button(body, r#"data-goto="sec-hosts""#).ends_with("<span>Hosts</span>"),
        "Hosts label"
    );
    assert!(
        bar_button(body, r#"data-goto="sec-services""#).ends_with("<span>Services</span>"),
        "Services label"
    );
    assert!(
        !body.contains(r#"data-goto="sec-jobs""#),
        "no Jobs button without jobs"
    );
    assert!(
        !body.contains(r#"data-tab="entity""#),
        "no entity button on the fleet card page"
    );
    assert!(!body.contains("data-jump"), "no jump button");
}

#[tokio::test]
async fn bottom_bar_entity_button_names_the_entity() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", 100).unwrap();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (status, page) = get(&h, "/entity/web1").await;
    assert_eq!(status, StatusCode::OK);
    let body = &page[page.find(r#"<nav class="tabs""#).unwrap()..];
    // the entity bar: Feed · Hosts · Services, then the fifth button —
    // the entity's name, aria-labelled "<name> charts"
    let feed = body.find(r#"data-tab="feed""#).unwrap();
    let hosts = body.find(r#"data-goto="sec-hosts""#).unwrap();
    let services = body.find(r#"data-goto="sec-services""#).unwrap();
    let ent = body.find(r#"data-tab="entity""#).unwrap();
    assert!(
        feed < hosts && hosts < services && services < ent,
        "bar order"
    );
    assert!(
        !body.contains(r#"data-goto="sec-jobs""#),
        "no Jobs button without jobs"
    );
    assert!(
        bar_button(body, r#"data-tab="entity" aria-label="web1 charts""#)
            .ends_with("<span>web1</span>"),
        "fifth button is the entity name: {}",
        &body[ent..(ent + 160).min(body.len())]
    );
}

#[tokio::test]
async fn home_rail_lists_the_services_jobs_as_a_section() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", 100).unwrap();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_service_jobs(
        &h.cache,
        "web",
        vec![
            cache::JobRow {
                sentence: "nightly-backup: last good 6 h ago".into(),
                warn: false,
            },
            cache::JobRow {
                sentence: "sync: overdue by 3 h".into(),
                warn: true,
            },
        ],
    );
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    let hosts = body.find(r#"id="sec-hosts""#).unwrap();
    let services = body.find(r#"id="sec-services""#).unwrap();
    let jobs = body.find(r#"id="sec-jobs""#).unwrap();
    assert!(hosts < services && services < jobs, "sections out of order");
    // the bar gains the Jobs button when there are jobs
    assert!(
        bar_button(&body, r#"data-goto="sec-jobs""#).ends_with("<span>Jobs</span>"),
        "Jobs button in the bar"
    );
    let sec = body[jobs..]
        .split_once("</section>")
        .map(|(a, _)| a)
        .unwrap_or("");
    // one row per job: the service name, the sentence, the right bar
    assert!(sec.contains(r#"href="/entity/web""#));
    assert!(sec.contains("nightly-backup: last good 6 h ago"));
    assert!(sec.contains("sync: overdue by 3 h"));
    let class_before = |sec: &str, marker: &str| -> String {
        let i = sec.find(marker).unwrap();
        sec[i.saturating_sub(200)..i].to_string()
    };
    assert!(
        class_before(sec, "last good 6 h ago").contains(r#"class="item ok""#),
        "fresh job gets the ok bar"
    );
    assert!(
        class_before(sec, "overdue by 3 h").contains(r#"class="item warn""#),
        "overdue job gets the warn bar"
    );
}

#[tokio::test]
async fn home_page_shows_stale_banner() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", 100).unwrap();
    publish_fleet(&h.cache, Some(9999), cache::BackendStatus::Stale);
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("class=\"banner\""));
    assert!(body.contains("stale data"), "{body}");
}

/// worst_status must take the MAX rank across backends: with the first
/// backend Ok and the second Down, the banner and brand word must reflect
/// Down. Guards the a9e4908 fix (initialised to Down, computed min) and a
/// first-wins regression, which the single-backend tests cannot catch.
#[tokio::test]
async fn home_page_worst_status_is_max_across_backends() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", 100).unwrap();
    // First backend healthy — a first-wins or last-wins-Ok implementation
    // would render no banner and brand word "ok".
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let mut snap = h.cache.get().as_ref().clone();
    snap.backends.push(cache::BackendHealth {
        name: "logs".into(),
        url: "http://127.0.0.1:9111".into(),
        status: cache::BackendStatus::Down,
        sample_age_secs: None,
        last_check: snap.generated_at,
        error: Some("connection refused".into()),
    });
    h.cache.publish(snap);
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("class=\"banner\""),
        "no banner with [Ok, Down]: {body}"
    );
    assert!(body.contains("backend unreachable"), "{body}");
    assert!(
        body.contains("· down</small>"),
        "brand word not down: {body}"
    );
    // And the reverse order must give the same answer.
    let mut snap2 = h.cache.get().as_ref().clone();
    snap2.backends.reverse();
    h.cache.publish(snap2);
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("backend unreachable"),
        "order-dependent worst_status: {body}"
    );
}

#[tokio::test]
async fn alerts_page_renders() {
    let h = harness();
    let (status, body) = get(&h, "/alerts").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Nothing firing. Nothing pending."));
    assert!(body.contains("New silence"));
}

/// an active alert without a value (a relay or job rule) reads
/// "e1 · firing · since 1m ago", not "… · — ·".
#[tokio::test]
async fn alerts_page_omits_a_missing_value() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.set_alert_state(
        "r1",
        "e1",
        "firing",
        now - 60,
        120,
        None,
        None,
        "on fire",
        "d",
        None,
    )
    .unwrap();
    let (_, body) = get(&h, "/alerts").await;
    assert!(body.contains("e1 · firing · since"), "{body}");
    assert!(!body.contains("· —"), "a dash for a missing value: {body}");
}

#[tokio::test]
async fn ack_flow_firing_to_acked_then_conflict() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.set_alert_state(
        "r1",
        "e1",
        "firing",
        now - 60,
        120,
        None,
        None,
        "on fire",
        "d",
        Some(4.0),
    )
    .unwrap();

    // acked rows are not visible in load_alert_states until ack? pending/firing/acked all are
    let (status, _) = post_form(&h, "/alerts/r1/e1/ack", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let s = h.db.load_alert_states().unwrap()[0].clone();
    assert_eq!(s.state, "acked");
    // an ack event was logged
    assert!(h
        .db
        .recent_events(5)
        .unwrap()
        .iter()
        .any(|e| e.state == "acked"));

    // A second ack (a double tap, a stale page) goes back to the page,
    // which shows it acked; nothing changes.
    let (status, _) = post_form(&h, "/alerts/r1/e1/ack", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(h.db.load_alert_states().unwrap()[0].state, "acked");

    // unknown rule conflicts too
    let (status, _) = post_form(&h, "/alerts/nope/nope/ack", "").await;
    assert_eq!(status, StatusCode::CONFLICT);
}

// A push-notification tap acks and lands on the entity page with
// an "acknowledged" line — not a bounce to /alerts. The token stays
// single-use: a second GET falls back to /alerts.
#[tokio::test]
async fn token_ack_lands_on_entity_page_with_landing_line() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("e1", "service", None, "", now).unwrap();
    h.db.set_alert_state(
        "r1",
        "e1",
        "firing",
        now - 60,
        120,
        None,
        None,
        "running hot",
        "e1 is running hot (57.0 \u{b0}C)",
        Some(57.0),
    )
    .unwrap();
    // Mint a deep link through a Pushover sharing the same db (public_url set).
    let pcfg = config::Config {
        public_url: "http://10.0.0.10:8787".into(),
        ..Default::default()
    };
    let p = pushover::Pushover::new(Arc::new(pcfg), Arc::clone(&h.db));
    let link = p.mint_ack_link("r1", "e1").unwrap();
    let uri = "/".to_string()
        + &link
            .split_once("://")
            .unwrap()
            .1
            .split('/')
            .skip(1)
            .collect::<Vec<_>>()
            .join("/");

    // GET acks and redirects to the entity page, not /alerts. The
    // request carries a tailnet peer so the deep link is accepted.
    let (status, loc) = oneshot_loc(&h, req_peer(&uri, "10.0.0.10".parse().unwrap(), None)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(loc.as_deref(), Some("/entity/e1?land=r1"), "{uri}");
    let s = h.db.load_alert_states().unwrap()[0].clone();
    assert_eq!(s.state, "acked");

    // The landing line renders from the acked alert state.
    let (status, body) = get(&h, "/entity/e1?land=r1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("acknowledged"), "{body}");
    assert!(body.contains("e1 is running hot (57.0 \u{b0}C)"), "{body}");

    // The token is single-use: a second GET falls back to /alerts.
    let (_status, loc) = oneshot_loc(&h, req_peer(&uri, "10.0.0.10".parse().unwrap(), None)).await;
    assert_eq!(loc.as_deref(), Some("/alerts"));
}

/// make every rule in `firing` firing on e1 and mint one group deep
/// link that lists `link_rules` (same public_url as `minted_link`);
/// returns the path.
async fn minted_group_link(h: &Harness, firing: &[&str], link_rules: &[&str]) -> String {
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("e1", "service", None, "", now).unwrap();
    for (i, rid) in firing.iter().enumerate() {
        let sentence = format!("e1 is running hot (5{}.0 \u{b0}C)", i + 1);
        h.db.set_alert_state(
            rid,
            "e1",
            "firing",
            now - 60,
            120,
            None,
            None,
            "running hot",
            &sentence,
            Some(50.0 + i as f64),
        )
        .unwrap();
    }
    let pcfg = config::Config {
        public_url: "http://10.0.0.10:8787".into(),
        ..Default::default()
    };
    let p = pushover::Pushover::new(Arc::new(pcfg), Arc::clone(&h.db));
    let ids: Vec<String> = link_rules.iter().map(|r| r.to_string()).collect();
    let link = p.mint_group_ack_link("e1", &ids).unwrap();
    "/".to_string()
        + &link
            .split_once("://")
            .unwrap()
            .1
            .split('/')
            .skip(1)
            .collect::<Vec<_>>()
            .join("/")
}

fn alert_states(h: &Harness) -> std::collections::HashMap<String, String> {
    h.db.load_alert_states()
        .unwrap()
        .into_iter()
        .map(|s| (s.rule_id, s.state))
        .collect()
}

// one deep link acks every rule it lists; rules outside the
// list keep firing; the tap lands on the entity page.
#[tokio::test]
async fn group_token_ack_acks_every_listed_rule() {
    let h = harness();
    let uri = minted_group_link(&h, &["r1", "r2", "r3"], &["r1", "r2"]).await;

    let (status, loc) = oneshot_loc(&h, req_peer(&uri, "10.0.0.10".parse().unwrap(), None)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(loc.as_deref(), Some("/entity/e1?land=r1"), "{uri}");

    let s = alert_states(&h);
    assert_eq!(s.get("r1").map(String::as_str), Some("acked"), "{s:?}");
    assert_eq!(s.get("r2").map(String::as_str), Some("acked"), "{s:?}");
    assert_eq!(s.get("r3").map(String::as_str), Some("firing"), "{s:?}");
}

// the token is only valid for the rules it lists: used on a path
// rule outside the list, it acks nothing.
#[tokio::test]
async fn group_token_rejects_path_rule_not_in_list() {
    let h = harness();
    let uri = minted_group_link(&h, &["r1", "r2", "r3"], &["r1", "r2"]).await;
    let tok = uri.rsplit_once("token=").unwrap().1.to_string();

    let (status, loc) = oneshot_loc(
        &h,
        req_peer(
            &format!("/alerts/r3/e1/ack?token={tok}"),
            "10.0.0.10".parse().unwrap(),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(loc.as_deref(), Some("/alerts"));

    let s = alert_states(&h);
    assert_eq!(s.get("r1").map(String::as_str), Some("firing"), "{s:?}");
    assert_eq!(s.get("r2").map(String::as_str), Some("firing"), "{s:?}");
    assert_eq!(s.get("r3").map(String::as_str), Some("firing"), "{s:?}");
}

// the group token is single-use like the single-rule one: a second
// tap acks nothing new and falls back to /alerts.
#[tokio::test]
async fn group_token_is_single_use() {
    let h = harness();
    let uri = minted_group_link(&h, &["r1", "r2"], &["r1", "r2"]).await;
    let peer = "10.0.0.10".parse().unwrap();

    let (status, loc) = oneshot_loc(&h, req_peer(&uri, peer, None)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{uri}");
    assert_eq!(loc.as_deref(), Some("/entity/e1?land=r1"), "{uri}");

    let (status, loc) = oneshot_loc(&h, req_peer(&uri, peer, None)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(loc.as_deref(), Some("/alerts"));
    let s = alert_states(&h);
    assert_eq!(s.get("r1").map(String::as_str), Some("acked"), "{s:?}");
    assert_eq!(s.get("r2").map(String::as_str), Some("acked"), "{s:?}");
}

// An entity known to the DB but absent from the latest snapshot
// renders with the stored kind, not a hard-coded "service".
#[tokio::test]
async fn unknown_entity_fallback_uses_db_kind() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "rpi 4", 100)
        .unwrap();
    let (status, body) = get(&h, "/entity/web1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("\"kind\":\"host\"") || body.contains("class=\"kind\">host<"),
        "{body}"
    );
    assert!(!body.contains("\"kind\":\"service\""), "{body}");
    assert!(body.contains("rpi 4"), "stored desc should render: {body}");
}

#[tokio::test]
async fn silence_create_and_remove_roundtrip() {
    let h = harness();

    let (status, _) = post_form(
        &h,
        "/silences",
        "rule_id=r1&entity=e1&duration=3600&comment=deploy",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let silences =
        h.db.active_silences(chrono::Utc::now().timestamp())
            .unwrap();
    assert_eq!(silences.len(), 1);
    assert_eq!(silences[0].rule_id, "r1");
    assert_eq!(silences[0].entity, "e1");
    assert_eq!(silences[0].comment, "deploy");
    assert_eq!(silences[0].ends - silences[0].starts, 3600);
    let id = silences[0].id;

    // it is visible on the alerts page
    let (_, body) = get(&h, "/alerts").await;
    assert!(body.contains("deploy"), "silence comment missing from page");
    assert!(body.contains(&format!("action=\"/silences/{id}/remove\"")));

    let (status, _) = post_form(&h, &format!("/silences/{id}/remove"), "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(h
        .db
        .active_silences(chrono::Utc::now().timestamp())
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn silence_refused_for_a_never_silence_rule() {
    let mut c = config::Config::default();
    let rule = |id: &str, silence: config::SilencePolicy| config::Rule {
        id: id.into(),
        summary: "s".into(),
        description: "d".into(),
        expr: "x".into(),
        entity: "db1".into(),
        severity: config::Severity::Page,
        for_duration: None,
        samples_expr: None,
        display: None,
        silence,
        renotify: None,
        gap: None,
        owner: None,
        unit: None,
    };
    c.alerts.rules = vec![
        rule("deploy.tripwire", config::SilencePolicy::Never),
        rule("other", config::SilencePolicy::Allow),
    ];
    let h = harness_cfg(c);
    let now = chrono::Utc::now().timestamp();
    let (status, _) = post_form(
        &h,
        "/silences",
        "rule_id=deploy.tripwire&entity=db1&duration=3600",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        h.db.active_silences(chrono::Utc::now().timestamp())
            .unwrap()
            .is_empty(),
        "nothing stored"
    );
    // An ordinary rule still silences.
    let (status, _) = post_form(&h, "/silences", "rule_id=other&entity=db1&duration=3600").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.db.active_silences(chrono::Utc::now().timestamp())
            .unwrap()
            .len(),
        1
    );
    // The /alerts form does not offer it, and a wildcard says what it skips.
    post_form(&h, "/silences", "entity=db1&duration=3600").await;
    let (_, body) = get(&h, "/alerts").await;
    assert!(
        !body.contains("<option value=\"deploy.tripwire\">"),
        "{body}"
    );
    assert!(body.contains("<option value=\"other\">"), "{body}");
    assert!(
        body.contains("entity db1 except rules that cannot be silenced"),
        "{body}"
    );
    // One stored before the marker (straight into the db) says it is ignored.
    h.db.add_silence("deploy.tripwire", "", "old", now - 60, now + 3600, now)
        .unwrap();
    let (_, body) = get(&h, "/alerts").await;
    assert!(
        body.contains("rule deploy.tripwire (ignored: this rule cannot be silenced)"),
        "{body}"
    );
    // The entity page's firing card has no silence button for it.
    // (publish_fleet's one entity is "web"; the rule id is what matters.)
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    h.db.set_alert_state(
        "deploy.tripwire",
        "web",
        "firing",
        now - 60,
        0,
        None,
        None,
        "web had a deploy (#3)",
        "d",
        Some(3.0),
    )
    .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(body.contains("Acknowledge"), "{body}");
    assert!(!body.contains("Silence 4 h"), "{body}");
}

#[tokio::test]
async fn silence_defaults_and_clamps() {
    let h = harness();

    // no fields at all: whole fleet, default 4h. `now` is read after the
    // POST: read before, a second boundary put starts > now and flaked.
    post_form(&h, "/silences", "").await;
    let s = &h
        .db
        .active_silences(chrono::Utc::now().timestamp())
        .unwrap()[0];
    assert_eq!(s.rule_id, "");
    assert_eq!(s.entity, "");
    assert_eq!(s.ends - s.starts, 14400);

    // absurd duration is clamped to 7 days
    post_form(&h, "/silences", "duration=999999999").await;
    post_form(&h, "/silences", "duration=-5").await;
    let all =
        h.db.active_silences(chrono::Utc::now().timestamp())
            .unwrap();
    assert_eq!(all.len(), 3);
    let durs: Vec<i64> = all.iter().map(|s| s.ends - s.starts).collect();
    assert!(durs.contains(&(7 * 86400)));
    assert!(
        durs.contains(&300),
        "negative clamps to the 300s floor: {durs:?}"
    );
}

#[tokio::test]
async fn token_ack_unknown_token_still_redirects() {
    let h = harness();
    // carries a tailnet peer so the request passes the source check.
    let req = req_peer(
        "/alerts/r1/e1/ack?token=deadbeef",
        "10.0.0.10".parse().unwrap(),
        None,
    );
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
}

/// mint a firing alert r1/e1 and a fresh deep link for it.
async fn minted_link(h: &Harness) -> String {
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("e1", "service", None, "", now).unwrap();
    h.db.set_alert_state(
        "r1",
        "e1",
        "firing",
        now - 60,
        120,
        None,
        None,
        "running hot",
        "e1 is running hot (57.0 \u{b0}C)",
        Some(57.0),
    )
    .unwrap();
    let pcfg = config::Config {
        public_url: "http://10.0.0.10:8787".into(),
        ..Default::default()
    };
    let p = pushover::Pushover::new(Arc::new(pcfg), Arc::clone(&h.db));
    let link = p.mint_ack_link("r1", "e1").unwrap();
    "/".to_string()
        + &link
            .split_once("://")
            .unwrap()
            .1
            .split('/')
            .skip(1)
            .collect::<Vec<_>>()
            .join("/")
}

// a deep-link ack from a public address is 403 with a plain
// sentence, and the token is NOT consumed: the same token acks from the LAN.
#[tokio::test]
async fn token_ack_from_public_ip_is_403_and_keeps_token() {
    let h = harness();
    let uri = minted_link(&h).await;

    let (status, body) =
        oneshot_status_body(&h, req_peer(&uri, "203.0.113.5".parse().unwrap(), None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    assert!(body.contains("only from the LAN or the tailnet"), "{body}");

    // the token survived: the LAN tap acks and lands on the entity page
    let (status, loc) = oneshot_loc(&h, req_peer(&uri, "10.1.0.20".parse().unwrap(), None)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{uri}");
    assert_eq!(loc.as_deref(), Some("/entity/e1?land=r1"), "{uri}");
    assert_eq!(h.db.load_alert_states().unwrap()[0].state, "acked");
}

// X-Forwarded-For is never trusted; the TCP peer decides.
#[tokio::test]
async fn token_ack_ignores_x_forwarded_for() {
    let h = harness();
    let uri = minted_link(&h).await;

    let (status, body) = oneshot_status_body(
        &h,
        req_peer(&uri, "203.0.113.5".parse().unwrap(), Some("10.1.0.2")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    assert!(body.contains("only from the LAN or the tailnet"), "{body}");

    // and the token was kept: the LAN tap still acks
    let (status, loc) = oneshot_loc(&h, req_peer(&uri, "10.1.0.20".parse().unwrap(), None)).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{uri}");
    assert_eq!(loc.as_deref(), Some("/entity/e1?land=r1"), "{uri}");
}

// without a TCP peer (no ConnectInfo in the request) the
// deep link is 403, not a redirect.
#[tokio::test]
async fn token_ack_without_peer_is_403() {
    let h = harness();
    let req = Request::builder()
        .uri("/alerts/r1/e1/ack?token=deadbeef")
        .header("host", "localhost")
        .body(Body::empty())
        .unwrap();
    let (status, body) = oneshot_status_body(&h, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("only from the LAN or the tailnet"), "{body}");
}

// mesh_or_lan range edges.
#[test]
fn mesh_or_lan_range_edges() {
    let t = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
    // 100.64.0.0/10 Tailscale CGNAT edges
    assert!(!web::mesh_or_lan(t("100.63.255.255")));
    assert!(web::mesh_or_lan(t("100.64.0.1")));
    assert!(web::mesh_or_lan(t("100.127.255.255")));
    assert!(!web::mesh_or_lan(t("100.128.0.0")));
    // 172.16.0.0/12 edges
    assert!(!web::mesh_or_lan(t("172.15.0.1")));
    assert!(web::mesh_or_lan(t("172.31.255.255")));
    // IPv6: Tailscale ULA, public GUA, IPv4-mapped
    assert!(web::mesh_or_lan(t("fd7a:115c:a1e0::1")));
    assert!(!web::mesh_or_lan(t("2001:db8::1")));
    assert!(web::mesh_or_lan(t("::ffff:192.168.1.1")));
    assert!(!web::mesh_or_lan(t("::ffff:8.8.8.8")));
}

#[tokio::test]
async fn assets_are_served_with_mime_types() {
    let h = harness();
    let req = Request::builder()
        .uri("/assets/app.css")
        .header("host", "localhost")
        .body(Body::empty())
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/css; charset=utf-8");
    assert!(resp.headers().contains_key("cache-control"));
    // The fonts the built-in look names, as woff2; it serves no other look's faces.
    let (fonts, absent): (&[&str], &[&str]) = (&[SANS, MONO], &[LOOK_SANS, LOOK_DISPLAY]);
    for font in fonts.iter().chain(absent) {
        let named = KIT_CSS.contains(&format!(r#"url("fonts/{font}")"#));
        assert_eq!(named, fonts.contains(font), "{font}");
        let req = Request::builder()
            .uri(format!("/assets/fonts/{font}"))
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap();
        let resp = h.app.clone().oneshot(req).await.unwrap();
        if fonts.contains(font) {
            assert_eq!(resp.status(), StatusCode::OK, "{font}");
            assert_eq!(resp.headers()["content-type"], "font/woff2");
        } else {
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{font}");
        }
    }
}
const KIT_CSS: &str = include_str!("../assets/plain/plain.css");
const SANS: &str = "instrument-sans-latin.woff2";
const MONO: &str = "jetbrains-mono-latin.woff2";
const LOOK_SANS: &str = "plus-jakarta-sans-latin.woff2";
const LOOK_DISPLAY: &str = "space-grotesk-latin.woff2";

/* ---------------- self-metrics + out-of-cache series ---------------- */

/// Publish the usual fleet but with panel points at real (near-now)
/// timestamps, so a series window inside the cached 24 h span matches.
fn publish_recent_points(cache: &cache::Cache) {
    publish_fleet(cache, Some(3), cache::BackendStatus::Ok);
    let mut snap = cache.get().as_ref().clone();
    let now = chrono::Utc::now().timestamp() as f64;
    for e in &mut snap.entities {
        for p in &mut e.panels {
            p.series.points = vec![prom_sample(now - 600.0, 0.4), prom_sample(now - 300.0, 0.5)];
        }
    }
    cache.publish(snap);
}

#[tokio::test]
async fn metrics_endpoint_reports_pass_stats() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (status, body) = get(&h, "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("curlew_last_pass_timestamp_seconds "),
        "{body}"
    );
    assert!(
        body.contains("curlew_pass_duration_seconds "),
        "base units: {body}"
    );
    assert!(!body.contains("_ms "), "no millisecond series: {body}");
    assert!(body.contains("curlew_pass_queries "), "{body}");
    assert!(
        body.contains("curlew_backend_sample_age_seconds 3"),
        "{body}"
    );
    assert!(
        body.contains("# TYPE curlew_pass_queries gauge"),
        "prometheus format: {body}"
    );
}

#[tokio::test]
async fn series_endpoint_serves_cached_window() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_recent_points(&h.cache);
    let now = chrono::Utc::now().timestamp();
    let (status, body) = get(
        &h,
        &format!("/entity/web/series?from={}&to={}", now - 3600, now),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["entity"], "web");
    assert!(v["step"].as_f64().unwrap() >= 300.0, "step floor: {body}");
    let err: serde_json::Value = v["panels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "svc.err")
        .cloned()
        .expect("panel svc.err: {body}");
    let pts = err["points"].as_array().unwrap();
    assert!(pts.len() >= 2, "in-cache points: {body}");
    assert_eq!(
        pts[0].as_array().unwrap().len(),
        2,
        "Sample is [ts, v]: {body}"
    );
}

#[tokio::test]
async fn series_endpoint_sums_a_lines_panel_out_of_cache() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let now = chrono::Utc::now().timestamp();
    let t = (now - 2 * 86_400) as f64;
    let prom = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "matrix", "result": [
                { "metric": { "device": "nvme0n1" }, "values": [[t, "7"]] },
                { "metric": { "device": "nvme1n1" }, "values": [[t, "4"]] }
            ] }
        })))
        .mount(&prom)
        .await;
    let mut cfg = config::Config::default();
    cfg.backends.metrics = prom.uri();
    let h = harness_cfg(cfg);
    h.db.upsert_entity("build1", "host", None, "", now).unwrap();
    let (status, body) = get(
        &h,
        &format!(
            "/entity/build1/series?from={}&to={}",
            now - 3 * 86_400,
            now - 86_400 - 3600
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let disk = v["panels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "host.disk")
        .cloned()
        .unwrap();
    assert_eq!(
        disk["points"],
        serde_json::json!([[t, 11.0]]),
        "disk write's headline is both disks: {body}"
    );
}

#[tokio::test]
async fn series_endpoint_rejects_bad_windows_and_unknown_entities() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    let (s, _) = get(&h, &format!("/entity/web/series?from={now}&to={now}")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "from == to");
    let (s, _) = get(
        &h,
        &format!("/entity/web/series?from={}&to={now}", now - 40 * 86_400),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "span > 30 days");
    let (s, _) = get(
        &h,
        &format!("/entity/nosuch/series?from={}&to={}", now - 3600, now),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "unknown entity");
}

#[tokio::test]
async fn series_endpoint_also_serves_the_api_alias() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_recent_points(&h.cache);
    let now = chrono::Utc::now().timestamp();
    let (s1, b1) = get(
        &h,
        &format!("/entity/web/series?from={}&to={}", now - 3600, now),
    )
    .await;
    let (s2, b2) = get(
        &h,
        &format!("/api/entities/web/series?from={}&to={}", now - 3600, now),
    )
    .await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(s2, StatusCode::OK, "the canonical path");
    assert_eq!(b1, b2);
}

#[tokio::test]
async fn series_endpoint_rate_limits() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_recent_points(&h.cache);
    let now = chrono::Utc::now().timestamp();
    let uri = format!("/entity/web/series?from={}&to={}", now - 3600, now);
    let mut saw_429 = false;
    for _ in 0..40 {
        let (s, _) = get(&h, &uri).await;
        if s == StatusCode::TOO_MANY_REQUESTS {
            saw_429 = true;
            break;
        }
        assert_eq!(s, StatusCode::OK);
    }
    assert!(saw_429, "limit is 30/60s; 40 rapid requests must hit it");
}

#[tokio::test]
async fn home_header_word_is_the_fleet_worst_not_just_backends() {
    // the backend is fresh, but the pass computed a page-severity
    // alert on web -> the header word and the fleet card say "down", and
    // the rail row carries the page bar.
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", 100).unwrap();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    snap.entities[0].entity.status = "down".into();
    h.db.set_entity_status("web", "down").unwrap(); // the pass persists it
    h.cache.publish(snap);
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("· down</small>"),
        "header word must be the fleet worst, not the backend"
    );
    // the home stage is now the worst entity (web, down), not a
    // fleet card — changed deliberately.
    assert!(
        body.contains("<h1>web "),
        "home stage is the down entity: {body}"
    );
    assert!(
        body.split(r#"href="/entity/web""#)
            .next()
            .unwrap()
            .contains("ent page"),
        "down entity row carries the page bar: {body}"
    );

    // A degraded entity reads "degraded" while the backend stays ok.
    let mut snap = (*h.cache.get()).clone();
    snap.entities[0].entity.status = "degraded".into();
    h.cache.publish(snap);
    let (_, body) = get(&h, "/").await;
    assert!(
        body.contains("· degraded</small>"),
        "degraded fleet word: {body}"
    );
}

// --- POST /events/deploy (D9) ------------------------------------

fn deploy_app() -> (axum::Router, tmp::TmpDir) {
    let dir = tmp::TmpDir::new("events");
    let db = Arc::new(db::Db::open(&dir.join("curlew.db")).unwrap());
    let mut cfg = config::Config {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    cfg.events.deploy_token = "sekrit".into();
    let cfg = Arc::new(cfg);
    let cache = Arc::new(cache::Cache::new());
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&db)));
    (AppState::new(cfg, db, cache, pushover).app(), dir)
}

async fn post_json(
    app: &axum::Router,
    uri: &str,
    auth: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", "localhost");
    if let Some(a) = auth {
        builder = builder.header("authorization", a);
    }
    let resp = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn deploy_endpoint_disabled_without_token() {
    let h = harness();
    let (status, body) = post_json(
        &h.app,
        "/events/deploy",
        Some("Bearer x"),
        r#"{"entity":"web1"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn deploy_endpoint_requires_bearer_token() {
    let (app, _dir) = deploy_app();
    let (status, _) = post_json(&app, "/events/deploy", None, r#"{"entity":"web1"}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = post_json(
        &app,
        "/events/deploy",
        Some("Bearer wrong"),
        r#"{"entity":"web1"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn deploy_endpoint_rejects_bad_entity_and_records_good_one() {
    let (app, dir) = deploy_app();
    let (status, _) = post_json(
        &app,
        "/events/deploy",
        Some("Bearer sekrit"),
        r#"{"entity":"pi 4<script>"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = post_json(
        &app,
        "/events/deploy",
        Some("Bearer sekrit"),
        r#"{"entity":"web1","note":"v1.2.3"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
    let v: serde_json::Value =
        serde_json::from_str(text.trim_end().split('\n').next_back().unwrap()).unwrap();
    assert_eq!(v["entity"], "web1");
    assert_eq!(v["kind"], "deploy");
    assert_eq!(v["note"], "v1.2.3");
}

// the summary card's bar is the rule's severity, not
// the state; an info alert is never the primary action.
#[tokio::test]
async fn summary_card_bar_follows_rule_severity() {
    let dir = tmp::TmpDir::new("sevcard");
    let db = Arc::new(db::Db::open(&dir.join("curlew.db")).unwrap());
    let mut c = config::Config::default();
    let rule = |id: &str, sev: config::Severity| config::Rule {
        id: id.into(),
        summary: "s".into(),
        description: "d".into(),
        expr: "x".into(),
        entity: "web".into(),
        severity: sev,
        for_duration: None,
        samples_expr: None,
        display: None,
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: None,
        unit: None,
    };
    c.alerts.rules = vec![
        rule("w1", config::Severity::Warn),
        rule("i1", config::Severity::Info),
    ];
    let cfg = Arc::new(c);
    let cache = Arc::new(cache::Cache::new());
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&db)));
    let app = AppState::new(cfg, Arc::clone(&db), Arc::clone(&cache), pushover).app();
    let h = Harness {
        app,
        db,
        cache,
        tmp: dir,
    };
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    let now = chrono::Utc::now().timestamp();
    h.db.set_alert_state(
        "w1",
        "web",
        "firing",
        now - 60,
        0,
        None,
        None,
        "web is slow (900 ms)",
        "d",
        Some(900.0),
    )
    .unwrap();
    h.db.set_alert_state(
        "i1",
        "web",
        "firing",
        now - 30,
        0,
        None,
        None,
        "web certificate renews in 20 days",
        "d",
        Some(20.0),
    )
    .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let (status, body) = get(&h, "/entity/web").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("class=\"item warn\""),
        "firing warn renders amber: {body}"
    );
    assert!(
        body.contains("class=\"item info\""),
        "firing info renders info: {body}"
    );
    assert!(
        !body.contains("class=\"item page\""),
        "no rule here is a page: {body}"
    );
    assert_eq!(
        body.matches("btn primary").count(),
        1,
        "the info alert has no primary"
    );
}

// exactly one primary with N firing alerts, on the
// most severe one.
#[tokio::test]
async fn one_primary_with_two_firing_alerts_on_the_most_severe() {
    let dir = tmp::TmpDir::new("primary");
    let db = Arc::new(db::Db::open(&dir.join("curlew.db")).unwrap());
    let mut c = config::Config::default();
    let rule = |id: &str, sev: config::Severity| config::Rule {
        id: id.into(),
        summary: "s".into(),
        description: "d".into(),
        expr: "x".into(),
        entity: "web".into(),
        severity: sev,
        for_duration: None,
        samples_expr: None,
        display: None,
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: None,
        unit: None,
    };
    c.alerts.rules = vec![
        rule("warn1", config::Severity::Warn),
        rule("page1", config::Severity::Page),
    ];
    let cfg = Arc::new(c);
    let cache = Arc::new(cache::Cache::new());
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&db)));
    let app = AppState::new(cfg, Arc::clone(&db), Arc::clone(&cache), pushover).app();
    let h = Harness {
        app,
        db,
        cache,
        tmp: dir,
    };
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    let now = chrono::Utc::now().timestamp();
    // The warn alert is newer; the page alert must still carry the primary.
    h.db.set_alert_state(
        "page1",
        "web",
        "firing",
        now - 600,
        0,
        None,
        None,
        "web is down (0 rps)",
        "d",
        Some(0.0),
    )
    .unwrap();
    h.db.set_alert_state(
        "warn1",
        "web",
        "firing",
        now - 60,
        0,
        None,
        None,
        "web is slow (900 ms)",
        "d",
        Some(900.0),
    )
    .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/entity/web").await;
    assert_eq!(
        body.matches("btn primary").count(),
        1,
        "one primary with two firing alerts"
    );
    let primary_at = body.find("btn primary").unwrap();
    let page_row = body.find("web is down").unwrap();
    let warn_row = body.find("web is slow").unwrap();
    assert!(
        page_row < primary_at && primary_at < warn_row,
        "the primary belongs to the page alert, listed first"
    );
    assert_eq!(
        body.matches(">Acknowledge</button>").count(),
        2,
        "the warn alert keeps a secondary ack"
    );
}

// a stale entity's card says when it was last seen,
// even while an alert fires (which outranks "stale" in the status word).
#[tokio::test]
async fn stale_entity_card_shows_last_seen_whatever_its_alert_state() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web", "service", None, "", now - 3600)
        .unwrap();
    h.db.set_alert_state(
        "r1",
        "web",
        "firing",
        now - 600,
        0,
        None,
        None,
        "web is down (0 rps)",
        "d",
        Some(0.0),
    )
    .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        body.contains("class=\"lastseen\">last seen "),
        "no last-seen line: {body}"
    );
    assert!(body.contains("(1h ago)"), "{body}");
    // A fresh entity has none.
    h.db.upsert_entity("web", "service", None, "", now).unwrap();
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        !body.contains("lastseen"),
        "fresh entity must not say last seen"
    );
}

// counters come from SQLite; the backlog and today's Pushover usage
// are gauges. A "Curlew is unwell" rule can be written from these alone.
#[tokio::test]
async fn metrics_exposes_counters_backlog_and_pushover_usage() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    h.db.incr("curlew_passes_total", "outcome=\"ok\"", 5)
        .unwrap();
    h.db.incr(
        "curlew_notifications_total",
        "channel=\"pushover\",outcome=\"failed\"",
        2,
    )
    .unwrap();
    let today = format!("day=\"{}\"", chrono::Utc::now().format("%Y-%m-%d"));
    h.db.incr("curlew_pushover_day_messages", &today, 7)
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    h.db.queue_push(now, "r1", "web1", "firing", "s", "m", "page", None, now)
        .unwrap();
    let (_, body) = get(&h, "/metrics").await;
    assert!(
        body.contains("# TYPE curlew_passes_total counter"),
        "{body}"
    );
    assert!(
        body.contains("curlew_passes_total{outcome=\"ok\"} 5"),
        "{body}"
    );
    assert!(
        body.contains("curlew_notifications_total{channel=\"pushover\",outcome=\"failed\"} 2"),
        "{body}"
    );
    assert!(body.contains("curlew_outbox_depth 1"), "{body}");
    assert!(body.contains("curlew_pushover_messages_today 7"), "{body}");
    assert!(
        !body.contains("curlew_pushover_day_messages"),
        "internal per-day rows stay internal: {body}"
    );
}

/// with no alert and no stat reading a value, the headline says
/// "no data", not "healthy" — a gap is not health.
#[tokio::test]
async fn summary_card_says_no_data_when_every_stat_is_a_gap() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    snap.entities[0].panels[0].current = None;
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        body.contains("class=\"headline \">no data<"),
        "headline: {body}"
    );
    assert!(!body.contains(">healthy<"), "{body}");
}

/// One chart key above the grid, not a legend under every card.
#[tokio::test]
async fn charts_share_one_key_above_the_grid() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/entity/web").await;
    assert_eq!(body.matches(r#"class="legend key""#).count(), 1, "{body}");
    let key = body.find(r#"class="legend key""#).unwrap();
    assert!(
        key < body.find(r#"class="grid two""#).unwrap(),
        "the key sits above the grid"
    );
    assert!(
        !body.contains(r#"<div class="legend">"#),
        "no per-card legend: {body}"
    );
    let key = &body[key..key + body[key..].find("</div>").unwrap()];
    assert!(
        key.contains(">now<") && key.contains(">yesterday<"),
        "{key}"
    );
    assert!(
        !key.contains(">deploy<"),
        "no deploy item without marks: {key}"
    );
}

// --- calmer cards -----------------------------------------------

/// The rail says nothing about a fresh entity; "no data" when stale.
#[tokio::test]
async fn rail_rows_are_quiet_when_fresh() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(!body.contains(">seen "), "{body}");
}

/// The summary card leaves an acknowledged alert to the headline and the feed.
#[tokio::test]
async fn summary_card_leaves_out_an_acknowledged_alert() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web", "service", None, "", now).unwrap();
    h.db.set_alert_state(
        "r1",
        "web",
        "acked",
        now - 60,
        0,
        None,
        None,
        "web is slow",
        "d",
        Some(2.0),
    )
    .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/entity/web").await;
    let card = &body[body.find("card sumcard").unwrap()..body.find(r#"class="layers""#).unwrap()];
    assert!(
        card.contains("acknowledged"),
        "the headline says it: {card}"
    );
    assert!(
        !card.contains("web is slow") && !card.contains("All clear"),
        "{card}"
    );
}

/// A chart with no data is a sentence, not an empty card.
#[tokio::test]
async fn a_panel_without_data_is_one_sentence() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    snap.entities[0].panels[0].series.points.clear();
    snap.entities[0].panels[0].current = None;
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(!body.contains(r#"data-panel-id="svc.err""#), "{body}");
    assert!(
        body.contains("No data yet from web for error rate."),
        "{body}"
    );
}

/// a chart the query budget left out keeps its card
/// and says why with the budget's number; it is not in the no-data sentence.
#[tokio::test]
async fn a_panel_left_out_for_budget_keeps_its_card_and_says_why() {
    let mut cfg = config::Config::default();
    cfg.poll.max_queries_per_pass = 160;
    let h = harness_cfg(cfg);
    h.db.upsert_entity("web", "service", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    let p = &mut snap.entities[0].panels[0];
    p.series = cache::PanelSeries::default();
    p.current = None;
    p.left_out = true;
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    let at = body
        .find(r#"data-panel-id="svc.err""#)
        .expect("the card stays");
    let card = &body[at..at + body[at..].find("</div>").unwrap()];
    assert!(
        card.contains("Not drawn this pass: Curlew&#39;s 160 queries per pass were all used."),
        "{card}"
    );
    assert!(!card.contains("chart-slot"), "{card}");
    assert!(!body.contains("No data yet from web"), "{body}");
}

/// A scheduled card: only problem stages carry a name (every cell keeps
/// one for screen readers); freshness lists only stale sources.
#[tokio::test]
async fn scheduled_card_names_only_what_is_wrong() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web", "service", None, "", now).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let sched = |sources: Vec<(String, i64)>| cache::ScheduleView {
        last_run_at: Some(now - 3600),
        duration_s: Some(5418.0),
        budget_s: Some(5400.0),
        next_run_at: Some(now + 7200),
        armed: Some(true),
        stages: vec![
            ("ingest".into(), "partial".into()),
            ("recommend".into(), "ok".into()),
        ],
        sources,
        fresh_within_s: 36 * 3600,
    };
    let mut snap = (*h.cache.get()).clone();
    snap.entities[0].schedule = Some(sched(vec![
        ("edgar".into(), 50 * 3600),
        ("fred".into(), 3600),
    ]));
    h.cache.publish(snap.clone());
    let (_, body) = get(&h, "/entity/web").await;
    assert!(body.contains(r#"<span class="stc partial" role="img" aria-label="ingest: partial" title="ingest: partial"><i></i>ingest</span>"#), "{body}");
    assert!(body.contains(r#"<span class="stc ok" role="img" aria-label="recommend: ok" title="recommend: ok"><i></i></span>"#), "{body}");
    assert!(
        body.contains("<span>edgar</span>") && !body.contains("<span>fred</span>"),
        "{body}"
    );
    assert!(body.contains("1 more, all fresh"), "{body}");
    assert!(
        body.contains("90.3 min / 90"),
        "rounding never hides a breach: {body}"
    );
    assert!(
        body.contains(r#"<div class="stat">"#),
        "a scheduled card keeps its stats: {body}"
    );
    // More than 8 stale: the rest are counted as stale, never as fresh.
    let mut many: Vec<(String, i64)> = (0..10).map(|i| (format!("s{i}"), 50 * 3600)).collect();
    many.push(("fred".into(), 3600));
    snap.entities[0].schedule = Some(sched(many));
    h.cache.publish(snap.clone());
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        body.contains("2 more stale") && body.contains("1 more, all fresh"),
        "{body}"
    );
    snap.entities[0].schedule = Some(sched(vec![("fred".into(), 3600)]));
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        !body.contains("card fresh"),
        "all fresh: the stat says it: {body}"
    );
}

/// The facts are one line; the list opens on a tap.
#[tokio::test]
async fn facts_fold_behind_a_tap() {
    let h = harness_cfg(facts_cfg());
    publish_service_now(&h.cache, "shop");
    let now = chrono::Utc::now().timestamp();
    h.db.set_report_state(
        "shop",
        now - 120,
        "status/1",
        Some("0.31.0"),
        true,
        Some(r#"{"v":"mi/1","b_wait":23,"a_list":["X"],"c_note":1}"#),
        now,
    )
    .unwrap();
    let (_, body) = get(&h, "/entity/shop").await;
    let card = &body[body.find(r#"<div class="card facts">"#).unwrap()
        ..body.find(r#"class="addmetric""#).unwrap()];
    assert!(
        card.contains("<details><summary>3 facts</summary>"),
        "{card}"
    );
    let d = card.find("<details>").unwrap();
    assert!(
        card.find("b_wait").unwrap() > d,
        "the rows sit inside: {card}"
    );
}

/// /alerts shows one row per alert episode ("pending 05:59 ·
/// firing 06:01 · resolved 06:03"), 8 of them and "+ N more", and keeps
/// New silence behind a tap.
#[tokio::test]
async fn alerts_page_folds_each_episode_into_one_row() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    let at = |m: i64| now - 3600 + m * 60;
    for (m, st) in [(0, "pending"), (2, "firing"), (4, "resolved")] {
        h.db.insert_alert_event(at(m), "r1", "web1", st, "web1 is hot", "", None, None)
            .unwrap();
    }
    for i in 0..9 {
        h.db.insert_alert_event(
            at(10 + i),
            &format!("q{i}"),
            "web",
            "firing",
            &format!("web rule {i}"),
            "",
            None,
            None,
        )
        .unwrap();
    }
    let (_, body) = get(&h, "/alerts").await;
    let evs = &body[body.find("Recent events").unwrap()..];
    assert_eq!(evs.matches(r#"<div class="ev "#).count(), 8, "{evs}");
    assert!(evs.contains("+ 2 more<"), "{evs}");
    // A full window says there may be older history too.
    let h = harness();
    for i in 0..60 {
        h.db.insert_alert_event(
            at(i),
            &format!("w{i}"),
            "web",
            "firing",
            "x",
            "",
            None,
            None,
        )
        .unwrap();
    }
    let (_, body) = get(&h, "/alerts").await;
    assert!(body.contains("+ 52 more and older"), "{body}");
    let (_, body) = {
        let h = harness();
        for (m, st) in [(0, "pending"), (2, "firing"), (4, "resolved")] {
            h.db.insert_alert_event(at(m), "r1", "web1", st, "web1 is hot", "", None, None)
                .unwrap();
        }
        get(&h, "/alerts").await
    };
    assert_eq!(body.matches("web1 is hot").count(), 1, "{body}");
    assert!(
        body.contains("pending ") && body.contains(" · firing ") && body.contains(" · resolved "),
        "{body}"
    );
    assert!(
        body.contains("<details class=\"silence-form\"><summary>New silence</summary>"),
        "{body}"
    );
}

// the one card that matters — headline + three stats.
#[tokio::test]
async fn summary_card_has_headline_and_three_stats() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        body.contains("class=\"headline good\">healthy<"),
        "headline: {body}"
    );
    // a host or service card is headline plus
    // one sentence; the charts carry the numbers.
    assert!(
        !body.contains("<div class=\"stat\">"),
        "no stats row: {body}"
    );
    assert!(
        !body.contains("discovered from metrics labels"),
        "filler text is gone"
    );
}

#[tokio::test]
async fn home_during_backend_outage_shows_the_banner() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Down);
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Metrics backend unreachable"), "{body}");
}

// a scheduled service's card is its runs.
#[tokio::test]
async fn scheduled_card_shows_runs_stages_and_freshness() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web", "service", None, "", now).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    let web = snap
        .entities
        .iter_mut()
        .find(|e| e.entity.name == "web")
        .unwrap();
    web.schedule = Some(cache::ScheduleView {
        last_run_at: Some(now - 3600),
        duration_s: Some(4800.0),
        budget_s: Some(5400.0),
        next_run_at: Some(now + 7200),
        armed: Some(true),
        stages: vec![
            ("ingest".into(), "partial".into()),
            ("recommend".into(), "ok".into()),
        ],
        sources: vec![("edgar".into(), 50 * 3600), ("fred".into(), 3600)],
        fresh_within_s: 36 * 3600,
    });
    h.cache.publish(snap);
    let (status, body) = get(&h, "/entity/web").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Scheduled runs"), "{body}");
    assert!(
        body.contains("with ingest partial"),
        "headline names the partial stage: {body}"
    );
    assert!(
        body.contains("80 min / 90"),
        "duration against budget: {body}"
    );
    assert!(body.contains("1 / 2"), "sources fresh: {body}");
    assert!(
        body.contains(r#"class="stc partial""#) && body.contains(r#"class="stc ok""#),
        "stage strip: {body}"
    );
    assert!(
        body.contains(r#"<div class="frow stale"><span>edgar</span>"#),
        "stale source listed first: {body}"
    );
}

// an unlabelled deploy reads "deployed at HH:MM", not "deployed deploy".
#[tokio::test]
async fn unlabelled_deploy_pill_has_no_placeholder_word() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web", "service", None, "", now).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    for e in snap.entities.iter_mut() {
        for p in e.panels.iter_mut() {
            let t = p.series.points.last().map_or(now as f64, |x| x.ts) - 60.0;
            p.series.deploys = vec![(t, "deploy".into())];
        }
    }
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(body.contains("deploy-pill\">deployed at "), "{body}");
    assert!(!body.contains("deployed deploy"), "{body}");
}

// the window SLO reads as one line on the card, in days.
#[tokio::test]
async fn slo_line_on_the_card_counts_days_and_budget() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    let web = snap
        .entities
        .iter_mut()
        .find(|e| e.entity.name == "web")
        .unwrap();
    web.slos = vec![cache::SloView {
        id: "n".into(),
        objective: "nightly run ok before 07:00".into(),
        counted: 5,
        good: 4,
        bad: 1,
        allowed_bad: 1,
        window_days: 30,
        since: Some("24 Sep".into()),
        bad_days: vec!["2026-09-29".into()],
        note: Some("partial: judged by the service".into()),
    }];
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    // the note moves into the line's title; the line keeps count and budget.
    assert!(
        body.contains(r#"<div class="slo warn" title="partial: judged by the service">"#),
        "{body}"
    );
    assert!(
        body.contains(">4 of 5 days on time since 24 Sep · 0 bad days left of 1</span>"),
        "note: {body}"
    );
}

// --- HTML snapshots per catalog version -------------------
// One host page and one service page, rendered from a fixed snapshot built
// from the catalog in force, compared with tests/snapshots/*.html. A catalog
// or template change shows up as a diff in review. Regenerate deliberately:
//   UPDATE_SNAPSHOTS=1 cargo test --test web_test snapshot

fn snapshot_fixture(cache: &cache::Cache) {
    let t0 = 1_790_000_000.0;
    let cat = catalog::Catalog::default();
    let mk = |kind: catalog::EntityKind, base: f64| -> Vec<cache::Panel> {
        cat.panels_for(kind)
            .iter()
            .map(|p| cache::Panel {
                left_out: false,
                id: p.id.into(),
                title: p.title.into(),
                unit: p.unit.into(),
                current: Some(base + 2.0),
                tone: catalog::tone_for(p, Some(base + 2.0)),
                series: cache::PanelSeries {
                    points: (0..72)
                        .map(|i| prom_sample(t0 + i as f64 * 300.0, base + (i % 5) as f64))
                        .collect(),
                    threshold: p.threshold,
                    threshold_label: p.threshold_label.map(Into::into),
                    deploys: vec![(t0 + 60.0 * 300.0, "v1.2.3".into())],
                    ghost: vec![],
                    lines: vec![],
                },
            })
            .collect()
    };
    let ent = |name: &str, kind: &str, host: Option<&str>| db::Entity {
        name: name.into(),
        kind: kind.into(),
        host: host.map(Into::into),
        desc: "".into(),
        first_seen: 0,
        last_seen: chrono::Utc::now().timestamp(),
        status: "ok".into(),
    };
    let mut snap = cache::Snapshot::default();
    snap.generated_at = chrono::Utc::now().timestamp();
    snap.entities = vec![
        cache::EntitySnapshot {
            entity: ent("web1", "host", None),
            panels: mk(catalog::EntityKind::Host, 40.0),
            track: vec![],
            stale: false,
            produced_at: None,
            schedule: None,
            slos: vec![],
            ratio_slos: vec![],
            units: None,
            jobs: vec![],
        },
        cache::EntitySnapshot {
            entity: ent("web", "service", Some("web1")),
            panels: mk(catalog::EntityKind::Service, 0.5),
            track: vec![],
            stale: false,
            produced_at: None,
            schedule: None,
            slos: vec![],
            ratio_slos: vec![],
            units: None,
            jobs: vec![],
        },
    ];
    snap.backends = vec![cache::BackendHealth {
        name: "metrics".into(),
        url: "http://127.0.0.1:9090".into(),
        status: cache::BackendStatus::Ok,
        sample_age_secs: Some(3),
        last_check: snap.generated_at,
        error: None,
    }];
    cache.publish(snap);
}

/// Strip what changes run to run: unix times, relative ages, clock times.
fn normalise(html: &str) -> String {
    let unix = regex::Regex::new(r"\b1[0-9]{9}(\.[0-9]+)?\b").unwrap();
    let ago = regex::Regex::new(r"\b[0-9]+[smhd] ago\b").unwrap();
    let clock =
        regex::Regex::new(r"\b(Mon |Tue |Wed |Thu |Fri |Sat |Sun )?[0-2][0-9]:[0-5][0-9]\b")
            .unwrap();
    let s = unix.replace_all(html, "T");
    let s = ago.replace_all(&s, "N ago");
    let s = clock.replace_all(&s, "hh:mm");
    // the asset hash changes with every CSS/JS edit.
    let v = regex::Regex::new(r"\?v=[0-9a-f]{12}").unwrap();
    let s = v.replace_all(&s, "?v=V");
    // the footer names the build (unknown outside a release build).
    let build = regex::Regex::new(r#"<footer class="foot">Curlew [^<]* · schema "#).unwrap();
    build
        .replace_all(&s, r#"<footer class="foot">Curlew BUILD · schema "#)
        .to_string()
}

async fn check_snapshot(h: &Harness, uri: &str, file: &str) {
    let (status, body) = get(h, uri).await;
    assert_eq!(status, StatusCode::OK);
    let got = normalise(&body);
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(file);
    if std::env::var("UPDATE_SNAPSHOTS").is_ok() {
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("missing {} — run with UPDATE_SNAPSHOTS=1", path.display()));
    if got != want {
        let line = got
            .lines()
            .zip(want.lines())
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        panic!(
            "{file} differs from the snapshot at line {} — if the change is deliberate, UPDATE_SNAPSHOTS=1\n got: {}\nwant: {}",
            line + 1,
            got.lines().nth(line).unwrap_or(""),
            want.lines().nth(line).unwrap_or("")
        );
    }
}

#[tokio::test]
async fn snapshot_host_and_service_pages() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web1", "host", None, "", now).unwrap();
    h.db.upsert_entity("web", "service", Some("web1"), "", now)
        .unwrap();
    snapshot_fixture(&h.cache);
    check_snapshot(&h, "/entity/web1", "host-page.html").await;
    check_snapshot(&h, "/entity/web", "service-page.html").await;
}

// every clock a page shows names its zone; only the charts' axis
// ticks and the search box's example stay bare.
#[tokio::test]
async fn pages_show_no_bare_clock() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web1", "host", None, "", now).unwrap();
    h.db.upsert_entity("web", "service", Some("web1"), "", now)
        .unwrap();
    for (m, st) in [(0, "pending"), (2, "firing"), (4, "resolved")] {
        h.db.insert_alert_event(
            now - 3600 + m * 60,
            "r1",
            "web1",
            st,
            "web1 is hot",
            "",
            None,
            None,
        )
        .unwrap();
    }
    snapshot_fixture(&h.cache);
    let exempt = regex::Regex::new(r#"<text class="ax"[^>]*>[^<]*</text>|Find: [^"]*"#).unwrap();
    let clock = regex::Regex::new(r"\b[0-2][0-9]:[0-5][0-9]\b( [A-Z]{3}\b)?").unwrap();
    for uri in ["/", "/alerts", "/entity/web1", "/entity/web"] {
        let (_, body) = get(&h, uri).await;
        let body = exempt.replace_all(&body, "");
        let clocks: Vec<_> = clock.captures_iter(&body).collect();
        assert!(!clocks.is_empty(), "{uri} shows no clock at all");
        let bare: Vec<_> = clocks
            .iter()
            .filter(|c| c.get(1).is_none())
            .map(|c| &c[0])
            .collect();
        assert!(bare.is_empty(), "{uri}: bare clocks {bare:?}");
    }
}

// the UI pins by suggestion key or metric name; the server
// shapes the query, so PromQL from the client is refused.
#[tokio::test]
async fn pin_api_accepts_names_not_promql() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let (status, _) = post_form(&h, "/api/pins", "entity=web1&metric=up%7Bjob%3D%22x%22%7D").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "raw PromQL is not a metric name"
    );
    let (status, _) = post_form(&h, "/api/pins", "entity=web1&suggest=nope").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post_form(&h, "/api/pins", "entity=web1&suggest=load1&scope=entity").await;
    assert_eq!(status, StatusCode::OK);
    let pins = h.db.pins().unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(
        (pins[0].entity.as_str(), pins[0].title.as_str()),
        ("web1", "load (1 min)")
    );
    assert!(pins[0].expr.contains("node_load1{{host_match}}"));
    let (status, _) = post_form(&h, &format!("/api/pins/{}/remove", pins[0].id), "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(h.db.pins().unwrap().is_empty());
    let (status, _) = post_form(&h, "/api/pins/1/explode", "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = get(&h, "/catalog").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("cpu temperature"), "{body}");
}

// a rule the pass could not query is a sentence on /alerts, not
// only a log line.
#[tokio::test]
async fn alerts_page_lists_skipped_rules_as_sentences() {
    let h = harness();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    snap.rules_skipped = vec![cache::SkippedRule {
        rule_id: "disk_low".into(),
        entity: "build1".into(),
        summary: "disk_low on build1 was not checked: the query budget (64 per pass) ran out"
            .into(),
    }];
    h.cache.publish(snap);
    let (status, body) = get(&h, "/alerts").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Not checked this pass"), "{body}");
    assert!(
        body.contains("was not checked: the query budget (64 per pass) ran out"),
        "{body}"
    );
    // …and the section is gone again when nothing was skipped
    let mut snap = (*h.cache.get()).clone();
    snap.rules_skipped.clear();
    h.cache.publish(snap);
    let (status, body) = get(&h, "/alerts").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("Not checked this pass"), "{body}");
}

// the pin cost check compares against the pass's demand, not the
// capped pass_queries — while panels are being skipped a pin must refuse.
#[tokio::test]
async fn pin_refused_when_demand_not_capped_queries_exceeds_cap() {
    let h = harness();
    h.db.upsert_entity("web1", "host", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    snap.pass_queries = 60; // the cap is 64, so the old check would accept
    snap.pass_demand = 66; // …but skipped panels put demand over the cap
    h.cache.publish(snap);
    let req = Request::builder()
        .method("POST")
        .uri("/api/pins")
        .header("host", "localhost")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("entity=web1&suggest=load1&scope=entity"))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::CONFLICT,
        "demand 66 + 1 > cap 64"
    );
    let body = String::from_utf8_lossy(
        &axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .into_owned();
    assert!(body.contains("over the query budget"), "{body}");
    assert!(
        h.db.pins().unwrap().is_empty(),
        "a refused pin is not persisted"
    );
}

// an entity stale for longer than
// [discovery] stale_visible_days (default 7) leaves the main list — home
// rail and header fleet counts — but stays reachable by URL, on /alerts,
// and in /api/snapshot. The filter is in the listing layer only.
fn stale_ent(
    name: &str,
    kind: &str,
    last_seen: i64,
    panels: Vec<cache::Panel>,
) -> cache::EntitySnapshot {
    cache::EntitySnapshot {
        entity: db::Entity {
            name: name.into(),
            kind: kind.into(),
            host: None,
            desc: "".into(),
            first_seen: last_seen - 86_400,
            last_seen,
            status: "stale".into(),
        },
        panels,
        track: vec![],
        stale: true,
        produced_at: None,
        schedule: None,
        slos: vec![],
        ratio_slos: vec![],
        units: None,
        jobs: vec![],
    }
}

#[tokio::test]
async fn stale_entity_past_visible_days_leaves_the_main_list_only() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    // Fresh entities keep the fleet alive.
    h.db.upsert_entity("web1", "host", None, "", now).unwrap();
    h.db.upsert_entity("web", "service", None, "", now).unwrap();
    // 8 days unseen > stale_visible_days (7): must leave the list.
    h.db.upsert_entity("oldbox", "host", None, "", now - 8 * 86_400)
        .unwrap();
    h.db.set_entity_status("oldbox", "stale").unwrap();
    // 6 days unseen < 7: still listed, flagged stale.
    h.db.upsert_entity("midbox", "host", None, "", now - 6 * 86_400)
        .unwrap();
    h.db.set_entity_status("midbox", "stale").unwrap();
    // 10 days unseen, no alert state: findable only via /alerts.
    h.db.upsert_entity("ghost", "host", None, "", now - 10 * 86_400)
        .unwrap();
    h.db.set_entity_status("ghost", "stale").unwrap();
    // Its alert is held open, not resolved.
    h.db.set_alert_state(
        "r.hot",
        "oldbox",
        "firing",
        now - 9 * 86_400,
        120,
        None,
        None,
        "running hot",
        "oldbox is running hot (57.0 \u{b0}C)",
        Some(57.0),
    )
    .unwrap();

    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    snap.entities.push(stale_ent("web1", "host", now, vec![]));
    snap.entities
        .push(stale_ent("oldbox", "host", now - 8 * 86_400, vec![]));
    snap.entities
        .push(stale_ent("midbox", "host", now - 6 * 86_400, vec![]));
    h.cache.publish(snap);

    // GET / — oldbox is gone from the rail and the header counts;
    // midbox is still there, shown stale ("no data" in its row).
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains("/entity/oldbox"),
        "8-day-stale entity must leave the main list: {body}"
    );
    assert!(
        body.contains(r#"href="/entity/midbox""#),
        "6-day-stale entity stays listed: {body}"
    );
    let i = body.find(r#"href="/entity/midbox""#).unwrap();
    assert!(
        body[i..].split("</a>").next().unwrap().contains("no data"),
        "midbox row not shown stale: {body}"
    );
    assert!(
        body.contains("1 service · 2 hosts"),
        "header counts must exclude oldbox: {body}"
    );
    assert!(
        !body.contains("1 service · 3 hosts"),
        "oldbox counted in the header: {body}"
    );

    // /entity/oldbox — still reachable by URL.
    let (status, body) = get(&h, "/entity/oldbox").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("oldbox"), "{body}");

    // /alerts — still lists its alert state.
    let (status, body) = get(&h, "/alerts").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("oldbox"), "/alerts must keep oldbox: {body}");
    assert!(body.contains("running hot"), "{body}");

    // /alerts — hidden entities stay findable: ghost (no alerts) is under
    // "Hidden from the list"; midbox (still in the main list) is not.
    let idx = body
        .find("Hidden from the list")
        .expect("hidden section missing");
    let section = body[idx..]
        .split("<h2 class=\"list-h\">Silences")
        .next()
        .unwrap();
    assert!(
        section.contains(r#"href="/entity/ghost""#),
        "ghost must be under 'Hidden from the list': {section}"
    );
    assert!(
        !section.contains("midbox"),
        "midbox is still listed, not hidden: {section}"
    );

    // /api/snapshot — oldbox is still in the entities; nothing downstream
    // loses data.
    let (status, body) = get(&h, "/api/snapshot").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("\"oldbox\""),
        "snapshot must keep oldbox: {body}"
    );

    // And ghost, like oldbox, is absent from GET /.
    let (status, body) = get(&h, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains("/entity/ghost"),
        "ghost must leave the main list: {body}"
    );
}

// the "Hidden from the list" section on /alerts renders only
// when there is something to hide.
#[tokio::test]
async fn alerts_page_hidden_section_absent_without_long_stale_entities() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web1", "host", None, "", now).unwrap();
    h.db.upsert_entity("web", "service", None, "", now).unwrap();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (status, body) = get(&h, "/alerts").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("Hidden from the list"), "{body}");
}

// the chosen 02 badge is the favicon and sits at the top left
// of the header, before the name — one fixed colouring on both themes.
#[tokio::test]
async fn header_carries_the_badge_before_the_name_and_serves_the_favicon() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (status, body) = get(&h, "/alerts").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<link rel="icon" href="/assets/favicon.svg" type="image/svg+xml">"#),
        "{body}"
    );
    let brand = body
        .split(r#"<a class="brand" href="/">"#)
        .nth(1)
        .expect("brand link");
    assert!(
        brand.starts_with(r#"<svg class="mark""#),
        "badge first: {brand}"
    );
    let mark_end = brand.find("</svg>").expect("mark closes") + "</svg>".len();
    assert!(
        brand[mark_end..].starts_with(r#"<span class="word">Curlew</span></a>"#),
        "the name follows the badge: {brand}"
    );
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/favicon.svg")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "image/svg+xml");
}

// Without a kit the page links the built-in look and /theme/ is a 404; with one, the page links the kit's files
// at its version, and the kit's fonts and birds are served by file name, any other name a 404.
#[tokio::test]
async fn theme_kit_replaces_the_built_in_look_when_set() {
    use sha2::Digest;
    let h = harness();
    publish_empty_fleet(&h.cache);
    let (_, body) = get(&h, "/").await;
    assert!(
        body.contains("/assets/plain.css?v=") && body.contains("/assets/shell.js?v="),
        "{body}"
    );
    assert!(!body.contains("/theme/"), "{body}");
    for uri in [
        "/theme/kit.css",
        "/theme/kit-theme.js",
        "/theme/kit.js",
        "/theme/fonts/face-latin.woff2",
        "/theme/birds/curlew.svg",
    ] {
        assert_eq!(get(&h, uri).await.0, StatusCode::NOT_FOUND, "{uri}");
    }

    let h = harness_kit(config::Config::default());
    publish_empty_fleet(&h.cache);
    let (_, body) = get(&h, "/").await;
    let v = body
        .split("/theme/kit.css?v=")
        .nth(1)
        .expect("kit.css link")
        .split('"')
        .next()
        .unwrap()
        .to_string();
    assert_eq!(v.len(), 16, "{v}");
    assert!(
        body.contains(&format!(
            r#"<script src="/theme/kit-theme.js?v={v}"></script>"#
        )) && body.contains(&format!(
            r#"<script src="/theme/kit.js?v={v}" defer></script>"#
        )),
        "{body}"
    );
    assert!(
        !body.contains("/assets/plain.css") && !body.contains("/assets/shell.js"),
        "{body}"
    );
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::get(format!("/theme/kit.css?v={v}"))
                .header("host", "localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/css; charset=utf-8");
    assert_eq!(
        resp.headers()["cache-control"],
        "public, max-age=31536000, immutable"
    );
    // a page rendered before a kit switch asks for the old version: served the new kit, not cached.
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::get("/theme/kit.css?v=0000000000000000")
                .header("host", "localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.headers()["cache-control"], "no-cache");
    assert_eq!(
        get(&h, "/theme/kit.js").await,
        (StatusCode::OK, "/* kit */\n".to_string())
    );
    assert_eq!(
        get(&h, "/theme/fonts/face-latin.woff2").await,
        (StatusCode::OK, "wOF2".to_string())
    );
    // fonts and birds have no version in their URL: revalidated by their sha256, never kept for a day.
    let etag = format!("\"{}\"", &hex::encode(sha2::Sha256::digest(b"wOF2"))[..16]);
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::get("/theme/fonts/face-latin.woff2")
                .header("host", "localhost")
                .header("if-none-match", &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(resp.headers()["etag"], etag.as_str());
    assert_eq!(resp.headers()["cache-control"], "no-cache");
    for inm in [
        format!("\"other\", W/{etag}"),
        "*".to_string(),
        "\"other\"".to_string(),
    ] {
        let resp = h
            .app
            .clone()
            .oneshot(
                Request::get("/theme/fonts/face-latin.woff2")
                    .header("host", "localhost")
                    .header("if-none-match", &inm)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let want = if inm == "\"other\"" {
            StatusCode::OK
        } else {
            StatusCode::NOT_MODIFIED
        };
        assert_eq!(resp.status(), want, "{inm}");
        assert_eq!(resp.headers()["cache-control"], "no-cache", "{inm}");
    }
    assert_eq!(
        get(&h, "/theme/birds/curlew.svg").await,
        (StatusCode::OK, "<svg/>".to_string())
    );
    for uri in [
        "/theme/birds/nobird.svg",
        "/theme/fonts/OFL-face.txt",
        "/theme/other.js",
    ] {
        assert_eq!(get(&h, uri).await.0, StatusCode::NOT_FOUND, "{uri}");
    }
}

// A kit missing kit.css, kit-theme.js or kit.js refuses the start, naming the file; fonts and birds are optional.
#[test]
fn theme_kit_refuses_one_missing_a_file() {
    let dir = tmp::TmpDir::new("kit-refuse");
    let kit = dir.join("kit");
    write_kit(&kit);
    let names = config::ThemeNames::default();
    let k = theme::Kit::load(&kit, &names, false).unwrap();
    assert_eq!(k.files.len(), 5, "{:?}", k.files.keys()); // the font's licence isn't a .woff2
    std::fs::remove_dir_all(kit.join("birds")).unwrap();
    let v = theme::Kit::load(&kit, &names, false).unwrap().version;
    assert!(v != k.version && v.len() == 16, "{v}");
    for name in ["kit.css", "kit-theme.js", "kit.js"] {
        std::fs::rename(kit.join(name), kit.join("x")).unwrap();
        let e = theme::Kit::load(&kit, &names, false)
            .err()
            .expect("refused")
            .to_string();
        assert!(
            e.contains("[ui] theme_dir") && e.contains(&format!("{name}: ")),
            "{e}"
        );
        std::fs::rename(kit.join("x"), kit.join(name)).unwrap();
    }
}

/// A kit folder as a kit deploy writes it: the kit's own names and a SHA256SUMS from sha256sum.
fn write_summed_kit(dir: &std::path::Path, css: &str) {
    use sha2::Digest;
    let files: [(&str, &[u8]); 4] = [
        ("site.css", css.as_bytes()),
        ("early.js", b"/* before paint */\n"),
        ("shell.js", b"/* shell */\n"),
        ("birds/new.svg", b"<svg/>"),
    ];
    let mut sums = String::new();
    for (name, bytes) in files {
        let p = dir.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, bytes).unwrap();
        sums += &format!("{}  {name}\n", hex::encode(sha2::Sha256::digest(bytes)));
    }
    std::fs::write(dir.join("SHA256SUMS"), sums).unwrap();
}

fn own_names() -> config::ThemeNames {
    config::ThemeNames {
        css: "site.css".into(),
        before_paint: "early.js".into(),
        js: "shell.js".into(),
    }
}

// With a SHA256SUMS, the kit is exactly the files it lists, each checked: one wrong sum, missing file, path
// outside the folder or unlisted entry file refuses the whole kit, naming why.
#[test]
fn theme_kit_takes_the_files_its_sums_list_whole_or_not_at_all() {
    use sha2::Digest;
    let dir = tmp::TmpDir::new("kit-sums");
    let kit = dir.join("kit");
    write_summed_kit(&kit, "/* a */\n");
    let names = own_names();
    let k = theme::Kit::load(&kit, &names, false).unwrap();
    assert_eq!(k.css(), b"/* a */\n");
    assert!(
        k.files.contains_key("birds/new.svg"),
        "{:?}",
        k.files.keys()
    );
    std::fs::write(kit.join("stray.js"), "unlisted").unwrap();
    assert!(!theme::Kit::load(&kit, &names, false)
        .unwrap()
        .files
        .contains_key("stray.js"));
    let sums = std::fs::read_to_string(kit.join("SHA256SUMS")).unwrap();
    let refused = |text: String, want: &str| {
        std::fs::write(kit.join("SHA256SUMS"), text).unwrap();
        let e = theme::Kit::load(&kit, &names, false)
            .err()
            .expect("refused")
            .to_string();
        assert!(e.contains(want), "{want}: {e}");
    };
    refused(sums.replace("site.css", "other.css"), "other.css: ");
    for odd in [
        "./site.css",
        "birds/.new.svg",
        "-x.css",
        "a b.css",
        "birds//new.svg",
    ] {
        refused(
            sums.replace("  site.css", &format!("  {odd}")),
            "not a sum and a path inside",
        );
    }
    let huge = vec![0u8; (1 << 20) + 1];
    std::fs::write(kit.join("big.bin"), &huge).unwrap();
    let big = format!("{}  big.bin\n", hex::encode(sha2::Sha256::digest(&huge)));
    refused(sums.clone() + &big, "big.bin: 1048577 bytes, over 1048576");
    let bad = format!("{}  ../site.css\n", hex::encode(sha2::Sha256::digest(b"x")));
    refused(sums.clone() + &bad, "not a sum and a path inside");
    let shell = sums
        .lines()
        .find(|l| l.ends_with("shell.js"))
        .unwrap()
        .to_string()
        + "\n";
    refused(sums.replace(&shell, ""), "shell.js: not in SHA256SUMS");
    std::fs::write(kit.join("SHA256SUMS"), &sums).unwrap();
    std::fs::write(kit.join("birds/new.svg"), "<svg changed/>").unwrap();
    let e = theme::Kit::load(&kit, &names, false)
        .err()
        .expect("refused")
        .to_string();
    assert!(e.contains("birds/new.svg: does not match"), "{e}");
}

// theme_dir as a link a deploy switches: the next request reads the new target whole, with no restart; a bad or
// missing target keeps the kit already served; at start, a bad one falls back to theme_fallback when set.
#[test]
fn theme_kit_follows_a_switched_link_and_keeps_the_last_good_kit() {
    let dir = tmp::TmpDir::new("kit-link");
    let link = dir.join("current");
    let switch = |to: &str| {
        let tmp = dir.join("next");
        std::os::unix::fs::symlink(dir.join(to), &tmp).unwrap();
        std::fs::rename(&tmp, &link).unwrap();
    };
    write_summed_kit(&dir.join("a"), "/* a */\n");
    write_summed_kit(&dir.join("b"), "/* b */\n");
    write_summed_kit(&dir.join("bad"), "/* bad */\n");
    std::fs::write(dir.join("bad/site.css"), "tampered").unwrap();
    switch("a");
    let src = theme::KitSource::start(&link, &own_names(), None).unwrap();
    assert_eq!(src.kit().css(), b"/* a */\n");
    switch("b");
    assert_eq!(src.kit().css(), b"/* b */\n");
    switch("bad");
    assert_eq!(src.kit().css(), b"/* b */\n");
    std::fs::remove_file(&link).unwrap();
    assert_eq!(src.kit().css(), b"/* b */\n");
    switch("a");
    assert_eq!(src.kit().css(), b"/* a */\n");
    // a target behind a link must list its files: one without a SHA256SUMS isn't taken unchecked.
    write_summed_kit(&dir.join("nosums"), "/* nosums */\n");
    std::fs::remove_file(dir.join("nosums/SHA256SUMS")).unwrap();
    switch("nosums");
    assert_eq!(src.kit().css(), b"/* a */\n");
    let e = theme::KitSource::start(&link, &own_names(), None)
        .err()
        .expect("refused")
        .to_string();
    assert!(e.contains("SHA256SUMS: none"), "{e}");

    switch("bad");
    let e = theme::KitSource::start(&link, &own_names(), None)
        .err()
        .expect("refused")
        .to_string();
    assert!(e.contains("site.css: does not match"), "{e}");
    // a set fallback is read at every start, so a wrong path is found at once.
    let e = theme::KitSource::start(&link, &own_names(), Some(&dir.join("nopin")))
        .err()
        .expect("refused");
    assert!(e.to_string().contains("[ui] theme_fallback"), "{e}");
    write_kit(&dir.join("pinned"));
    let src = theme::KitSource::start(&link, &own_names(), Some(&dir.join("pinned"))).unwrap();
    assert_eq!(src.kit().css(), b"/* kit */ :root { --ink: #111; }\n");
    assert_eq!(src.kit().css(), b"/* kit */ :root { --ink: #111; }\n"); // not retried within the minute
    switch("b");
    assert_eq!(src.kit().css(), b"/* b */\n");
}

// the breadcrumb is kind / name, and a service on a
// host adds "on <host>" linking back to the host.
#[tokio::test]
async fn entity_breadcrumbs_show_kind_name_and_host() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    h.db.upsert_entity("web1", "host", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    let (status, body) = get(&h, "/entity/web").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<nav class="crumbs" aria-label="Breadcrumbs"><ol><li><a href="/">fleet</a></li><li>service</li><li aria-current="page">web</li><li>on <a href="/entity/web1">web1</a></li></ol></nav>"#),
        "{body}"
    );
    let (status, body) = get(&h, "/entity/web1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<nav class="crumbs" aria-label="Breadcrumbs"><ol><li><a href="/">fleet</a></li><li>host</li><li aria-current="page">web1</li></ol></nav>"#),
        "{body}"
    );
    assert!(
        !body.contains("/ on <a"),
        "host page has no 'on' crumb: {body}"
    );
}

/// test helper: entities in the latest snapshot, no panels.
fn pub_entities(cache: &cache::Cache, ents: &[(&str, &str, Option<&str>)]) {
    let mut snap = cache::Snapshot::default();
    snap.generated_at = chrono::Utc::now().timestamp();
    snap.entities = ents
        .iter()
        .map(|(name, kind, host)| cache::EntitySnapshot {
            entity: db::Entity {
                name: (*name).into(),
                kind: (*kind).into(),
                host: host.map(|h| h.into()),
                desc: "".into(),
                first_seen: 0,
                last_seen: snap.generated_at,
                status: "ok".into(),
            },
            panels: vec![],
            track: vec![],
            stale: false,
            produced_at: None,
            schedule: None,
            slos: vec![],
            ratio_slos: vec![],
            units: None,
            jobs: vec![],
        })
        .collect();
    cache.publish(snap);
}

// a service with series on a second host is listed on that host's
// page too; one whose series there stopped well before its newest sighting
// (it moved) is not.
#[tokio::test]
async fn host_page_lists_a_service_that_also_runs_there() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    for (name, kind, host) in [
        ("web1", "host", None),
        ("wiki", "service", Some("build1")),
        ("moved", "service", Some("build1")),
    ] {
        h.db.upsert_entity(name, kind, host, "", now).unwrap();
    }
    h.db.touch_service_host("wiki", "web1", now).unwrap();
    h.db.touch_service_host("moved", "web1", now - 30 * 86_400)
        .unwrap();
    pub_entities(&h.cache, &[("web1", "host", None)]);

    let (status, body) = get(&h, "/entity/web1").await;
    assert_eq!(status, StatusCode::OK);
    let section = body
        .split("<section data-pane=\"services\" id=\"pane-services\" role=\"tabpanel\" aria-labelledby=\"tab-services\" hidden>")
        .nth(1)
        .and_then(|s| s.split("</section>").next())
        .expect("Services section");
    assert!(section.contains(r#"href="/entity/wiki""#), "{section}");
    assert!(!section.contains(r#"href="/entity/moved""#), "{section}");
}

// a units-only service's row says `units`, not `service`.
#[tokio::test]
async fn a_units_only_service_row_says_units() {
    let h = harness_cfg(config::Config {
        services: vec![config::ServiceConfig {
            host: Some("web1".into()),
            ..serde_json::from_value(
                serde_json::json!({"name": "pi-hole", "units": {"match": ["pihole-FTL.service"]}}),
            )
            .unwrap()
        }],
        ..Default::default()
    });
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web1", "host", None, "", now).unwrap();
    h.db.upsert_entity("pi-hole", "service", Some("web1"), "", now)
        .unwrap();
    h.db.upsert_entity("scorer", "service", Some("web1"), "", now)
        .unwrap();
    pub_entities(&h.cache, &[("web1", "host", None)]);

    let (_, body) = get(&h, "/entity/web1").await;
    let section = body
        .split("<section data-pane=\"services\" id=\"pane-services\" role=\"tabpanel\" aria-labelledby=\"tab-services\" hidden>")
        .nth(1)
        .and_then(|s| s.split("</section>").next())
        .unwrap();
    assert!(
        section.contains(r#"pi-hole <span class="kind">units</span>"#),
        "{section}"
    );
    assert!(
        section.contains(r#"scorer <span class="kind">service</span>"#),
        "{section}"
    );
}

// a host page lists the services on that host as a
// plain section (same row markup as the rail); a host with none says so in
// one sentence; a service page has no section.
#[tokio::test]
async fn host_page_lists_its_services() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    for (name, kind, host) in [
        ("web1", "host", None),
        ("box3", "host", None),
        ("scorer", "service", Some("web1")),
        ("web", "service", Some("web1")),
        ("other", "service", Some("box2")),
    ] {
        h.db.upsert_entity(name, kind, host, "", now).unwrap();
    }
    pub_entities(
        &h.cache,
        &[("web1", "host", None), ("scorer", "service", Some("web1"))],
    );

    let (status, body) = get(&h, "/entity/web1").await;
    assert_eq!(status, StatusCode::OK);
    // the services section moved into <section data-pane="services">;
    // the layer tab names it, so the h2 assertion follows the move.
    let section = body
        .split("<section data-pane=\"services\" id=\"pane-services\" role=\"tabpanel\" aria-labelledby=\"tab-services\" hidden>")
        .nth(1)
        .and_then(|s| s.split(r#"<div class="sheet" id="picker""#).next())
        .expect("Services section after the pane opening tag");
    assert!(section.contains(r#"href="/entity/scorer""#), "{section}");
    assert!(section.contains(r#"href="/entity/web""#), "{section}");
    assert!(
        !section.contains(r#"href="/entity/other""#),
        "other is on box2, not web1: {section}"
    );

    // a host with no services says so in one sentence
    let (status, body) = get(&h, "/entity/box3").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<div class="empty">No services run here.</div>"#),
        "{body}"
    );

    // a service page has no Services stage section (the rail's own
    // Services section is a different thing, so only the pane is checked)
    let (status, body) = get(&h, "/entity/scorer").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains(r#"data-pane="services""#), "{body}");
}

// CSS/JS URLs carry a content hash so a deploy is seen at once, and
// the header mark is sized by its attributes even before app.css loads.
#[tokio::test]
async fn asset_urls_carry_a_content_hash_and_the_mark_is_sized() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/alerts").await;
    let v = web::asset_version();
    assert_eq!(v.len(), 12, "{v}");
    for a in [
        "/assets/plain.css",
        "/assets/app.css",
        "/assets/app.js",
        "/assets/theme.js",
        "/assets/shell.js",
    ] {
        assert!(
            body.contains(&format!("{a}?v={v}")),
            "{a} not versioned: {body}"
        );
    }
    // The CSP is script-src 'self': every executable script is a file.
    assert!(
        body.match_indices("<script")
            .all(|(i, _)| body[i..].starts_with("<script src=")
                || body[i..].starts_with(r#"<script type="application/json""#)),
        "inline script: {body}"
    );
    let (status, js) = get(&h, &format!("/assets/theme.js?v={v}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(js.contains("curlew-theme"), "{js}");
    assert!(
        body.contains(r#"<svg class="mark" viewBox="0 0 64 64" width="28" height="28""#),
        "{body}"
    );
    let (status, css) = get(&h, &format!("/assets/app.css?v={v}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        css.contains(".brand .mark"),
        "the versioned URL serves the stylesheet"
    );
}

// a write from another site's page is refused before it can ride the
// sign-in cookie; same-origin and header-less clients still pass. Every response carries the edge's headers,
// and only the exact versioned asset URL is cached for a year.
#[tokio::test]
async fn cross_site_writes_are_refused_and_responses_carry_security_headers() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.set_alert_state(
        "r1",
        "e1",
        "firing",
        now - 60,
        120,
        None,
        None,
        "on fire",
        "d",
        Some(4.0),
    )
    .unwrap();
    let ack = |site: &'static str| {
        Request::builder()
            .method("POST")
            .uri("/alerts/r1/e1/ack")
            .header("host", "localhost")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("sec-fetch-site", site)
            .body(Body::empty())
            .unwrap()
    };
    for site in ["cross-site", "same-site"] {
        let resp = h.app.clone().oneshot(ack(site)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{site}");
    }
    assert_eq!(
        h.db.load_alert_states().unwrap()[0].state,
        "firing",
        "nothing changed"
    );
    let resp = h.app.clone().oneshot(ack("same-origin")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    let get_resp = |uri: String| {
        let app = h.app.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };
    let page = get_resp("/alerts".into()).await;
    let hd = page.headers();
    assert_eq!(hd["x-content-type-options"], "nosniff");
    assert_eq!(hd["x-frame-options"], "DENY");
    assert_eq!(hd["referrer-policy"], "strict-origin-when-cross-origin");
    assert!(hd["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("frame-ancestors 'none'"));
    let csp = hd["content-security-policy"].to_str().unwrap();
    for directive in [
        "default-src 'self'",
        "connect-src 'self'",
        "form-action 'self'",
    ] {
        assert!(
            csp.split(';').any(|item| item.trim() == directive),
            "{directive}"
        );
    }
    let v = web::asset_version();
    let cached =
        |r: &axum::response::Response| r.headers()["cache-control"].to_str().unwrap().to_owned();
    assert_eq!(
        cached(&get_resp(format!("/assets/app.js?v={v}")).await),
        "public, max-age=31536000, immutable"
    );
    assert_eq!(
        cached(&get_resp("/assets/app.js?v=000000000000".into()).await),
        "max-age=86400"
    );
    assert_eq!(
        cached(&get_resp("/assets/app.js".into()).await),
        "max-age=86400"
    );
}

// the read-only alert history window, oldest first, exactly the
// [from, to) range; compared against Grafana in the round-2 script.
#[tokio::test]
async fn alert_events_api_returns_the_window_in_order() {
    let h = harness();
    let t = chrono::Utc::now().timestamp();
    for (at, rule) in [
        (t - 3 * 3600, "r.3h"),
        (t - 2 * 3600, "r.2h"),
        (t - 10 * 60, "r.10m"),
    ] {
        h.db.insert_alert_event(
            at,
            rule,
            "web-1",
            "firing",
            "web-1 is running hot (57.0 °C)",
            "sustained",
            Some(57.0),
            None,
        )
        .unwrap();
    }
    let from = t - 150 * 60;
    let to = t;
    let (status, body) = get(&h, &format!("/api/alert-events?from={from}&to={to}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["from"], from);
    assert_eq!(v["to"], to);
    let evs = v["events"].as_array().unwrap();
    assert_eq!(
        evs.len(),
        2,
        "only the two events inside [from, to): {body}"
    );
    assert_eq!(evs[0]["at"], t - 2 * 3600);
    assert_eq!(evs[1]["at"], t - 10 * 60);
    assert_eq!(evs[0]["rule_id"], "r.2h");
    assert_eq!(evs[1]["rule_id"], "r.10m");
    assert_eq!(evs[0]["entity"], "web-1");
    assert_eq!(evs[0]["state"], "firing");
    assert_eq!(evs[0]["summary"], "web-1 is running hot (57.0 °C)");
    assert_eq!(evs[0]["value"], 57.0);
}

#[tokio::test]
async fn alert_events_api_rejects_a_bad_window() {
    let h = harness();
    let t = chrono::Utc::now().timestamp();
    let (status, body) = get(&h, &format!("/api/alert-events?from={t}&to={}", t - 60)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(!body.is_empty(), "the 400 carries a short plain message");
    let (status, body) = get(&h, &format!("/api/alert-events?from={t}&to={t}")).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "from == to is also rejected: {body}"
    );
    let (status, body) = get(&h, "/api/alert-events?from=noon").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a non-number is rejected: {body}"
    );
}

/* ---------------- entity logs ---------------- */

fn logs_harness(base: &str) -> Harness {
    let mut cfg = config::Config::default();
    cfg.backends.logs = Some(base.to_string());
    harness_cfg(cfg)
}

const LOGS_NDJSON: &str = concat!(
    "{\"_msg\":\"export slow elapsed_ms=4210\",\"_time\":\"2026-09-27T20:04:00.100Z\",\"host.name\":\"db1\",\"service.name\":\"scorer\",\"severity_text\":\"WARN\"}\n",
    "{\"_msg\":\"export slow elapsed_ms=9913\",\"_time\":\"2026-09-27T20:05:00.000Z\",\"host.name\":\"db1\",\"service.name\":\"scorer\",\"severity_text\":\"INFO\"}\n",
    "{\"_msg\":\"run finished\",\"_time\":\"2026-09-27T20:06:00.000Z\",\"host.name\":\"db1\",\"service.name\":\"scorer\",\"severity_text\":\"ERROR\"}\n",
);

/// The `query` and `limit` params of the i-th request the mock received.
async fn vl_request_params(vl: &wiremock::MockServer, i: usize) -> (String, Option<String>) {
    let reqs = vl.received_requests().await.unwrap();
    let qp: Vec<(String, String)> = reqs[i]
        .url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let query = qp
        .iter()
        .find(|(k, _)| k == "query")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let limit = qp
        .iter()
        .find(|(k, _)| k == "limit")
        .map(|(_, v)| v.clone());
    (query, limit)
}

#[tokio::test]
async fn entity_logs_api_returns_patterns_and_lines() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(200).set_body_string(LOGS_NDJSON))
        .mount(&vl)
        .await;
    let h = logs_harness(&vl.uri());
    h.db.upsert_entity(
        "scorer",
        "service",
        None,
        "",
        chrono::Utc::now().timestamp(),
    )
    .unwrap();

    let (status, body) = get(&h, "/api/entities/scorer/logs").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["configured"], true);
    assert_eq!(v["win"], 15);
    assert_eq!(
        v["to"].as_i64().unwrap() - v["from"].as_i64().unwrap(),
        15 * 60,
        "the window ends at the cursor"
    );
    assert_eq!(v["total"], 3);
    assert_eq!(v["truncated"], false);

    // The wiremock saw the right LogsQL: predicate for the service and a
    // closed-open _time range, capped at 2001 so `truncated` is honest.
    let (query, limit) = vl_request_params(&vl, 0).await;
    assert!(query.contains(r#"service.name:="scorer""#), "{query}");
    assert!(
        query.contains("_time:[") && query.contains(") | sort by (_time desc)"),
        "{query}"
    );
    assert_eq!(limit.as_deref(), Some("2001"));

    let pats = v["patterns"].as_array().unwrap();
    assert_eq!(pats.len(), 2, "{body}");
    // Worst level first (error > warn), then count desc.
    assert_eq!(pats[0]["template"], "run finished");
    assert_eq!(pats[0]["level"], "error");
    assert_eq!(pats[0]["n"], 1);
    assert_eq!(pats[1]["template"], "export slow elapsed_ms=#");
    assert_eq!(pats[1]["level"], "warn");
    assert_eq!(pats[1]["n"], 2);

    let lines = v["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["msg"], "run finished", "newest first");
    assert_eq!(lines[0]["level"], "error");
    assert_eq!(lines[2]["msg"], "export slow elapsed_ms=4210");
    assert!(lines[0]["t"].as_i64().unwrap() > 1_700_000_000_000);

    // A host queries host.name, not service.name.
    h.db.upsert_entity("db1", "host", None, "", chrono::Utc::now().timestamp())
        .unwrap();
    let (status, body) = get(&h, "/api/entities/db1/logs?win=60").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["win"], 60);
    assert_eq!(
        v["to"].as_i64().unwrap() - v["from"].as_i64().unwrap(),
        60 * 60
    );
    let (query, _) = vl_request_params(&vl, 1).await;
    assert!(query.contains(r#"host.name:="db1""#), "{query}");
    assert!(
        !query.contains("service.name:="),
        "host query must not use service.name: {query}"
    );
}

/// The exact LogsQL `query` param logs::fetch sends for [from, to).
fn vl_query(field: &str, value: &str, from_s: i64, to_s: i64) -> String {
    let ts = |ms: i64| {
        chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    format!(
        r#"{field}:="{value}" _time:[{}, {}) | sort by (_time desc)"#,
        ts(from_s * 1000),
        ts(to_s * 1000)
    )
}

#[tokio::test]
async fn entity_logs_api_flags_new_patterns_since_deploy() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    let at = chrono::Utc::now().timestamp();
    let deploy_at = at - 30 * 60; // the snapshot's deploy tick
    let main_q = vl_query("service.name", "scorer", at - 15 * 60, at);
    let before_q = vl_query("service.name", "scorer", deploy_at - 15 * 60, deploy_at);
    let day_q = vl_query("service.name", "scorer", at - 15 * 60 - 86_400, at - 86_400);
    let a = r#"{"_msg":"export slow elapsed_ms=4210","_time":"2026-09-27T20:04:00.100Z","severity_text":"WARN"}"#;
    let b = r#"{"_msg":"run finished","_time":"2026-09-27T20:06:00.100Z","severity_text":"ERROR"}"#;
    // Before-deploy window: only template A; main window: A and B; the
    // same window a day earlier: empty.
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .and(query_param("query", before_q))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("{a}\n")))
        .mount(&vl)
        .await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .and(query_param("query", day_q))
        .respond_with(ResponseTemplate::new(200).set_body_string(String::new()))
        .mount(&vl)
        .await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .and(query_param("query", main_q))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("{a}\n{b}\n")))
        .mount(&vl)
        .await;
    let h = logs_harness(&vl.uri());
    h.db.upsert_entity("scorer", "service", None, "", at)
        .unwrap();
    // Snapshot whose panel carries the deploy tick 30 min before `at`.
    publish_deploy_snapshot(&h.cache, at, deploy_at, "v1.2.3");

    let (status, body) = get(&h, &format!("/api/entities/scorer/logs?at={at}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["deploy"],
        serde_json::json!({ "at": deploy_at, "version": "v1.2.3" })
    );
    let pats = v["patterns"].as_array().unwrap();
    let flag = |t: &str| {
        pats.iter().find(|p| p["template"] == t).unwrap()["new_since_deploy"]
            .as_bool()
            .unwrap()
    };
    assert!(
        !flag("export slow elapsed_ms=#"),
        "A occurred before the deploy"
    );
    assert!(flag("run finished"), "B is new since the deploy");
    let reqs = vl.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        3,
        "main window, the before-deploy window and the same window a day earlier"
    );
}

#[tokio::test]
async fn entity_logs_api_template_seen_a_day_earlier_is_not_new() {
    // B (a nightly job's line) is absent before an evening deploy
    // but was logged in the same window yesterday: like with like, not new.
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    let at = chrono::Utc::now().timestamp();
    let deploy_at = at - 30 * 60;
    let main_q = vl_query("service.name", "scorer", at - 15 * 60, at);
    let before_q = vl_query("service.name", "scorer", deploy_at - 15 * 60, deploy_at);
    let day_q = vl_query("service.name", "scorer", at - 15 * 60 - 86_400, at - 86_400);
    let b = r#"{"_msg":"run finished","_time":"2026-09-27T20:06:00.100Z","severity_text":"ERROR"}"#;
    for (q, body) in [
        (main_q, format!("{b}\n")),
        (before_q, String::new()),
        (day_q, format!("{b}\n")),
    ] {
        Mock::given(method("GET"))
            .and(path("/select/logsql/query"))
            .and(query_param("query", q))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&vl)
            .await;
    }
    let h = logs_harness(&vl.uri());
    h.db.upsert_entity("scorer", "service", None, "", at)
        .unwrap();
    publish_deploy_snapshot(&h.cache, at, deploy_at, "v1.2.3");
    let (status, body) = get(&h, &format!("/api/entities/scorer/logs?at={at}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["patterns"][0]["template"], "run finished");
    assert_eq!(v["patterns"][0]["new_since_deploy"], false, "{body}");
}

/// Publish a snapshot for service `scorer` whose panel carries one deploy
/// tick at `deploy_at` (unix s).
fn publish_deploy_snapshot(cache: &cache::Cache, at: i64, deploy_at: i64, version: &str) {
    let mut snap = cache::Snapshot {
        generated_at: at,
        ..Default::default()
    };
    snap.entities = vec![cache::EntitySnapshot {
        entity: db::Entity {
            name: "scorer".into(),
            kind: "service".into(),
            host: None,
            desc: "".into(),
            first_seen: at - 86_400,
            last_seen: at,
            status: "ok".into(),
        },
        panels: vec![cache::Panel {
            left_out: false,
            id: "svc.err".into(),
            title: "error rate".into(),
            unit: "%".into(),
            current: Some(0.5),
            tone: "".into(),
            series: cache::PanelSeries {
                points: vec![],
                threshold: None,
                threshold_label: None,
                deploys: vec![(deploy_at as f64, version.into())],
                ghost: vec![],
                lines: vec![],
            },
        }],
        track: vec![],
        stale: false,
        produced_at: None,
        schedule: None,
        slos: vec![],
        ratio_slos: vec![],
        units: None,
        jobs: vec![],
    }];
    cache.publish(snap);
}

#[tokio::test]
async fn entity_logs_api_before_deploy_fetch_failure_stays_ok() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    let at = chrono::Utc::now().timestamp();
    let deploy_at = at - 30 * 60;
    let main_q = vl_query("service.name", "scorer", at - 15 * 60, at);
    let a = r#"{"_msg":"export slow elapsed_ms=4210","_time":"2026-09-27T20:04:00.100Z","severity_text":"WARN"}"#;
    // Only the main window is answered; the before-deploy query gets a 404.
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .and(query_param("query", main_q))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("{a}\n")))
        .mount(&vl)
        .await;
    let h = logs_harness(&vl.uri());
    h.db.upsert_entity("scorer", "service", None, "", at)
        .unwrap();
    publish_deploy_snapshot(&h.cache, at, deploy_at, "v1.2.3");

    let (status, body) = get(&h, &format!("/api/entities/scorer/logs?at={at}")).await;
    assert_eq!(status, StatusCode::OK, "the extra fetch never 502s: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["deploy"],
        serde_json::json!({ "at": deploy_at, "version": "v1.2.3" })
    );
    let pats = v["patterns"].as_array().unwrap();
    assert!(
        pats.iter().all(|p| p["new_since_deploy"] == false),
        "flags stay off when the before-deploy window is unfetchable: {body}"
    );
    let reqs = vl.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        3,
        "the day-earlier and before-deploy windows were still attempted"
    );
}

#[tokio::test]
async fn entity_logs_api_no_deploy_means_no_new_flags() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    let at = chrono::Utc::now().timestamp();
    let main_q = vl_query("service.name", "scorer", at - 15 * 60, at);
    let a = r#"{"_msg":"export slow elapsed_ms=4210","_time":"2026-09-27T20:04:00.100Z","severity_text":"WARN"}"#;
    let b = r#"{"_msg":"run finished","_time":"2026-09-27T20:06:00.100Z","severity_text":"ERROR"}"#;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .and(query_param("query", main_q))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!("{a}\n{b}\n")))
        .mount(&vl)
        .await;
    let h = logs_harness(&vl.uri());
    h.db.upsert_entity("scorer", "service", None, "", at)
        .unwrap();
    // No snapshot published: no deploy tick for the entity.
    let (status, body) = get(&h, &format!("/api/entities/scorer/logs?at={at}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v["deploy"].is_null(), "{body}");
    let pats = v["patterns"].as_array().unwrap();
    assert!(
        pats.iter().all(|p| p["new_since_deploy"] == false),
        "no deploy, nothing is new: {body}"
    );
    let reqs = vl.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "only the main window is fetched");
}

#[tokio::test]
async fn entity_logs_api_not_configured() {
    let h = harness();
    h.db.upsert_entity(
        "scorer",
        "service",
        None,
        "",
        chrono::Utc::now().timestamp(),
    )
    .unwrap();
    let (status, body) = get(&h, "/api/entities/scorer/logs").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("\"configured\":false"),
        "no backend configured is a 200 flag, not an error: {body}"
    );
}

#[tokio::test]
async fn entity_logs_api_rejects_bad_window() {
    let h = logs_harness("http://127.0.0.1:1");
    h.db.upsert_entity(
        "scorer",
        "service",
        None,
        "",
        chrono::Utc::now().timestamp(),
    )
    .unwrap();
    for win in ["4", "90", "0", "-15", "abc"] {
        let (status, body) = get(&h, &format!("/api/entities/scorer/logs?win={win}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "win={win}: {body}");
    }
    // Unknown entity is a 404, not a fetch.
    let (status, _) = get(&h, "/api/entities/ghost/logs").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn entity_logs_api_backend_error_is_502() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .expect(1)
        .mount(&vl)
        .await;
    let h = logs_harness(&vl.uri());
    h.db.upsert_entity(
        "scorer",
        "service",
        None,
        "",
        chrono::Utc::now().timestamp(),
    )
    .unwrap();
    let (status, body) = get(&h, "/api/entities/scorer/logs").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["configured"], true);
    assert!(v["error"].as_str().unwrap().contains("500"), "{body}");
}

/* ---------------- layer strip + window toggle -------------- */

/// A host with a chart and a service riding on it, both in the cache.
fn publish_host_and_service(cache: &cache::Cache) {
    let mk = |id: &str, title: &str| cache::Panel {
        left_out: false,
        id: id.into(),
        title: title.into(),
        unit: "°C".into(),
        current: Some(41.0),
        tone: "".into(),
        series: cache::PanelSeries {
            points: (0..10)
                .map(|i| prom_sample(1_790_000_000.0 + i as f64 * 300.0, 40.0 + i as f64))
                .collect(),
            threshold: Some(60.0),
            threshold_label: Some("objective".into()),
            deploys: vec![],
            ghost: vec![],
            lines: vec![],
        },
    };
    let ent = |name: &str, kind: &str, host: Option<&str>| db::Entity {
        name: name.into(),
        kind: kind.into(),
        host: host.map(Into::into),
        desc: "".into(),
        first_seen: 0,
        last_seen: chrono::Utc::now().timestamp(),
        status: "ok".into(),
    };
    let mut snap = cache::Snapshot::default();
    snap.generated_at = chrono::Utc::now().timestamp();
    snap.entities = vec![
        cache::EntitySnapshot {
            entity: ent("web1", "host", None),
            panels: vec![mk("host.load", "load")],
            track: vec![],
            stale: false,
            produced_at: None,
            schedule: None,
            slos: vec![],
            ratio_slos: vec![],
            units: None,
            jobs: vec![],
        },
        cache::EntitySnapshot {
            entity: ent("web", "service", Some("web1")),
            panels: vec![mk("svc.err", "error rate")],
            track: vec![],
            stale: false,
            produced_at: None,
            schedule: None,
            slos: vec![],
            ratio_slos: vec![],
            units: None,
            jobs: vec![],
        },
    ];
    snap.backends = vec![cache::BackendHealth {
        name: "metrics".into(),
        url: "http://127.0.0.1:9090".into(),
        status: cache::BackendStatus::Ok,
        sample_age_secs: Some(3),
        last_check: snap.generated_at,
        error: None,
    }];
    cache.publish(snap);
}

fn harness_logs() -> Harness {
    logs_harness("http://127.0.0.1:1")
}

#[tokio::test]
async fn entity_page_host_with_logs_has_all_three_layers_and_window() {
    let h = harness_logs();
    publish_host_and_service(&h.cache);
    let (status, body) = get(&h, "/entity/web1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // All three tabs, in design order, on by default.
    assert!(
        body.contains(r#"<div class="layers" id="layers" role="tablist" aria-label="web1 views">"#),
        "{body}"
    );
    let ov = body.find(r#"data-layer="overview""#).unwrap();
    let lg = body.find(r#"data-layer="logs""#).unwrap();
    let sv = body.find(r#"data-layer="services""#).unwrap();
    assert!(
        ov < lg && lg < sv,
        "tab order is overview · logs · services"
    );
    // the buttons are tabs; the markup check below was updated for
    // the deliberate role/aria-selected anatomy change.
    assert!(
        body[..lg].contains(r#"<button type="button" role="tab" aria-selected="true" class="on" data-layer="overview" id="tab-overview" aria-controls="pane-overview">"#),
        "overview is the default (on, selected) tab"
    );
    // The logs tab carries the (hidden) error-count badge.
    assert!(body.contains(
        r#"<button type="button" role="tab" aria-selected="false" tabindex="-1" data-layer="logs" id="tab-logs" aria-controls="pane-logs">Logs <span class="tbadge" hidden></span></button>"#
    ), "logs tab markup");
    // DESIGN §3: the 15 m / 1 h / 6 h window toggle, before compare.
    for w in [
        r#"data-w="15" class="on">15 m"#,
        r#"data-w="60">1 h"#,
        r#"data-w="360">6 h"#,
    ] {
        assert!(body.contains(w), "missing {w}: {body}");
    }
    let w = body.find(r#"data-w="15""#).unwrap();
    assert!(
        w < body.find("data-compare").unwrap(),
        "window buttons sit before compare"
    );
    // Panes: overview keeps the chart, logs is empty and JS-ready, services
    // is the moved services section without its h2.
    let pane_ov = body.find(r#"data-pane="overview""#).unwrap();
    let pane_lg = body.find(r#"data-pane="logs""#).unwrap();
    let pane_sv = body
        .find(r#"<section data-pane="services" id="pane-services" role="tabpanel" aria-labelledby="tab-services" hidden>"#)
        .unwrap();
    let chart = body.find(r#"data-panel-id="host.load""#).unwrap();
    assert!(
        pane_ov < chart && chart < pane_lg,
        "the chart stays inside the overview pane"
    );
    let seg = &body[pane_lg..pane_sv];
    assert!(
        seg.contains(r#"id="patTitle""#) && seg.contains(r#"id="patCount""#),
        "patterns card: {seg}"
    );
    assert!(
        seg.contains(r#"<div id="patterns"><div class="empty">Loading…</div></div>"#),
        "{seg}"
    );
    assert!(
        seg.contains(r#"id="logLines""#) && seg.contains("class=\"log\""),
        "lines grid: {seg}"
    );
    assert!(
        body[..pane_sv].contains(r#"data-pane="logs" id="pane-logs" role="tabpanel" aria-labelledby="tab-logs" hidden data-entity="web1""#),
        "logs pane is hidden and bound to the entity"
    );
    let seg_sv = &body[pane_sv..];
    assert!(
        seg_sv.starts_with(r#"<section data-pane="services" id="pane-services" role="tabpanel" aria-labelledby="tab-services" hidden>"#),
        "{seg_sv}"
    );
    assert!(
        !seg_sv.contains("list-h"),
        "the tab names the services pane; the h2 goes"
    );
    assert!(
        seg_sv.contains("No services run here."),
        "empty host still explains itself"
    );
}

#[tokio::test]
async fn entity_page_host_without_logs_has_no_logs_tab_or_window() {
    let h = harness();
    publish_host_and_service(&h.cache);
    let (status, body) = get(&h, "/entity/web1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains(r#"data-layer="overview""#) && body.contains(r#"data-layer="services""#),
        "{body}"
    );
    assert!(
        !body.contains(r#"data-layer="logs""#),
        "no logs layer without a backend: {body}"
    );
    assert!(
        !body.contains("data-w="),
        "no window toggle without a logs layer: {body}"
    );
    assert!(!body.contains("data-pane=\"logs\""));
    assert!(
        body.contains("data-compare"),
        "compare is untouched: {body}"
    );
}

#[tokio::test]
async fn entity_page_service_with_logs_has_overview_and_logs_only() {
    let h = harness_logs();
    publish_host_and_service(&h.cache);
    let (status, body) = get(&h, "/entity/web").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains(r#"data-layer="overview""#) && body.contains(r#"data-layer="logs""#),
        "{body}"
    );
    assert!(
        !body.contains(r#"data-layer="services""#),
        "a service has no services layer: {body}"
    );
    assert!(
        body.contains(r#"data-pane="logs" id="pane-logs" role="tabpanel" aria-labelledby="tab-logs" hidden data-entity="web""#),
        "{body}"
    );
    let chart = body.find(r#"data-panel-id="svc.err""#).unwrap();
    let pane_ov = body.find(r#"data-pane="overview""#).unwrap();
    assert!(
        pane_ov < chart,
        "the service chart stays inside the overview pane"
    );
}

#[tokio::test]
async fn entity_logs_api_marks_a_module_known_pattern() {
    // the service's known pattern reads "known (ISSUE 42)" with its
    // reason; with no deploy, only the day-earlier window is fetched.
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    let at = chrono::Utc::now().timestamp();
    let main_q = vl_query("service.name", "scorer", at - 15 * 60, at);
    let day_q = vl_query("service.name", "scorer", at - 15 * 60 - 86_400, at - 86_400);
    let a = r#"{"_msg":"export slow elapsed_ms=4210","_time":"2026-09-27T20:04:00.100Z","severity_text":"WARN"}"#;
    for (q, body) in [
        (main_q, format!("{a}\n{a}\n{a}\n")),
        (day_q, format!("{a}\n")),
    ] {
        Mock::given(method("GET"))
            .and(path("/select/logsql/query"))
            .and(query_param("query", q))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&vl)
            .await;
    }
    let mut cfg = config::Config::default();
    cfg.backends.logs = Some(vl.uri());
    cfg.services = vec![config::ServiceConfig {
        host: None,
        name: "scorer".into(),
        ingress: config::Ingress::Scrape,
        produced_at: None,
        alive: None,
        alive_for: None,
        stale_severity: None,
        events: vec![],
        profile: config::Profile::Requests,
        schedule: None,
        units: None,
        report: None,
        known_logs: vec![config::KnownLog {
            r#match: "export slow".into(),
            reason: "the export is slow on Mondays".into(),
            ticket: Some("ISSUE 42".into()),
        }],
        jobs: vec![],
    }];
    let h = harness_cfg(cfg);
    h.db.upsert_entity("scorer", "service", None, "", at)
        .unwrap();
    let (status, body) = get(&h, &format!("/api/entities/scorer/logs?at={at}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let p = &v["patterns"][0];
    assert_eq!(p["known"]["label"], "known (ISSUE 42)", "{body}");
    assert_eq!(p["known"]["reason"], "the export is slow on Mondays");
    assert_eq!(p["jumped"], true, "3 now vs 1 a day earlier");
    assert_eq!(
        vl.received_requests().await.unwrap().len(),
        2,
        "main + day-earlier, no deploy window"
    );
}

/// a text filter that keeps part of a known pattern's lines
/// compares them with the same part of the day before, so a real 3x jump
/// still reads as jumped (3 of id=7 now against 1 a day earlier; unfiltered
/// the day before has 2, which would hide it).
#[tokio::test]
async fn entity_logs_api_filter_keeps_the_known_jump_like_with_like() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    let at = chrono::Utc::now().timestamp();
    let main_q = vl_query("service.name", "scorer", at - 15 * 60, at);
    let day_q = vl_query("service.name", "scorer", at - 15 * 60 - 86_400, at - 86_400);
    let line = |id: u32| {
        format!(
            r#"{{"_msg":"export slow id={id}","_time":"2026-09-27T20:04:00.100Z","severity_text":"WARN"}}"#
        )
    };
    let (a, b) = (line(7), line(8));
    for (q, body) in [
        (main_q, format!("{a}\n{a}\n{a}\n{b}\n")),
        (day_q, format!("{a}\n{b}\n{b}\n")),
    ] {
        Mock::given(method("GET"))
            .and(path("/select/logsql/query"))
            .and(query_param("query", q))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&vl)
            .await;
    }
    let mut cfg = config::Config::default();
    cfg.backends.logs = Some(vl.uri());
    cfg.services = vec![config::ServiceConfig {
        host: None,
        name: "scorer".into(),
        ingress: config::Ingress::Scrape,
        produced_at: None,
        alive: None,
        alive_for: None,
        stale_severity: None,
        events: vec![],
        profile: config::Profile::Requests,
        schedule: None,
        units: None,
        report: None,
        known_logs: vec![config::KnownLog {
            r#match: "export slow".into(),
            reason: "the export is slow on Mondays".into(),
            ticket: Some("ISSUE 42".into()),
        }],
        jobs: vec![],
    }];
    let h = harness_cfg(cfg);
    h.db.upsert_entity("scorer", "service", None, "", at)
        .unwrap();
    let (status, body) = get(&h, &format!("/api/entities/scorer/logs?at={at}&q=id%3D7")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["matched"], 3, "{body}");
    assert_eq!(
        v["patterns"][0]["known"]["label"], "known (ISSUE 42)",
        "{body}"
    );
    assert_eq!(
        v["patterns"][0]["jumped"], true,
        "3 of id=7 now vs 1 a day earlier: {body}"
    );
}

// ---------------------------------------------------------------- the feed's two tiers

fn fi(id: &str, sev: &str, at: i64, entity: &str, title: &str, needs: bool) -> narrate::FeedItem {
    narrate::FeedItem {
        id: id.into(),
        sev: sev.into(),
        at,
        entity: entity.into(),
        title: title.into(),
        support: "support".into(),
        link: format!("/entity/{entity}?at={at}"),
        acked: false,
        resolved: None,
        needs,
    }
}

fn publish_feed(h: &Harness, feed: Vec<narrate::FeedItem>) {
    let mut snap = h.cache.get().as_ref().clone();
    snap.feed = feed;
    h.cache.publish(snap);
}

/// "Needs you" first, then "Last 24 h" for the rest.
#[tokio::test]
async fn rail_splits_needs_you_from_the_last_24h() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    publish_feed(
        &h,
        vec![
            fi(
                "threshold:web:200",
                "page",
                200,
                "web",
                "web is running hot (57.0 °C)",
                true,
            ),
            fi(
                "reboot:web:150",
                "info",
                150,
                "web",
                "web rebooted at 02:00",
                false,
            ),
        ],
    );
    let (_, body) = get(&h, "/entity/web").await;
    let needs = body.find("<h2>Needs you</h2>").expect("tier 1 heading");
    let rest = body.find(r#"id="tier-rest""#).expect("tier 2 heading");
    let hot = body.find("web is running hot").unwrap();
    let reboot = body.find("web rebooted at 02:00").unwrap();
    assert!(
        needs < hot && hot < rest && rest < reboot,
        "order: needs, page, last 24 h, reboot"
    );
    assert!(!body.contains("Quiet. Nothing needs you."));

    // Nothing open: the quiet line, and the routine lines still listed below.
    publish_feed(
        &h,
        vec![fi(
            "reboot:web:150",
            "info",
            150,
            "web",
            "web rebooted at 02:00",
            false,
        )],
    );
    let (_, body) = get(&h, "/entity/web").await;
    assert!(body.contains("Quiet. Nothing needs you."));
    assert!(body.contains("web rebooted at 02:00"));
}

/// acknowledged alerts leave "Needs you" for one
/// folded line with the count and the oldest's age; their rows drop the
/// description, and a time older than a week carries its date.
#[tokio::test]
async fn acked_alerts_fold_under_needs_you() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let now = chrono::Utc::now().timestamp();
    let old = now - 32 * 86_400 - 60;
    let acked = |id: &str, at: i64, title: &str| narrate::FeedItem {
        acked: true,
        support: "a long rule description".into(),
        ..fi(id, "warn", at, "web", title, true)
    };
    publish_feed(
        &h,
        vec![
            fi(
                "reboot_required:web:300",
                "warn",
                now - 300,
                "web",
                "web needs a reboot",
                true,
            ),
            acked("threshold:web:1", now - 600, "web lost a window"),
            acked("threshold:web:2", old, "web is out of its error budget"),
        ],
    );
    let (_, body) = get(&h, "/entity/web").await;
    let reboot = body.find("web needs a reboot").unwrap();
    let line = body
        .find("2 acknowledged, still firing; oldest 32 days")
        .expect("the folded line");
    let budget = body.find("web is out of its error budget").unwrap();
    let rest = body.find(r#"id="tier-rest""#).unwrap_or(body.len());
    assert!(
        reboot < line && line < budget && budget < rest,
        "open, line, acked rows, last 24 h"
    );
    assert_eq!(body.matches(r#"acked" href"#).count(), 2);
    assert_eq!(
        body.matches("data-fold hidden").count(),
        2,
        "both acked rows folded"
    );
    assert!(!body.contains("a long rule description"));
    let date = narrate::clock_fmt(old, "%-d %b %H:%M %Z");
    assert!(body.contains(&date), "dated: {date}");

    // Only acknowledged alerts left: nothing needs you, the line stays.
    publish_feed(
        &h,
        vec![acked("threshold:web:1", now - 600, "web lost a window")],
    );
    let (_, body) = get(&h, "/entity/web").await;
    assert!(body.contains("Quiet. Nothing needs you."));
    assert!(body.contains("1 acknowledged, still firing for 10 min"));
}

/// stale entities fold to one row at three or
/// more, and into the backend-stale row while it fires.
#[tokio::test]
async fn rail_folds_stale_entities() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let stale = |e: &str| {
        fi(
            &format!("entity_stale:{e}:100"),
            "warn",
            100,
            e,
            &format!("{e} has gone quiet"),
            true,
        )
    };
    publish_feed(&h, vec![stale("a"), stale("b")]);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        body.contains("a has gone quiet") && body.contains("b has gone quiet"),
        "two stay rows"
    );

    publish_feed(
        &h,
        vec![
            fi("threshold:web:200", "page", 200, "web", "web is hot", true),
            stale("a"),
            stale("b"),
            stale("c"),
        ],
    );
    let (_, body) = get(&h, "/entity/web").await;
    assert!(!body.contains("a has gone quiet"));
    assert_eq!(body.matches("3 entities without samples").count(), 1);
    assert!(
        body.find("web is hot").unwrap() < body.find("3 entities without samples").unwrap(),
        "after the alerts"
    );

    let mut backend = fi(
        "backend_stale:curlew:300",
        "page",
        300,
        "curlew",
        "Curlew's metrics backend is stale",
        true,
    );
    backend.support = "newest sample 9 min old".into();
    publish_feed(&h, vec![backend, stale("a"), stale("b")]);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(body.contains("newest sample 9 min old · 2 entities without samples"));
    assert!(!body.contains("a has gone quiet"));
}

/// the badge counts unacked page/warn alerts and
/// backend stale — not acked, not info.
#[tokio::test]
async fn badge_counts_what_paged_and_nobody_took() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = h.cache.get().as_ref().clone();
    let st = |rule: &str, state: &str, sev: &str| cache::AlertStateView {
        rule_id: rule.into(),
        entity: "web".into(),
        state: state.into(),
        since: 100,
        summary: "s".into(),
        description: "d".into(),
        value: None,
        severity: sev.into(),
    };
    for (rule, state, sev) in [
        ("hot", "firing", "page"),
        ("slow", "firing", "warn"),
        ("old", "acked", "page"),
        ("note", "firing", "info"),
        ("curlew_backend_stale", "firing", "info"),
    ] {
        snap.alert_states
            .insert(format!("{rule}/web"), st(rule, state, sev));
    }
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        body.contains(r#"<a class="badge-link hot" href="/alerts""#)
            && body.contains(r#"Alerts <span class="count">3</span>"#),
        "page + warn + backend stale"
    );
}

/// the fleet card's list is tier 1 — a closed run
/// line is not "firing".
#[tokio::test]
async fn fleet_card_lists_only_needs_you() {
    let h = harness();
    publish_empty_fleet(&h.cache);
    publish_feed(
        &h,
        vec![
            fi(
                "threshold:web:200",
                "page",
                200,
                "web",
                "web is running hot",
                true,
            ),
            fi("run:mi:150", "warn", 150, "mi", "mi's run failed", false),
        ],
    );
    let (_, body) = get(&h, "/").await;
    let card = &body[body.find("fleetcard").unwrap()..];
    let card = &card[..card.find("</div>\n").unwrap_or(card.len())];
    assert!(card.contains("web is running hot"));
    assert!(!card.contains("mi's run failed"), "{card}");
}

// ---------------------------------------------------------------- tier 2 roll-ups

/// an entity's routine events are one row — counts,
/// most notable first, the worst bar, tapping to its newest event.
#[tokio::test]
async fn tier2_rolls_an_entitys_routine_events_into_one_row() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut res = fi("resolved:web1", "ok", 100, "web1", "web1", false);
    res.resolved = Some(2);
    publish_feed(
        &h,
        vec![
            fi(
                "kernel:web1:300",
                "info",
                300,
                "web1",
                "web1 is now on kernel 6.12.47 (was 6.12.41)",
                false,
            ),
            fi(
                "reboot:web1:290",
                "info",
                290,
                "web1",
                "web1 rebooted at 02:00 (up 3 h)",
                false,
            ),
            fi(
                "deploy:web1:200",
                "info",
                200,
                "web1",
                "web1 deployed v1.2.3",
                false,
            ),
            res,
            fi("run:mi:250", "ok", 250, "mi", "mi's run finished ok", false),
            fi("run:mi:150", "ok", 150, "mi", "mi's run finished ok", false),
        ],
    );
    let (_, body) = get(&h, "/entity/web").await;
    let rest = &body[body.find(r#"id="tier-rest""#).unwrap()..];
    assert!(
        rest.contains("2 alerts resolved, deployed v1.2.3, rebooted, kernel 6.12.47"),
        "{rest}"
    );
    // Tera escapes '/' in attributes.
    assert!(
        rest.contains(r#"<a class="item info" href="/entity/web1?at=300">"#),
        "info bar, newest event link: {rest}"
    );
    assert!(rest.contains("2 runs finished"));
    assert!(
        !rest.contains("web1 rebooted at 02:00"),
        "rolled up, not listed"
    );
    // Newest entity first.
    assert!(rest.find("web1?at=300").unwrap() < rest.find("mi?at=250").unwrap());
}

/// a resolved page and a failed run outside tier 1 keep their own
/// sentence rows; a single event keeps its sentence.
#[tokio::test]
async fn tier2_keeps_resolved_pages_and_failed_runs_as_sentences() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut page = fi(
        "resolved:web1:100",
        "ok",
        100,
        "web1",
        "web1 is running hot (71.6 °C)",
        false,
    );
    page.support = "fired 02:58, resolved 03:02".into();
    publish_feed(
        &h,
        vec![
            page,
            fi(
                "reboot:web1:290",
                "info",
                290,
                "web1",
                "web1 rebooted at 02:00 (up 3 h)",
                false,
            ),
            fi(
                "run:mi:250",
                "warn",
                250,
                "mi",
                "mi's run failed at stage ingest",
                false,
            ),
            fi("run:mi:260", "ok", 260, "mi", "mi's run finished ok", false),
        ],
    );
    let (_, body) = get(&h, "/entity/web").await;
    let rest = &body[body.find(r#"id="tier-rest""#).unwrap()..];
    assert!(
        rest.contains("web1 is running hot (71.6 °C)")
            && rest.contains("fired 02:58, resolved 03:02")
    );
    assert!(rest.contains(r#"web1?at=100""#), "links its firing moment");
    assert!(rest.contains("run failed at stage ingest")); // the apostrophe is escaped
    assert!(
        rest.contains("web1 rebooted at 02:00"),
        "a single event keeps its sentence"
    );
}

/// at most 12 rows; the rest are folded behind "+ N more".
#[tokio::test]
async fn tier2_caps_at_twelve_then_more() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    publish_feed(
        &h,
        (0..15)
            .map(|i| {
                fi(
                    &format!("deploy:e{i}:{}", 100 + i),
                    "info",
                    100 + i,
                    &format!("e{i}"),
                    &format!("e{i} deployed v{i}"),
                    false,
                )
            })
            .collect(),
    );
    let (_, body) = get(&h, "/entity/web").await;
    assert_eq!(body.matches("data-fold hidden").count(), 3);
    assert!(body.contains(r#"<button class="morebtn" data-more>+ 3 more</button>"#));
    // The oldest are the folded ones.
    let fold = body.find("data-fold").unwrap();
    assert!(body[fold..].contains("e0 deployed v0") && !body[fold..].contains("e14 deployed"));
}

// ---------------------------------------------------------------- fleet roll-up

fn kernel_night(h: &Harness, hosts: &[(&str, i64)]) {
    let mut feed = Vec::new();
    for (name, at) in hosts {
        h.db.upsert_entity(name, "host", None, "", 100).unwrap();
        feed.push(fi(
            &format!("reboot:{name}:{at}"),
            "info",
            *at,
            name,
            &format!("{name} rebooted at 02:00 (up 3 h)"),
            false,
        ));
        feed.push(fi(
            &format!("kernel:{name}:{}", at + 5),
            "info",
            at + 5,
            name,
            &format!("{name} is now on kernel 6.12.47 (was 6.12.41)"),
            false,
        ));
    }
    publish_feed(h, feed);
}

/// the same events on ≥ 3 hosts within 2 h are one
/// row; fewer never roll up.
#[tokio::test]
async fn tier2_rolls_the_same_change_on_three_hosts_into_one_row() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    kernel_night(&h, &[("h1", 10_000), ("h2", 10_600), ("h3", 13_000)]);
    let (_, body) = get(&h, "/entity/web").await;
    let rest = &body[body.find(r#"id="tier-rest""#).unwrap()..];
    assert_eq!(
        rest.matches("3 hosts: rebooted, kernel 6.12.47").count(),
        1,
        "{rest}"
    );
    assert!(rest.contains("h1, h2, h3"), "the hosts are listed");
    assert!(
        !rest.contains(r#"web1?at="#) && !rest.contains("h1?at="),
        "no per-host rows"
    );

    // Two hosts: two entity rows, no fleet row.
    kernel_night(&h, &[("h1", 10_000), ("h2", 10_600)]);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(!body.contains("hosts: rebooted"));
    assert_eq!(body.matches("rebooted, kernel 6.12.47").count(), 2);

    // Three hosts but spread over more than 2 h: no fleet row.
    kernel_night(&h, &[("h1", 10_000), ("h2", 13_000), ("h3", 20_000)]);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(!body.contains("hosts: rebooted"));
}

/// a lone unexpected reboot is never rolled up with a kernel night.
#[tokio::test]
async fn tier2_never_rolls_up_a_lone_reboot() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    kernel_night(&h, &[("h1", 10_000), ("h2", 10_100), ("h3", 10_200)]);
    let mut snap = h.cache.get().as_ref().clone();
    h.db.upsert_entity("odd", "host", None, "", 100).unwrap();
    snap.feed.push(fi(
        "reboot:odd:10300",
        "info",
        10_300,
        "odd",
        "odd rebooted at 02:51 (up 2 min)",
        false,
    ));
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(body.contains("3 hosts: rebooted, kernel 6.12.47"));
    assert!(
        body.contains("odd rebooted at 02:51 (up 2 min)"),
        "its own sentence row"
    );
}

/// a closed reboot flag is no amber row of its own in
/// Last 24 h; the host's line says it cleared, or only that it rebooted.
#[tokio::test]
async fn tier2_folds_a_closed_reboot_flag_into_the_host_line() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut snap = h.cache.get().as_ref().clone();
    for e in ["ap", "at"] {
        h.db.upsert_entity(e, "host", None, "", 100).unwrap();
    }
    snap.feed.extend([
        fi(
            "reboot_required:ap:10000",
            "warn",
            10_000,
            "ap",
            "ap needs a reboot",
            false,
        ),
        fi(
            "reboot_required:ap:10500",
            "ok",
            10_500,
            "ap",
            "ap no longer needs a reboot",
            false,
        ),
        fi(
            "reboot_required:at:10000",
            "warn",
            10_000,
            "at",
            "at needs a reboot",
            false,
        ),
        fi(
            "reboot:at:10200",
            "info",
            10_200,
            "at",
            "at rebooted at 02:50 (up 2 min)",
            false,
        ),
    ]);
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    for e in ["ap", "at"] {
        assert!(
            !body.contains(&format!(">{e} needs a reboot<")),
            "{e}: no row of its own: {body}"
        );
    }
    assert!(
        body.contains("<div class=\"s\">no longer needs a reboot</div>"),
        "{body}"
    );
    assert!(body.contains("<div class=\"s\">rebooted</div>"), "{body}");
}

// ---------------------------------------------------------------- the feed follows the cursor

/// with `?at=` the feed is composed at that moment
/// — before an alert fired it is absent, while it fired it needs you, after
/// it resolved it is history; `/feed?at=` serves the same section alone.
#[tokio::test]
async fn feed_follows_the_cursor() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let now = chrono::Utc::now().timestamp();
    let (fired, resolved) = (now - 3 * 3600, now - 2 * 3600);
    h.db.insert_alert_event(
        fired - 60,
        "hot",
        "web",
        "pending",
        "web is running hot (71.6 °C)",
        "above the line",
        Some(71.6),
        None,
    )
    .unwrap();
    h.db.insert_alert_event(
        fired,
        "hot",
        "web",
        "firing",
        "web is running hot (71.6 °C)",
        "above the line",
        Some(71.6),
        None,
    )
    .unwrap();
    h.db.insert_alert_event(
        resolved,
        "hot",
        "web",
        "resolved",
        "web is running hot (71.6 °C)",
        "above the line",
        Some(60.0),
        None,
    )
    .unwrap();

    let needs = |body: &str| -> String {
        let a = body.find("<h2>Needs you</h2>").unwrap();
        let b = body[a..].find("</section>").map(|i| a + i).unwrap();
        let rest = body[a..b]
            .find(r#"id="tier-rest""#)
            .map(|i| a + i)
            .unwrap_or(b);
        body[a..rest].to_string()
    };
    let (_, before) = get(&h, &format!("/entity/web?at={}", fired - 600)).await;
    assert!(!before.contains("web is running hot"), "before it fired");
    let (_, during) = get(&h, &format!("/entity/web?at={}", fired + 600)).await;
    assert!(
        needs(&during).contains("web is running hot"),
        "while it fired: {}",
        needs(&during)
    );
    assert!(
        needs(&during).contains(&format!("at {}", narrate::clock(fired + 600))),
        "the header names the moment"
    );
    let (_, after) = get(&h, &format!("/entity/web?at={}", resolved + 600)).await;
    assert!(!needs(&after).contains("web is running hot"));
    assert!(
        after.contains("1 alert resolved"),
        "after: the resolve is history (tier 2 roll-up)"
    );
    // Live (no ?at=): the pass's own feed, "updated …".
    let (_, live) = get(&h, "/entity/web").await;
    assert!(live.contains("updated "));

    let (status, frag) = get(&h, &format!("/feed?at={}", fired + 600)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(frag.contains(r#"id="sec-events""#) && frag.contains("web is running hot"));
}

/// Round-2 review: a resolved page row is dated by its resolve but links its
/// firing moment; following the link still lands on its sentence (D8).
#[tokio::test]
async fn resolved_page_row_link_lands_on_its_sentence() {
    let h = harness();
    h.db.upsert_entity("web", "service", None, "", 100).unwrap();
    publish_fleet(&h.cache, None, cache::BackendStatus::Ok);
    let mut row = fi(
        "resolved:web:900",
        "ok",
        900,
        "web",
        "web is running hot (71.6 °C)",
        false,
    );
    row.link = "/entity/web?at=300".into();
    row.support = "fired 00:05, resolved 00:15".into();
    publish_feed(&h, vec![row]);
    let (_, body) = get(&h, "/entity/web?at=300").await;
    assert!(body.contains("landing"), "landing line missing");
    assert!(body.contains("web is running hot (71.6 °C)"));
}

#[test]
fn build_identity_prefers_explicit_then_fallback_then_unknown() {
    // the first set, non-empty value wins.
    assert_eq!(web::first_set(Some("c"), Some("g")), "c");
    assert_eq!(web::first_set(Some(""), Some("g")), "g");
    assert_eq!(web::first_set(None, Some("g")), "g");
    assert_eq!(web::first_set(None, Some("")), "unknown");
    assert_eq!(web::first_set(None, None), "unknown");
}

// --- panel visibility: the metric picker ---------------------

async fn post_body(h: &Harness, uri: &str, form: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap();
    oneshot_status_body(h, req).await
}

#[tokio::test]
async fn panel_visibility_roundtrip_and_rejects_bad_input() {
    let h = harness();
    // unknown action and bad panel id / entity are refused before the db
    assert_eq!(
        post_body(&h, "/api/panels/host.temp/nope", "").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post_body(&h, "/api/panels/bad%20panel/hide", "").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post_body(&h, "/api/panels/host.temp/hide", "entity=bad%20name")
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    // hide for the whole kind, then for one entity
    let (st, body) = post_body(&h, "/api/panels/host.temp/hide", "").await;
    assert_eq!((st, body), (StatusCode::OK, r#"{"ok":true}"#.to_string()));
    assert_eq!(
        h.db.hidden_panels().unwrap(),
        vec![("host.temp".into(), String::new())]
    );
    assert_eq!(
        post_body(&h, "/api/panels/host.temp/hide", "entity=web1")
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        h.db.hidden_panels().unwrap(),
        vec![
            ("host.temp".into(), String::new()),
            ("host.temp".into(), "web1".into()),
        ]
    );
    // show removes only that entity's row
    assert_eq!(
        post_body(&h, "/api/panels/host.temp/show", "entity=web1")
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        h.db.hidden_panels().unwrap(),
        vec![("host.temp".into(), String::new())]
    );
}

#[tokio::test]
async fn picker_preview_validates_the_entity_and_the_metric() {
    let mut cfg = config::Config::default();
    cfg.backends.metrics = "http://127.0.0.1:1".into(); // dead on purpose
    let h = harness_cfg(cfg);
    h.db.upsert_entity("web1", "host", None, "", 1).unwrap();
    // unknown entity → 404
    assert_eq!(
        get(&h, "/api/entities/nope/preview?metric=up").await.0,
        StatusCode::NOT_FOUND
    );
    // PromQL from the client is never charted → 400, before any backend hit
    let (st, body) = get(
        &h,
        "/api/entities/web1/preview?metric=up%7Bjob%3D%22x%22%7D",
    )
    .await;
    assert_eq!(
        (st, body),
        (
            StatusCode::BAD_REQUEST,
            "not a chartable metric".to_string()
        )
    );
    // no metric and no suggestion → 400
    assert_eq!(
        get(&h, "/api/entities/web1/preview").await.0,
        StatusCode::BAD_REQUEST
    );
    // a plain metric name reaches the (dead) backend → 502
    let (st, body) = get(&h, "/api/entities/web1/preview?metric=node_load1").await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    assert!(body.starts_with("backend:"), "{body}");
}

#[tokio::test]
async fn picker_metrics_groups_by_family_and_offers_host_suggestions() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": [
                { "__name__": "node_load1", "instance": "web1:9100" },
                { "__name__": "node_network_receive_bytes_total",
                  "instance": "web1:9100", "device": "eth0" }
            ]
        })))
        .mount(&vl)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": {
                "node_load1": [{ "type": "gauge", "help": "1m load" }],
                "node_network_receive_bytes_total":
                    [{ "type": "counter", "help": "bytes in" }]
            }
        })))
        .mount(&vl)
        .await;
    let mut cfg = config::Config::default();
    cfg.backends.metrics = vl.uri();
    let h = harness_cfg(cfg);
    h.db.upsert_entity("web1", "host", None, "", 1).unwrap();
    // a bad name is a 404, a live backend gives the picker its data
    assert_eq!(
        get(&h, "/api/entities/bad%20name/metrics").await.0,
        StatusCode::NOT_FOUND
    );
    let (st, body) = get(&h, "/api/entities/web1/metrics").await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["entity"], "web1");
    assert_eq!(v["kind"], "host");
    assert_eq!(v["total"], 2);
    // the host suggestion whose metric is exported (and not shown/pinned)
    assert_eq!(v["suggested"][0]["key"], "net.rx");
    assert_eq!(v["suggested"][0]["help"], "bytes in");
    // families: node_load1 → "load", node_network_* → "network"
    let fams: Vec<(String, i64)> = v["families"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["family"].as_str().unwrap().to_string(),
                f["count"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(fams, vec![("load1".into(), 1), ("network".into(), 1)]);
}

/// behind `[sign_in]`, with a theme kit, the top bar's menu opens the apps on the
/// signed-in domain and names the user; without the kit there is no menu. The
/// footer names the build; the page's own tab is the current one.
#[tokio::test]
async fn kit_top_bar_links_the_apps_on_the_sign_in_domain() {
    assert_eq!(
        web::menu_domain("https://curlew.home.example.net"),
        Some("home.example.net")
    );
    assert_eq!(
        web::menu_domain("https://curlew.home.example.net:8443/x"),
        Some("home.example.net")
    );
    assert_eq!(web::menu_domain("http://localhost:8787"), None);
    assert_eq!(web::menu_domain("https://curlew.lan"), None);
    let cfg = || config::Config {
        sign_in: Some(config::SignInConfig {
            socket: "/run/curlew/web.sock".into(),
            user: "alice".into(),
            url: "https://curlew.home.example.net".into(),
        }),
        ..Default::default()
    };
    let (_, plain) = get(&harness_cfg(cfg()), "/catalog").await;
    assert!(!plain.contains("data-house-switcher-menu"), "{plain}");
    let h = harness_kit(cfg());
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::get("/catalog")
                .header("host", "localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let b = axum::body::to_bytes(resp.into_body(), 1 << 22)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&b);
    // the menu is left empty for the kit's script, which fills it from the deployment's app list.
    assert!(
        body.contains(r#"<div class="house-switcher-menu" id="switcher-menu" data-house-switcher-menu role="menu" aria-label="Switch app"></div>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<html lang="en" data-app="curlew""#),
        "{body}"
    );
    let kit = body.find("/theme/kit.js?v=").expect("kit.js");
    assert!(
        kit < body.find("/assets/app.js?v=").unwrap(),
        "the kit's script loads first"
    );
    assert!(
        body.contains(r#"<span class="user">alice</span>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<a href="/catalog" aria-current="page">Catalog</a>"#),
        "{body}"
    );
    assert!(body.contains(r#"<a href="/">Fleet</a>"#), "{body}");
    assert!(
        body.contains(r#"<footer class="foot">Curlew "#) && body.contains(" · schema "),
        "{body}"
    );

    let h = harness();
    publish_empty_fleet(&h.cache);
    let (_, body) = get(&h, "/").await;
    assert!(
        !body.contains("house-switcher-btn") && !body.contains(r#"role="menu""#),
        "{body}"
    );
    assert!(!body.contains(r#"class="user""#), "{body}");
    assert!(
        body.contains(r#"<a href="/" aria-current="page">Fleet</a>"#),
        "{body}"
    );
    // an entity named like a page is its own tab, the only current one
    h.db.upsert_entity("catalog", "host", None, "", 100)
        .unwrap();
    let (_, body) = get(&h, "/entity/catalog").await;
    let bar = &body[body.find(r#"<nav class="navtabs""#).unwrap()..];
    let bar = &bar[..bar.find("</nav>").unwrap()];
    assert_eq!(bar.matches(r#"aria-current="page""#).count(), 1, "{bar}");
    assert!(
        body.contains(
            r#"<a class="enttab" href="/entity/catalog" aria-current="page">catalog</a>"#
        ),
        "{body}"
    );
}

/// with `[sign_in]` set, a write on `bind` is refused and
/// names the signed-in address; on the socket's app only one exact
/// `Remote-User` writes; the Pushover token ack still works on `bind`.
#[tokio::test]
async fn sign_in_gates_writes_to_the_socket() {
    let cfg = Arc::new(config::Config {
        public_url: "http://10.0.0.10:8787".into(),
        sign_in: Some(config::SignInConfig {
            socket: "/run/curlew/web.sock".into(),
            user: "alice".into(),
            url: "https://curlew.home.example.net".into(),
        }),
        ..Default::default()
    });
    let dir = tmp::TmpDir::new("web-signin");
    let db = Arc::new(db::Db::open(&dir.join("curlew.db")).unwrap());
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&db)));
    let state = AppState::new(
        cfg,
        Arc::clone(&db),
        Arc::new(cache::Cache::new()),
        pushover,
    );
    let lan = state.clone().app();
    let socket = state.on_sign_in().app();
    let now = chrono::Utc::now().timestamp();
    let post = |uri: &str, users: &[&str]| {
        let mut b = Request::builder()
            .method("POST")
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/x-www-form-urlencoded");
        for u in users {
            b = b.header("remote-user", *u);
        }
        b.body(Body::from("rule_id=r1&entity=e1&duration=3600"))
            .unwrap()
    };
    let status_body = |app: &axum::Router, req: Request<Body>| {
        let app = app.clone();
        async move {
            let resp = app.oneshot(req).await.unwrap();
            let s = resp.status();
            let b = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            (s, String::from_utf8_lossy(&b).into_owned())
        }
    };

    for uri in [
        "/silences",
        "/silences/1/remove",
        "/alerts/r1/e1/ack",
        "/api/pins",
        "/api/pins/1/delete",
        "/api/panels/p1/hide",
    ] {
        let (s, body) = status_body(&lan, post(uri, &["alice"])).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{uri}");
        assert!(
            body.contains("https://curlew.home.example.net"),
            "{uri}: {body}"
        );
    }
    for users in [&[][..], &["mallory"], &["alice", "alice"], &["Alice"]] {
        let (s, _) = status_body(&socket, post("/silences", users)).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{users:?}");
    }
    assert!(
        db.active_silences(chrono::Utc::now().timestamp())
            .unwrap()
            .is_empty(),
        "nothing stored"
    );
    let (s, _) = status_body(&socket, post("/silences", &["alice"])).await;
    assert_eq!(s, StatusCode::SEE_OTHER);
    assert_eq!(
        db.active_silences(chrono::Utc::now().timestamp())
            .unwrap()
            .len(),
        1
    );
    // Reads stay open on `bind`.
    let (s, _) = status_body(
        &lan,
        Request::get("/alerts")
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // The Pushover token ack (a GET on the ack path) is not gated.
    db.upsert_entity("e1", "service", None, "", now).unwrap();
    db.set_alert_state(
        "r1",
        "e1",
        "firing",
        now - 60,
        120,
        None,
        None,
        "hot",
        "e1 is hot (57 °C)",
        Some(57.0),
    )
    .unwrap();
    let p = pushover::Pushover::new(
        Arc::new(config::Config {
            public_url: "http://10.0.0.10:8787".into(),
            ..Default::default()
        }),
        Arc::clone(&db),
    );
    let link = p.mint_ack_link("r1", "e1").unwrap();
    let path = link.split_once(":8787").unwrap().1.to_string();
    let (s, _) = status_body(&lan, req_peer(&path, "10.0.0.20".parse().unwrap(), None)).await;
    assert_eq!(
        s,
        StatusCode::SEE_OTHER,
        "token ack redirects to the entity page"
    );
    assert_eq!(db.load_alert_states().unwrap()[0].state, "acked");
}

// a split panel is a card per line, on its own scale,
// each toned by the catalog's bounds; its menu still hides the catalog panel.
#[tokio::test]
async fn split_panel_is_a_card_per_drive() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let mut snap = (*h.cache.get()).clone();
    let line = |label: &str, v: f64| cache::Line {
        label: label.into(),
        points: vec![prom_sample(1.0, v), prom_sample(2.0, v)],
    };
    let p = &mut snap.entities[0].panels[0];
    p.id = "host.disk".into();
    p.title = "disk write".into();
    p.unit = "MB/s".into();
    p.current = Some(26.0);
    p.series.ghost = vec![prom_sample(1.0, 3.0)];
    p.series.lines = vec![line("nvme0n1", 25.0), line("nvme1n1", 1.0)];
    h.cache.publish(snap);
    let (status, body) = get(&h, "/entity/web").await;
    assert_eq!(status, StatusCode::OK);
    for t in ["disk write · nvme0n1", "disk write · nvme1n1"] {
        assert!(body.contains(&format!("<span>{t}</span>")), "{t}: {body}");
    }
    assert_eq!(
        body.matches(r#"class="card" data-panel-id="host.disk""#)
            .count(),
        2
    );
    assert_eq!(
        body.matches(r#"data-panel="host.disk" data-title"#).count(),
        2
    );
    let marker = "entity-data\">";
    let start = body.find(marker).unwrap() + marker.len();
    let end = body[start..].find("</script>").unwrap() + start;
    let v: serde_json::Value = serde_json::from_str(&body[start..end]).unwrap();
    let panels = v["panels"].as_array().unwrap();
    assert_eq!(panels.len(), 2, "{v}");
    assert_eq!(panels[0]["id"], "host.disk:nvme0n1");
    // 25 MB/s is over disk write's bad_at (20); 1 MB/s is under its warn_at (4).
    assert_eq!(panels[0]["tone"], "bad");
    assert_eq!(panels[1]["tone"], "");
    assert_eq!(panels[1]["current"], 1.0);
    // Yesterday is the total's: not drawn on one of two drives.
    assert_eq!(panels[1]["lines"], serde_json::json!([]), "{v}");
    assert_eq!(panels[1]["ghost"], serde_json::json!([]), "{v}");

    // One drive is the total: its card keeps yesterday's line.
    let mut snap = (*h.cache.get()).clone();
    snap.entities[0].panels[0].series.lines.truncate(1);
    h.cache.publish(snap);
    let (_, body) = get(&h, "/entity/web").await;
    let start = body.find(marker).unwrap() + marker.len();
    let end = body[start..].find("</script>").unwrap() + start;
    let v: serde_json::Value = serde_json::from_str(&body[start..end]).unwrap();
    assert_eq!(
        v["panels"][0]["ghost"],
        serde_json::json!([[1.0, 3.0]]),
        "{v}"
    );
}

/// the ack toast's Undo puts an acked alert back to firing,
/// keeps its notification clock (nothing pages again) and logs it; a
/// second Undo, or one on an alert that isn't acked, conflicts.
#[tokio::test]
async fn unack_undoes_an_acknowledgement_once() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.set_alert_state(
        "r1",
        "e1",
        "firing",
        now - 60,
        120,
        None,
        Some(now - 30),
        "on fire",
        "d",
        Some(4.0),
    )
    .unwrap();
    let (status, _) = post_form(&h, "/alerts/r1/e1/unack", "").await;
    assert_eq!(status, StatusCode::CONFLICT, "not acked yet");
    post_form(&h, "/alerts/r1/e1/ack", "").await;
    let (_, body) = get(&h, "/alerts").await;
    assert!(
        body.contains(r#"<span class="acked-line">Acknowledged at "#),
        "{body}"
    );
    assert!(!body.contains("btn done"), "no green chip");
    assert!(
        body.contains(r#"action="/alerts/r1/e1/unack" class="inl">"#),
        "the acked item carries its own Undo: {body}"
    );

    let (status, _) = post_form(&h, "/alerts/r1/e1/unack", "").await;
    assert_eq!(
        status,
        StatusCode::SEE_OTHER,
        "back to the page, as ack does"
    );
    let s = h.db.load_alert_states().unwrap()[0].clone();
    assert_eq!(
        (s.state.as_str(), s.since, s.last_notified),
        ("firing", now - 60, Some(now - 30))
    );
    let ev = h.db.recent_events(1).unwrap();
    assert_eq!(
        (ev[0].state.as_str(), ev[0].description.as_str()),
        ("unacked", "acknowledgement undone from web ui")
    );
    let (status, _) = post_form(&h, "/alerts/r1/e1/unack", "").await;
    assert_eq!(status, StatusCode::CONFLICT, "undone already");
    // An ack weeks old names its day, not a bare clock that reads as today.
    h.db.set_alert_state(
        "r3",
        "e1",
        "acked",
        now - 40 * 86_400,
        120,
        None,
        None,
        "old fire",
        "d",
        None,
    )
    .unwrap();
    h.db.insert_alert_event(
        now - 30 * 86_400,
        "r3",
        "e1",
        "acked",
        "old fire",
        "",
        None,
        None,
    )
    .unwrap();
    let (_, body) = get(&h, "/alerts").await;
    let want = format!(
        "Acknowledged at {}",
        chrono::DateTime::from_timestamp(now - 30 * 86_400, 0)
            .unwrap()
            .format("%-d %b")
    );
    assert!(body.contains(&want), "{want} in {body}");

    // Never notified (acked before the first page): the Undo stamps now, so
    // the next pass doesn't page it.
    h.db.set_alert_state(
        "r2",
        "e1",
        "acked",
        now - 60,
        120,
        None,
        None,
        "on fire",
        "d",
        Some(4.0),
    )
    .unwrap();
    post_form(&h, "/alerts/r2/e1/unack", "").await;
    let s =
        h.db.load_alert_states()
            .unwrap()
            .into_iter()
            .find(|s| s.rule_id == "r2")
            .unwrap();
    assert!(
        s.last_notified.is_some_and(|t| t >= now),
        "{:?}",
        s.last_notified
    );
}

/// the page's script asks for the new silence's id, for its Undo;
/// a plain form post still redirects.
#[tokio::test]
async fn silence_create_answers_its_id_when_asked() {
    let h = harness();
    let req = Request::builder()
        .method("POST")
        .uri("/silences")
        .header("host", "localhost")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .body(Body::from("rule_id=r1&entity=e1&duration=3600"))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let sil =
        h.db.active_silences(chrono::Utc::now().timestamp())
            .unwrap();
    assert_eq!(v["id"].as_i64(), Some(sil[0].id));
    let (status, _) = post_form(&h, "/silences", "rule_id=r2&entity=e1&duration=3600").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

/// an acknowledged alert asks for nothing: the headline is
/// ink, and the track's band turns ghost from the ack on.
#[tokio::test]
async fn acknowledged_alert_calms_the_headline_and_the_track() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("web", "service", None, "", now).unwrap();
    h.db.set_alert_state(
        "r1",
        "web",
        "acked",
        now - 3600,
        0,
        None,
        None,
        "web is slow",
        "d",
        Some(2.0),
    )
    .unwrap();
    h.db.insert_alert_event(
        now - 3600,
        "r1",
        "web",
        "firing",
        "web is slow",
        "",
        Some(2.0),
        None,
    )
    .unwrap();
    h.db.insert_alert_event(
        now - 1800,
        "r1",
        "web",
        "acked",
        "web is slow",
        "",
        Some(2.0),
        None,
    )
    .unwrap();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        body.contains(r#"<span class="headline ">1 alert acknowledged</span>"#),
        "{body}"
    );
    let marker = "entity-data\">";
    let start = body.find(marker).unwrap() + marker.len();
    let end = body[start..].find("</script>").unwrap() + start;
    let blob: serde_json::Value = serde_json::from_str(&body[start..end]).unwrap();
    let iv = blob["alerts"].as_array().unwrap();
    assert_eq!(iv.len(), 2, "{iv:?}");
    assert_eq!(iv[0], serde_json::json!([now - 3600, now - 1800, "warn"]));
    assert_eq!(
        (&iv[1][0], &iv[1][2]),
        (&serde_json::json!(now - 1800), &serde_json::json!("acked"))
    );

    // An Undo ("unacked") turns the rest back to warn, and the headline with it.
    h.db.insert_alert_event(
        now - 600,
        "r1",
        "web",
        "unacked",
        "web is slow",
        "",
        Some(2.0),
        None,
    )
    .unwrap();
    h.db.set_alert_state(
        "r1",
        "web",
        "firing",
        now - 3600,
        0,
        None,
        None,
        "web is slow",
        "d",
        Some(2.0),
    )
    .unwrap();
    let (_, body) = get(&h, "/entity/web").await;
    assert!(
        body.contains(r#"<span class="headline warn">1 alert firing</span>"#),
        "{body}"
    );
    let start = body.find(marker).unwrap() + marker.len();
    let end = body[start..].find("</script>").unwrap() + start;
    let blob: serde_json::Value = serde_json::from_str(&body[start..end]).unwrap();
    let kinds: Vec<_> = blob["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i[2].clone())
        .collect();
    assert_eq!(
        kinds,
        vec![
            serde_json::json!("warn"),
            serde_json::json!("acked"),
            serde_json::json!("warn")
        ]
    );
}

/// a skip link first, the feed's first tier a heading, the
/// badge read as a sentence, the track a slider.
#[tokio::test]
async fn pages_carry_the_screen_reader_landmarks() {
    let h = harness();
    publish_fleet(&h.cache, Some(3), cache::BackendStatus::Ok);
    let (_, body) = get(&h, "/entity/web").await;
    let skip = body
        .find(r##"<a class="skip" href="#content">Skip to web</a>"##)
        .expect("skip link");
    assert!(
        skip < body.find("<header").unwrap(),
        "skip link comes first"
    );
    assert!(body.contains(r#"<div class="stage" id="content" tabindex="-1">"#));
    assert!(body.contains(r#"role="slider" tabindex="0" aria-label="Time cursor""#));
    assert!(body.contains(r#"aria-label="0 alerts need you""#), "{body}");
    let (_, home) = get(&h, "/").await;
    assert!(
        home.contains(r##"<a class="skip" href="#content">Skip to "##)
            && home.contains("<h2>Needs you</h2>"),
        "{home}"
    );
}

/// A silence ending tomorrow names its day: "until 19:43 GMT" read as
/// already past (live, 7 Nov).
#[tokio::test]
async fn silence_ending_another_day_names_it() {
    let h = harness();
    let now = chrono::Utc::now().timestamp();
    let ends = now + 30 * 3600;
    h.db.add_silence("r1", "web", "probe", now - 60, ends, now)
        .unwrap();
    let (_, body) = get(&h, "/alerts").await;
    let want = format!("until {}", narrate::clock_fmt(ends, "%a %H:%M %Z"));
    assert!(body.contains(&want), "{want} in {body}");
}

/// the relay reads alert events after its cursor,
/// oldest first, each with its id and its rule's owner and severity.
#[tokio::test]
async fn alert_events_after_a_cursor_carry_owner_and_severity() {
    let rule = |id: &str, sev: config::Severity, owner: Option<&str>| config::Rule {
        id: id.into(),
        summary: "s".into(),
        description: "d".into(),
        expr: "x".into(),
        entity: "build1".into(),
        severity: sev,
        for_duration: None,
        samples_expr: None,
        display: None,
        silence: Default::default(),
        renotify: None,
        gap: None,
        owner: owner.map(Into::into),
        unit: None,
    };
    let mut c = config::Config::default();
    c.alerts.rules = vec![
        config::Rule {
            entity: "__host__".into(),
            ..rule("mesh.fork", config::Severity::Page, Some("mesh"))
        },
        rule("host.disk", config::Severity::Warn, None),
        rule("mi_disk", config::Severity::Warn, Some("shop")),
    ];
    c.agents.owners.insert("host.disk".into(), "auth".into());
    c.agents
        .owners
        .insert("mi_disk@build1".into(), "auth".into());
    let h = harness_cfg(c);
    let now = chrono::Utc::now().timestamp();
    for (rule, state) in [
        ("mesh.fork", "firing"),
        ("host.disk", "firing"),
        ("gone.rule", "firing"),
        ("mesh.fork", "resolved"),
    ] {
        h.db.insert_alert_event(now, rule, "build1", state, "a summary", "", Some(1.5), None)
            .unwrap();
    }
    let (status, body) = get(&h, "/api/alert-events?after=0").await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let ev = v["events"].as_array().unwrap();
    let ids: Vec<i64> = ev.iter().map(|e| e["id"].as_i64().unwrap()).collect();
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]) && ids.len() == 4,
        "{ids:?}"
    );
    assert_eq!(v["max_id"].as_i64(), ids.last().copied());
    let pick = |i: usize| {
        (
            ev[i]["rule_id"].as_str().unwrap(),
            ev[i]["state"].as_str().unwrap(),
            ev[i]["owner"].as_str().unwrap(),
            ev[i]["severity"].as_str().unwrap(),
        )
    };
    assert_eq!(pick(0), ("mesh.fork", "firing", "mesh", "page"));
    assert_eq!(pick(1), ("host.disk", "firing", "auth", "warn"));
    assert_eq!(pick(2), ("gone.rule", "firing", "", ""));
    assert_eq!(pick(3), ("mesh.fork", "resolved", "mesh", "page"));
    assert_eq!(ev[0]["value"].as_f64(), Some(1.5));
    assert!(ev[0].get("summary").is_none() && ev[0].get("description").is_none());

    // From the second id on; nothing after the last; a bad cursor is refused.
    let (_, body) = get(&h, &format!("/api/alert-events?after={}", ids[1])).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["events"].as_array().unwrap().len(), 2);
    let (_, body) = get(&h, &format!("/api/alert-events?after={}", ids[3])).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v["events"].as_array().unwrap().is_empty());
    let (status, _) = get(&h, "/api/alert-events?after=x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // After a restore the relay resumes by time (N2): `from` keeps events
    // at or after it.
    h.db.insert_alert_event(
        now + 60,
        "host.disk",
        "build1",
        "resolved",
        "s",
        "",
        None,
        None,
    )
    .unwrap();
    // "rule@entity" decides for that entity alone: db1's mi_disk stays
    // with its module.
    for host in ["build1", "db1"] {
        h.db.insert_alert_event(now + 60, "mi_disk", host, "firing", "s", "", None, None)
            .unwrap();
    }
    let (_, body) = get(&h, &format!("/api/alert-events?after=0&from={}", now + 60)).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let ev = v["events"].as_array().unwrap();
    assert_eq!(ev.len(), 3);
    assert_eq!(ev[0]["state"], "resolved");
    let owner = |i: usize| {
        (
            ev[i]["entity"].as_str().unwrap(),
            ev[i]["owner"].as_str().unwrap(),
        )
    };
    assert_eq!(owner(1), ("build1", "auth"));
    assert_eq!(owner(2), ("db1", "shop"));

    // A resolve after only pending never fired: the feed says "cleared", so
    // the relay tells no one (S2); after firing it stays "resolved" (above).
    for state in ["pending", "resolved"] {
        h.db.insert_alert_event(now + 120, "host.disk", "web1", state, "s", "", None, None)
            .unwrap();
    }
    let (_, body) = get(&h, &format!("/api/alert-events?after=0&from={}", now + 120)).await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let states: Vec<&str> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["pending", "cleared"]);

    // At most 200 a page.
    for _ in 0..250 {
        h.db.insert_alert_event(now, "host.disk", "build1", "firing", "s", "", None, None)
            .unwrap();
    }
    let (_, body) = get(&h, "/api/alert-events?after=0").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["events"].as_array().unwrap().len(), 200);
}

/// a firing event whose sentence names a captured unit carries
/// the journal's counts, never its lines; a resolved one carries none.
#[tokio::test]
async fn alert_events_carry_a_captured_journals_counts_only() {
    let dir = tmp::TmpDir::new("capture");
    let h = harness_cfg(config::Config {
        unit_capture_dir: Some(dir.join("")),
        ..Default::default()
    });
    let now = chrono::Utc::now().timestamp();
    std::fs::write(
        dir.join("mi-tests.service.json"),
        serde_json::json!({"v": 1, "host": "build1", "unit": "mi-tests.service", "failed_at": now,
            "lines": ["a secret line", "b"], "redacted": 1, "lossy": 0})
        .to_string(),
    )
    .unwrap();
    // A capture that failed: no counts, rather than "0 lines".
    std::fs::write(
        dir.join("mi-backup.service.json"),
        serde_json::json!({"v": 1, "host": "build1", "unit": "mi-backup.service",
            "failed_at": now, "error": "journalctl exited 1"})
        .to_string(),
    )
    .unwrap();
    h.db.upsert_entity("shop", "service", Some("build1"), "", now)
        .unwrap();
    h.db.insert_alert_event(
        now,
        "units",
        "shop",
        "firing",
        "shop: mi-backup.service failed",
        "",
        None,
        None,
    )
    .unwrap();
    for state in ["firing", "resolved"] {
        h.db.insert_alert_event(
            now,
            "units",
            "shop",
            state,
            "shop: mi-tests.service failed",
            "",
            None,
            None,
        )
        .unwrap();
    }
    let (_, body) = get(&h, "/api/alert-events?after=0").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v["events"][0].get("journal").is_none(), "{body}");
    assert_eq!(
        v["events"][1]["journal"],
        serde_json::json!({"lines": 2, "redacted": 1})
    );
    assert!(v["events"][2].get("journal").is_none(), "{body}");
    assert!(!body.contains("a secret line"), "{body}");
}

// stage 2: with no capture record, a failed unit's newest run comes
// from the logs store (the collector tags each line with its unit and
// invocation): only that run's lines, oldest first, redacted. A store that
// doesn't answer says so.
async fn units_card_from_store(vl: &wiremock::MockServer, units: &[&str]) -> String {
    let h = logs_harness(&vl.uri());
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("db1", "host", None, "", now).unwrap();
    for u in units {
        h.db.set_alert_state(
            &format!("r.{u}"),
            "db1",
            "firing",
            now - 60,
            0,
            None,
            None,
            &format!("db1: {u} failed"),
            "",
            None,
        )
        .unwrap();
    }
    publish_host_units(
        &h.cache,
        Some(cache::UnitsView {
            status: format!("{} failed", units.len()),
            tone: "bad".into(),
            rows: units.iter().map(|u| format!("{u} failed")).collect(),
            summary: String::new(),
        }),
    );
    let (status, body) = get(&h, "/entity/db1").await;
    assert_eq!(status, StatusCode::OK);
    let start = body
        .find(r#"<div class="card units">"#)
        .expect("units card");
    let end = body.find(r#"class="addmetric""#).expect("add-metric row");
    body[start..end].to_string()
}

#[tokio::test]
async fn units_card_reads_a_failed_runs_lines_from_the_logs_store() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    let rec = |t: &str, sev: &str, inv: &str, msg: &str| {
        serde_json::json!({"_msg": msg, "_time": t, "host.name": "db1", "service.name": "shop",
            "severity_text": sev, "systemd.unit": "mi-backup.service", "systemd.invocation_id": inv})
        .to_string()
    };
    // Newest first, as the store sorts: the failed run, then yesterday's.
    let body = [
        rec(
            "2026-11-28T02:10:05Z",
            "ERROR",
            "bbbb",
            "mi-backup.service: Failed with result 'exit-code'.",
        ),
        rec(
            "2026-11-28T02:10:04Z",
            "WARN",
            "bbbb",
            "rsync to https://u:hunter2@backup.example/x failed",
        ),
        rec("2026-11-28T02:10:00Z", "INFO", "bbbb", "backup started"),
        rec("2026-11-27T02:10:00Z", "INFO", "aaaa", "yesterday's run"),
    ]
    .join("\n");
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&vl)
        .await;
    let card = units_card_from_store(&vl, &["mi-backup.service"]).await;
    let (query, _) = vl_request_params(&vl, 0).await;
    assert!(
        query.contains(r#"host.name:="db1""#)
            && query.contains(r#"systemd.unit:="mi-backup.service""#),
        "{query}"
    );
    assert!(
        card.contains("Journal of that run · 3 lines, 1 redacted"),
        "that run only, one line redacted: {card}"
    );
    assert!(
        !card.contains("yesterday"),
        "an earlier run isn't shown: {card}"
    );
    assert!(
        !card.contains("hunter2"),
        "the password is redacted: {card}"
    );
    let (a, b) = (
        card.find("backup started").unwrap(),
        card.find("Failed with result").unwrap(),
    );
    assert!(a < b, "oldest first: {card}");
    assert!(
        card.contains(r#"<span class="lv error">error</span>"#),
        "the level survives: {card}"
    );
}

#[tokio::test]
async fn units_card_says_when_the_logs_store_did_not_answer() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&vl)
        .await;
    let card = units_card_from_store(&vl, &["mi-backup.service", "mi-tests.service"]).await;
    assert_eq!(
        card.matches("the logs store didn&#39;t answer: logs backend returned 503")
            .count(),
        2,
        "both rows say so: {card}"
    );
    assert_eq!(
        vl.received_requests().await.unwrap().len(),
        1,
        "a store that failed isn't asked again on the same page"
    );
    assert!(
        !card.contains("No captured journal for this run."),
        "not read as no journal: {card}"
    );
}

// a host named in a `[[backends.logs_store]]` reads that store (here
// a unix socket, as mon1's), every other entity the default store.
#[tokio::test]
async fn entity_logs_read_the_store_that_holds_the_entitys_host() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let db1 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(200).set_body_string(LOGS_NDJSON))
        .mount(&db1)
        .await;
    let dir = std::env::temp_dir().join(format!("curlew-vl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("vl.sock");
    let _ = std::fs::remove_file(&sock);
    let line = r#"{"_msg":"rclone copy finished in 41 s","_time":"2026-11-29T02:00:00Z","host.name":"mon1","service.name":"archiver","severity_text":"INFO"}"#;
    let store = axum::Router::new().route(
        "/select/logsql/query",
        axum::routing::get(move || async move { line }),
    );
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move { axum::serve(listener, store).await });

    let mut cfg = config::Config::default();
    cfg.backends.logs = Some(db1.uri());
    cfg.backends.logs_store = vec![config::LogsStore {
        url: format!("unix:{}", sock.display()),
        hosts: vec!["mon1".into()],
    }];
    let h = harness_cfg(cfg);
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("mon1", "host", None, "", now).unwrap();
    h.db.upsert_entity("archiver", "service", Some("mon1"), "", now)
        .unwrap();
    h.db.upsert_entity("scorer", "service", Some("db1"), "", now)
        .unwrap();

    let (status, body) = get(&h, "/api/entities/archiver/logs").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("rclone copy finished"),
        "mon1's store: {body}"
    );
    assert!(db1.received_requests().await.unwrap().is_empty());

    let (_, body) = get(&h, "/api/entities/scorer/logs").await;
    assert!(body.contains("run finished"), "the default store: {body}");
    assert!(!body.contains("rclone"), "{body}");
    std::fs::remove_dir_all(&dir).unwrap();
}

// with [sign_in] set, `bind` has no token, so no store's lines (db1's, mon1's,
// build1's) are read there; on the sign-in socket they are.
#[tokio::test]
async fn bind_reads_no_log_lines_once_sign_in_is_set() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let db1 = MockServer::start().await;
    let mon1 = MockServer::start().await;
    for s in [&db1, &mon1] {
        Mock::given(method("GET"))
            .and(path("/select/logsql/query"))
            .respond_with(ResponseTemplate::new(200).set_body_string(LOGS_NDJSON))
            .mount(s)
            .await;
    }
    let mut cfg = config::Config::default();
    cfg.backends.logs = Some(db1.uri());
    cfg.backends.logs_store = vec![config::LogsStore {
        url: mon1.uri(),
        hosts: vec!["mon1".into()],
    }];
    cfg.sign_in = Some(config::SignInConfig {
        socket: "/run/curlew/web.sock".into(),
        user: "alice".into(),
        url: "https://curlew.home.example.net".into(),
    });
    let cfg = Arc::new(cfg);
    let dir = tmp::TmpDir::new("web-logs-gate");
    let db = Arc::new(db::Db::open(&dir.join("curlew.db")).unwrap());
    let now = chrono::Utc::now().timestamp();
    db.upsert_entity("archiver", "service", Some("mon1"), "", now)
        .unwrap();
    db.upsert_entity("scorer", "service", Some("db1"), "", now)
        .unwrap();
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&db)));
    let state = AppState::new(cfg, db, Arc::new(cache::Cache::new()), pushover);
    let read = |app: axum::Router, uri: &'static str| async move {
        let req = Request::get(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let s = resp.status();
        let b = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (s, String::from_utf8_lossy(&b).into_owned())
    };
    let bind = state.clone().app();
    let (s, body) = read(bind.clone(), "/api/entities/archiver/logs").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body.contains(r#""configured":false"#), "{body}");
    let (_, page) = read(bind.clone(), "/entity/archiver").await;
    assert!(!page.contains(r#"id="tab-logs""#), "no Logs tab on bind");
    assert!(mon1.received_requests().await.unwrap().is_empty());
    let (_, body) = read(bind, "/api/entities/scorer/logs").await;
    assert!(body.contains(r#""configured":false"#), "{body}");
    assert!(db1.received_requests().await.unwrap().is_empty());

    let signed = state.on_sign_in().app();
    let (_, page) = read(signed.clone(), "/entity/archiver").await;
    assert!(
        page.contains(r#"id="tab-logs""#),
        "the Logs tab after signing in"
    );
    let (s, body) = read(signed.clone(), "/api/entities/archiver/logs").await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(mon1.received_requests().await.unwrap().len(), 1);
    read(signed, "/api/entities/scorer/logs").await;
    assert_eq!(db1.received_requests().await.unwrap().len(), 1);
}

// Curlew holds the whole store API through the
// socket, so :8787 must never pass a write or admin path through.
#[tokio::test]
async fn store_admin_paths_are_not_reachable_through_curlew() {
    let h = logs_harness("http://127.0.0.1:9");
    for p in [
        "/delete/run_task",
        "/internal/force_merge",
        "/select/logsql/query",
        "/insert/opentelemetry/v1/logs",
    ] {
        let (status, _) = get(&h, p).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{p}");
    }
}

/// the search box's filters run on the fetched lines: only matching
/// lines and their patterns come back, with the unfiltered counts beside them.
#[tokio::test]
async fn entity_logs_api_filters_by_text_and_level() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(200).set_body_string(LOGS_NDJSON))
        .mount(&vl)
        .await;
    let h = logs_harness(&vl.uri());
    h.db.upsert_entity(
        "scorer",
        "service",
        None,
        "",
        chrono::Utc::now().timestamp(),
    )
    .unwrap();
    let get_v = |p: &'static str| {
        let h = &h;
        async move {
            let (status, body) = get(h, p).await;
            assert_eq!(status, StatusCode::OK, "{p}: {body}");
            serde_json::from_str::<serde_json::Value>(&body).unwrap()
        }
    };
    let msgs = |v: &serde_json::Value| -> Vec<String> {
        v["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["msg"].as_str().unwrap().to_string())
            .collect()
    };

    // Text, case-insensitive: the two "export slow" lines, one pattern of two.
    let v = get_v("/api/entities/scorer/logs?q=EXPORT%20Slow").await;
    assert_eq!(msgs(&v).len(), 2, "{v}");
    assert!(msgs(&v).iter().all(|m| m.contains("export slow")), "{v}");
    assert_eq!(
        (v["matched"].as_i64(), v["total"].as_i64()),
        (Some(2), Some(3))
    );
    assert_eq!(v["patterns"].as_array().unwrap().len(), 1);
    assert_eq!(v["patterns_total"], 2);
    // DESIGN §4: the result is a sentence with its numbers, and it quotes the text as typed.
    let sum = v["summary"].as_str().unwrap();
    assert!(
        sum.starts_with("2 of 3 lines in the 15 min before ")
            && sum.ends_with(" contain “EXPORT Slow”."),
        "{sum}"
    );

    // Level is "this level or worse": the fixture's lines are warn, info and error.
    let v = get_v("/api/entities/scorer/logs?level=warn").await;
    assert_eq!(v["matched"], 2, "{v}");
    assert!(
        msgs(&v).iter().all(|m| m != "export slow elapsed_ms=9913"),
        "the info line is out: {v}"
    );
    let v = get_v("/api/entities/scorer/logs?level=info").await;
    assert_eq!(v["matched"], 3, "{v}");
    let v = get_v("/api/entities/scorer/logs?level=error").await;
    assert_eq!(msgs(&v), vec!["run finished".to_string()], "{v}");

    // Both at once, and nothing matching is an empty answer, not an error.
    let v = get_v("/api/entities/scorer/logs?q=export&level=error").await;
    assert_eq!((v["matched"].as_i64(), msgs(&v).len()), (Some(0), 0), "{v}");
    assert_eq!(
        v["total"], 3,
        "the sentence still knows how many lines were searched"
    );
    let none = v["none"].as_str().unwrap();
    assert!(
        none.starts_with("No line in the 15 min before ")
            && none.ends_with(" contains “export” at error. Try 6 h, or All levels."),
        "{none}"
    );
    let v = get_v("/api/entities/scorer/logs?level=warn&win=360").await;
    assert!(
        v["summary"]
            .as_str()
            .unwrap()
            .contains(" lines in the 6 h before "),
        "{v}"
    );
    assert!(
        v["summary"]
            .as_str()
            .unwrap()
            .ends_with(" are at warn or above."),
        "{v}"
    );
    assert!(
        v["none"]
            .as_str()
            .unwrap()
            .ends_with(" is at warn or above. Try All levels."),
        "{v}"
    );

    // No filter: everything, as before.
    let v = get_v("/api/entities/scorer/logs?q=&level=").await;
    assert_eq!(v["matched"], 3, "{v}");
    assert!(
        v["summary"].is_null() && v["none"].is_null(),
        "no filter, no sentence: {v}"
    );

    // A level outside the toggle, or an over-long text, is refused.
    let (status, _) = get(&h, "/api/entities/scorer/logs?level=debug").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let long = "x".repeat(201);
    let (status, _) = get(&h, &format!("/api/entities/scorer/logs?q={long}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// accept: a filter never reads as "no logs" when the store failed: the
/// answer is the error, with no `lines` or `matched` that could read as no match.
#[tokio::test]
async fn entity_logs_api_filtered_backend_error_is_still_an_error() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let vl = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/select/logsql/query"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&vl)
        .await;
    let h = logs_harness(&vl.uri());
    h.db.upsert_entity(
        "scorer",
        "service",
        None,
        "",
        chrono::Utc::now().timestamp(),
    )
    .unwrap();
    let (status, body) = get(&h, "/api/entities/scorer/logs?q=timeout&level=warn").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v["error"].as_str().is_some_and(|e| !e.is_empty()), "{v}");
    assert!(
        v.get("lines").is_none() && v.get("matched").is_none(),
        "{v}"
    );
}

/// the Logs tab carries the search box, labelled, with the four levels.
#[tokio::test]
async fn entity_logs_tab_has_the_search_box() {
    let h = logs_harness("http://127.0.0.1:9");
    h.db.upsert_entity(
        "scorer",
        "service",
        None,
        "",
        chrono::Utc::now().timestamp(),
    )
    .unwrap();
    let (status, body) = get(&h, "/entity/scorer").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<form role="search" id="logSearch">"#),
        "{body}"
    );
    assert!(body.contains(r#"<label for="logQ">Search lines</label>"#));
    for l in [
        r#"data-level="">All"#,
        r#"data-level="error">Error"#,
        r#"data-level="warn">Warn and above"#,
        r#"data-level="info">Info and above"#,
    ] {
        assert!(body.contains(l), "{l}");
    }
}

/// the config with the people door and a token on every TCP route.
fn r192_cfg(require_token: bool) -> config::Config {
    let mut cfg = config::Config {
        public_url: "https://curlew.home.example.net".into(),
        sign_in: Some(config::SignInConfig {
            socket: "/run/curlew/web.sock".into(),
            user: "alice".into(),
            url: "https://curlew.home.example.net".into(),
        }),
        ..Default::default()
    };
    cfg.agents.require_token = require_token;
    cfg.events.deploy_token = "deploy-secret".into();
    cfg
}

fn with_bearer(uri: &str, bearer: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().uri(uri).header("host", "localhost");
    if let Some(t) = bearer {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Body::empty()).unwrap()
}

/// with require_token, a TCP read without an agent bearer is 401
/// and with one 200; /healthz and /events/deploy (its own token) need none;
/// a revoked token is 401 and audited; the notification ack is not exempt,
/// and its 401 comes before the token is consumed.
#[tokio::test]
async fn require_token_gates_every_tcp_route_but_the_exempt_ones() {
    // The deploy event below is written under data_dir: never the default ./data.
    let dir = tmp::TmpDir::new("r192");
    let h = harness_cfg(config::Config {
        data_dir: dir.path().to_path_buf(),
        ..r192_cfg(true)
    });
    let now = chrono::Utc::now().timestamp();
    let (token, prefix, hash) = agents::new_token();
    let id =
        h.db.agent_token_add("shop", &prefix, &hash, 60, "test", now, None, "*")
            .unwrap();

    for uri in ["/alerts", "/api/snapshot", "/entity/e1", "/assets/app.css"] {
        let (s, _) = oneshot_status_body(&h, with_bearer(uri, None)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{uri}");
        let (s, _) = oneshot_status_body(&h, with_bearer(uri, Some("cwa_wrong"))).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{uri}");
    }
    let (s, _) = oneshot_status_body(&h, with_bearer("/alerts", Some(&token))).await;
    assert_eq!(s, StatusCode::OK);
    // the pages span the fleet, so a token scoped to some entities opens none of them.
    let (scoped, prefix2, hash2) = agents::new_token();
    h.db.agent_token_add(
        "deployer", &prefix2, &hash2, 60, "test", now, None, "deployer",
    )
    .unwrap();
    for uri in ["/alerts", "/api/snapshot", "/entity/deployer"] {
        let (s, _) = oneshot_status_body(&h, with_bearer(uri, Some(&scoped))).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{uri}");
    }
    let (s, _) = oneshot_status_body(&h, with_bearer("/metrics", Some(&scoped))).await;
    assert_eq!(s, StatusCode::OK, "Curlew's own counters");

    let (s, body) = oneshot_status_body(&h, with_bearer("/healthz", None)).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let req = Request::builder()
        .method("POST")
        .uri("/events/deploy")
        .header("host", "localhost")
        .header("authorization", "Bearer deploy-secret")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"entity":"web1"}"#))
        .unwrap();
    let (s, body) = oneshot_status_body(&h, req).await;
    assert!(s.is_success(), "{s} {body}");

    // The ack link: 401 without a bearer, and the token survives it.
    let uri = minted_link(&h).await;
    let mut req = req_peer(&uri, "10.1.0.20".parse().unwrap(), None);
    req.headers_mut().remove("authorization");
    let (s, _) = oneshot_status_body(&h, req).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(h.db.load_alert_states().unwrap()[0].state, "firing");

    h.db.agent_token_revoke(&prefix, now).unwrap();
    let (s, _) = oneshot_status_body(&h, with_bearer("/alerts", Some(&token))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let row =
        h.db.agent_token_list(now)
            .unwrap()
            .into_iter()
            .find(|t| t.id == id)
            .unwrap();
    assert_eq!(row.calls_24h, 1, "the denial is audited");
}

/// without require_token, [sign_in] keeps today's open reads.
#[tokio::test]
async fn without_require_token_reads_stay_open() {
    let h = harness_cfg(r192_cfg(false));
    let (s, _) = oneshot_status_body(&h, with_bearer("/alerts", None)).await;
    assert_eq!(s, StatusCode::OK);
}

/// on the sign-in socket the ack link checks `Remote-User`
/// (there is no TCP peer); none, or the wrong one, is 403 and keeps the token.
#[tokio::test]
async fn socket_ack_needs_the_signed_in_user() {
    let h = harness_cfg(r192_cfg(true));
    let uri = minted_link(&h).await;
    let cfg = Arc::new(r192_cfg(true));
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&h.db)));
    let socket = AppState::new(cfg, Arc::clone(&h.db), Arc::clone(&h.cache), pushover)
        .on_sign_in()
        .app();
    let ack = |users: &[&str]| {
        let mut b = Request::builder().uri(&uri).header("host", "localhost");
        for u in users {
            b = b.header("remote-user", *u);
        }
        socket.clone().oneshot(b.body(Body::empty()).unwrap())
    };
    for users in [&[][..], &["mallory"], &["alice", "alice"]] {
        let resp = ack(users).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{users:?}");
    }
    assert_eq!(h.db.load_alert_states().unwrap()[0].state, "firing");
    let resp = ack(&["alice"]).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        resp.headers().get("location").unwrap(),
        "/entity/e1?land=r1"
    );
    assert_eq!(h.db.load_alert_states().unwrap()[0].state, "acked");
}

// S2 (the owner approved the mock, 1 Dec): behind [sign_in] the link's
// token is in the fragment, which never reaches Curlew. The bare GET sends the
// browser to the entity page, whose form posts the token once.
#[tokio::test]
async fn fragment_link_acks_once_through_the_entity_page() {
    let h = harness_cfg(r192_cfg(false));
    minted_link(&h).await; // the firing alert r1/e1
                           // The link goes to the sign-in door, whatever public_url says.
    let cfg = Arc::new(config::Config {
        public_url: "http://10.0.0.10:8787".into(),
        ..r192_cfg(false)
    });
    let p = pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&h.db));
    let link = p.mint_ack_link("r1", "e1").unwrap();
    let (path, tok) = link.split_once('#').unwrap();
    assert_eq!(path, "https://curlew.home.example.net/alerts/r1/e1/ack");
    let tok = tok.strip_prefix("token=").unwrap().to_string();
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&h.db)));
    let socket = AppState::new(cfg, Arc::clone(&h.db), Arc::clone(&h.cache), pushover)
        .on_sign_in()
        .app();
    let req = |method: &str, uri: &str, body: String| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("remote-user", "alice")
            .header("sec-fetch-site", "same-origin")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap()
    };
    let send = |r| socket.clone().oneshot(r);
    let location = |resp: &axum::response::Response| {
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        resp.headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    };
    let state = || h.db.load_alert_states().unwrap()[0].state.clone();

    let resp = send(req("GET", "/alerts/r1/e1/ack", String::new()))
        .await
        .unwrap();
    assert_eq!(location(&resp), "/entity/e1?ack=r1");
    assert_eq!(state(), "firing", "the bare GET acks nothing");

    let resp = send(req("GET", "/entity/e1?ack=r1", String::new()))
        .await
        .unwrap();
    let page = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        page.contains(r#"<form id="ackf" hidden method="post" action="/alerts/r1/e1/ack""#),
        "{page}"
    );
    assert!(page.contains(r#"data-fail="/entity/e1?ackfail=r1""#));

    let wrong = format!("token={}", "0".repeat(32));
    let resp = send(req("POST", "/alerts/r1/e1/ack", wrong)).await.unwrap();
    assert_eq!(location(&resp), "/entity/e1?ackfail=r1");
    assert_eq!(state(), "firing");

    let resp = send(req("POST", "/alerts/r1/e1/ack", format!("token={tok}")))
        .await
        .unwrap();
    assert_eq!(location(&resp), "/entity/e1?land=r1");
    assert_eq!(state(), "acked");
    let resp = send(req("POST", "/alerts/r1/e1/ack", format!("token={tok}")))
        .await
        .unwrap();
    assert_eq!(
        location(&resp),
        "/entity/e1?ackfail=r1",
        "a token works once"
    );

    let resp = send(req("GET", "/entity/e1?ackfail=r1", String::new()))
        .await
        .unwrap();
    let page = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(page.contains("link didn&#39;t acknowledge it"), "{page}");
    assert!(page.contains("A link works once, for 5 minutes"));
}

// DG round (1 Dec), must-fix 1: `?ack=` must never steer the page's
// auto-posting form at another write (unack, silence remove, panel hide). The
// form renders only for an alert Curlew knows on that entity; a bare GET for
// any other path goes to /alerts as before.
#[tokio::test]
async fn ack_form_only_targets_a_known_alert() {
    let h = harness_cfg(r192_cfg(false));
    minted_link(&h).await; // the firing alert r1/e1
    let cfg = Arc::new(r192_cfg(false));
    let pushover = Arc::new(pushover::Pushover::new(Arc::clone(&cfg), Arc::clone(&h.db)));
    let socket = AppState::new(cfg, Arc::clone(&h.db), Arc::clone(&h.cache), pushover)
        .on_sign_in()
        .app();
    let get = |uri: &str| {
        socket.clone().oneshot(
            Request::builder()
                .uri(uri)
                .header("host", "localhost")
                .header("remote-user", "alice")
                .body(Body::empty())
                .unwrap(),
        )
    };
    for ack in [
        "r1%2Fe1%2Funack%3F",
        "..%2F..%2Fsilences%2F7%2Fremove%3F",
        "..%2F..%2Fapi%2Fpanels%2Fcpu%2Fhide%3F",
        "r2",
    ] {
        let resp = get(&format!("/entity/e1?ack={ack}")).await.unwrap();
        let page = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!page.contains(r#"id="ackf""#), "{ack}: {page}");
    }
    for path in [
        "/alerts/r1%2Fe1%2Funack%3F/e1/ack",
        "/alerts/r1/e1%0d%0aX:1/ack",
    ] {
        let resp = get(path).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{path}");
        assert_eq!(resp.headers().get("location").unwrap(), "/alerts", "{path}");
    }
    let resp = get("/alerts/r1/e1/ack").await.unwrap();
    assert_eq!(resp.headers().get("location").unwrap(), "/entity/e1?ack=r1");
}

// before require_token, each new reader of `bind` (caller, route, bearer or not) is
// logged once, for the operator to check against its owners.
#[tokio::test]
async fn each_new_bind_reader_is_logged_once() {
    #[derive(Clone, Default)]
    struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = Buf::default();
    let w = buf.clone();
    // Global, not per-thread: under `cargo test` the other tests' threads have no subscriber, and a
    // thread-local default loses to the process's cached "nothing listens" for this callsite.
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(move || w.clone())
            .with_ansi(false)
            .finish(),
    )
    .unwrap();
    let h = harness();
    let peer: std::net::IpAddr = "10.9.0.77".parse().unwrap();
    for _ in 0..2 {
        oneshot_status_body(&h, req_peer("/entity/e1", peer, None)).await;
    }
    let mut req = req_peer("/entity/e2", peer, None);
    req.headers_mut()
        .insert("authorization", "Bearer cwa_x".parse().unwrap());
    oneshot_status_body(&h, req).await;
    // a live token is named on /metrics, so a bind can wait for proof the caller's token is good.
    let (token, prefix, hash) = agents::new_token();
    let now = chrono::Utc::now().timestamp();
    h.db.agent_token_add("db1-heartbeat", &prefix, &hash, 60, "test", now, None, "")
        .unwrap();
    let mut req = req_peer("/metrics", peer, None);
    req.headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    oneshot_status_body(&h, req).await;
    let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<_> = out
        .lines()
        .filter(|l| l.contains("bind reader") && l.contains("10.9.0.77"))
        .collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert!(
        lines[0].contains("route=/entity/{name}")
            && lines[0].contains("bearer=false")
            && lines[0].contains("token=-"),
        "{out}"
    );
    assert!(
        lines[1].contains("bearer=true") && lines[1].contains("token=invalid"),
        "{out}"
    );
    assert!(
        lines[2].contains("route=/metrics") && lines[2].contains("token=db1-heartbeat"),
        "{out}"
    );
}

/// the kit's app list is the deployment's file. Unset, no tag and a 404, so the kit hides the menu; set, the
/// page loads /theme/apps.js before the kit's script, which serves the file as it is now.
#[tokio::test]
async fn kit_apps_served_only_when_set() {
    let h = harness_kit(config::Config::default());
    publish_empty_fleet(&h.cache);
    let (_, body) = get(&h, "/").await;
    assert!(!body.contains("/theme/apps.js"), "{body}");
    assert_eq!(get(&h, "/theme/apps.js").await.0, StatusCode::NOT_FOUND);

    let dir = tmp::TmpDir::new("web-kit-apps");
    let list = dir.join("apps.js");
    std::fs::write(&list, "window.APPS = [1];\n").unwrap();
    let mut cfg = config::Config::default();
    cfg.ui.apps = Some(list.clone());
    let h = harness_kit(cfg);
    publish_empty_fleet(&h.cache);
    let (_, body) = get(&h, "/").await;
    let apps = body
        .find(r#"<script src="/theme/apps.js" defer></script>"#)
        .expect("tag");
    assert!(apps < body.find("/theme/kit.js?v=").unwrap(), "{body}");
    std::fs::write(&list, "window.APPS = [2];\n").unwrap();
    assert_eq!(
        get(&h, "/theme/apps.js").await,
        (StatusCode::OK, "window.APPS = [2];\n".to_string())
    );
}

/// another host (build1) pushes its capture records with its own token. Curlew keeps only a checked
/// record of a unit listed for that host, and its alerts then carry it as mon1's own records do.
#[tokio::test]
async fn pushed_unit_records_are_checked_then_kept_for_their_host() {
    let dir = tmp::TmpDir::new("push");
    let token = "cup_build1_test_token";
    let mut cfg = config::Config {
        data_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    cfg.units
        .push_tokens
        .insert("build1".into(), agents::hash(token));
    cfg.services =
        vec![toml::from_str("name = \"shop\"\n[units]\nmatch = [\"mi-*.service\"]\n").unwrap()];
    let h = harness_cfg(cfg);
    let now = chrono::Utc::now().timestamp();
    h.db.upsert_entity("shop", "service", Some("build1"), "", now)
        .unwrap();
    let rec = |unit: &str, host: &str, line: &str| {
        serde_json::json!({"v": 1, "host": host, "unit": unit, "invocation": "0123456789abcdef0123456789abcdef",
            "failed_at": now, "result": "exit-code", "lines": [line], "redacted": 0, "lossy": 0})
        .to_string()
    };
    let good = rec(
        "mi-tests.service",
        "build1",
        "2026-12-14T10:02:40Z <3> mi-tests: failed, password=hunter2",
    );
    let bearer = format!("Bearer {token}");
    let post = |auth: Option<String>, body: String| {
        let app = h.app.clone();
        async move { post_json(&app, "/units/capture", auth.as_deref(), &body).await }
    };
    assert_eq!(post(None, good.clone()).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        post(Some("Bearer wrong".into()), good.clone()).await.0,
        StatusCode::UNAUTHORIZED
    );
    for (bad, why) in [
        (
            rec("mi-tests.service", "mon1", "2026-12-14T10:02:40Z <3> x"),
            "host",
        ),
        (
            rec("other.service", "build1", "2026-12-14T10:02:40Z <3> x"),
            "listed",
        ),
        (
            rec("mi-tests.service", "build1", "no time or priority"),
            "line",
        ),
    ] {
        let (status, body) = post(Some(bearer.clone()), bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {body}");
    }
    assert_eq!(
        post(Some(bearer.clone()), "x".repeat(80 * 1024)).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let (status, body) = post(Some(bearer.clone()), good.clone()).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "kept"));
    assert_eq!(post(Some(bearer), good).await.1, "already have as new");
    // Kept under data_dir for build1, redacted again on the way in.
    let kept =
        std::fs::read_to_string(dir.join("unit-capture/build1/mi\\x2dtests.service.json")).unwrap();
    assert!(!kept.contains("hunter2"), "{kept}");
    h.db.insert_alert_event(
        now,
        "units",
        "shop",
        "firing",
        "shop: mi-tests.service failed",
        "",
        None,
        None,
    )
    .unwrap();
    let (_, body) = get(&h, "/api/alert-events?after=0").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["events"][0]["journal"],
        serde_json::json!({"lines": 1, "redacted": 1}),
        "{body}"
    );
}

/// with require_token on, the push route still takes its own token, not an agent's.
#[tokio::test]
async fn the_push_route_is_outside_the_agent_token_gate() {
    let dir = tmp::TmpDir::new("push-gate");
    let mut cfg = r192_cfg(true);
    cfg.data_dir = dir.path().to_path_buf();
    cfg.units
        .push_tokens
        .insert("build1".into(), agents::hash("cup_gate_test"));
    let h = harness_cfg(cfg);
    let now = chrono::Utc::now().timestamp();
    let rec = serde_json::json!({"v": 1, "host": "build1", "unit": "unit-capture-selftest.service",
        "invocation": "0123456789abcdef0123456789abcdef", "failed_at": now,
        "lines": ["? <6> unit-capture self-test: failing on purpose"]})
    .to_string();
    let (status, body) =
        post_json(&h.app, "/units/capture", Some("Bearer cup_gate_test"), &rec).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "kept"));
}
