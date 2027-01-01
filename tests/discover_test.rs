// Integration tests for entity discovery: /api/v1/series label sets ->
// entities, no-op refresh on an unchanged set, stale marking after the
// grace. Discovery uses the series endpoint because it honours the
// start/end window exactly (the label-values endpoint's window is only
// approximate, as the real-Prometheus job shows).
#[path = "mods/config.rs"]
mod config;
#[path = "mods/db.rs"]
mod db;
#[path = "mods/discover.rs"]
mod discover;
#[path = "mods/prom.rs"]
mod prom;
#[path = "common/tmp.rs"]
mod tmp;

use std::sync::Arc;

use config::Config;
use db::Db;
use discover::Discovery;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn series_ok(data: Vec<serde_json::Value>) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(serde_json::json!({ "status": "success", "data": data }))
}

/// Mount the two discovery series mocks: service label sets for
/// {service=~".+"} and node-job label sets for {job="node"}. Each
/// service's series carry the first instance as its own instance label.
async fn mount_series(server: &MockServer, services: &[&str], instances: &[&str]) {
    let first_inst = instances.first().copied().unwrap_or("10.0.0.5:8080");
    let svc_sets: Vec<serde_json::Value> = services
        .iter()
        .map(|s| serde_json::json!({"__name__": "http_server_request_duration_seconds_count", "service": s, "instance": first_inst}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(svc_sets))
        .mount(server)
        .await;
    let host_sets: Vec<serde_json::Value> = instances
        .iter()
        .map(|i| serde_json::json!({"__name__": "up", "job": "node", "instance": i}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(series_ok(host_sets))
        .mount(server)
        .await;
}

async fn setup(
    tag: &str,
    services: &[&str],
    instances: &[&str],
) -> (MockServer, tmp::TmpDir, Arc<Db>, Discovery) {
    let server = MockServer::start().await;
    mount_series(&server, services, instances).await;

    // TmpDir is returned so it outlives the db file it holds.
    let dir = tmp::TmpDir::new(&format!("disc-{}", tag));
    let p = dir.join("disc.db");
    let db = Arc::new(Db::open(&p).unwrap());

    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    let disc = Discovery::new(&cfg, Arc::clone(&db));
    (server, dir, db, disc)
}

#[tokio::test]
async fn discovery_maps_series_to_entities() {
    let (_s, _dir, db, disc) =
        setup("map", &["web", "api"], &["web-1:9090", "web1:9100", "solo"]).await;
    let views = disc.refresh().await.unwrap();

    let names: Vec<(String, String)> = views
        .iter()
        .map(|v| (v.name.clone(), v.kind.clone()))
        .collect();
    // services: web, api; hosts: web-1, web1, solo (port stripped)
    assert!(names.contains(&("web".into(), "service".into())));
    assert!(names.contains(&("api".into(), "service".into())));
    assert!(names.contains(&("web-1".into(), "host".into())));
    assert!(names.contains(&("web1".into(), "host".into())));
    assert!(names.contains(&("solo".into(), "host".into())));
    assert_eq!(names.len(), 5);
    assert!(views.iter().all(|v| v.status == "ok"));
    assert_eq!(db.list_entities().unwrap().len(), 5);
}

#[tokio::test]
async fn unchanged_set_is_a_noop() {
    let (_s, _dir, db, disc) = setup("noop", &["web"], &["web1:9100"]).await;
    let first = disc.refresh().await.unwrap();
    let a = db.list_entities().unwrap();
    let first_seen_a = a.iter().map(|e| e.first_seen).collect::<Vec<_>>();

    let second = disc.refresh().await.unwrap();
    assert_eq!(first.len(), second.len());

    let b = db.list_entities().unwrap();
    assert_eq!(a.len(), b.len());
    // first_seen is stable across refreshes
    let first_seen_b = b.iter().map(|e| e.first_seen).collect::<Vec<_>>();
    assert_eq!(first_seen_a, first_seen_b);
    // last_seen is touched on every pass
    for (x, y) in a.iter().zip(b.iter()) {
        assert!(y.last_seen >= x.last_seen, "{}", x.name);
    }
}

#[tokio::test]
async fn unseen_entity_marked_stale_after_grace() {
    // Fresh entity is NOT stale immediately (within the grace period).
    let (_s, _dir, db, disc) = setup("stale", &["web"], &["web1:9100"]).await;
    disc.refresh().await.unwrap();
    assert!(db
        .list_entities()
        .unwrap()
        .iter()
        .all(|e| e.status != "stale"));

    // Simulate the entities vanishing from the backend. Marking stale
    // requires last_seen older than the grace (default 10m), so backdate
    // last_seen via upsert_entity (first_seen is preserved on conflict).
    let now = chrono::Utc::now().timestamp();
    for e in db.list_entities().unwrap() {
        db.upsert_entity(&e.name, &e.kind, None, "", now - 24 * 3600)
            .unwrap();
    }
    let s2 = MockServer::start().await;
    mount_series(&s2, &[], &[]).await;
    let mut cfg2 = Config::default();
    cfg2.backends.metrics = s2.uri();
    let disc2 = Discovery::new(&cfg2, Arc::clone(&db));
    disc2.refresh().await.unwrap();

    let list = db.list_entities().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().all(|e| e.status == "stale"));
}

#[tokio::test]
async fn discovery_sends_time_bounded_window() {
    // Discovery must bound the series call to
    // [now - stale_grace, now]; unbounded returns everything in retention.
    let (server, _dir, _db, disc) = setup("window", &["web"], &["web1:9100"]).await;
    disc.refresh().await.unwrap();

    let reqs = server.received_requests().await.unwrap();
    let series_reqs: Vec<_> = reqs
        .iter()
        .filter(|r| r.url.path() == "/api/v1/series")
        .collect();
    // one service-inventory query + one per host job
    assert_eq!(series_reqs.len(), 2);
    for r in &series_reqs {
        let q = r.url.query().unwrap_or("");
        assert!(q.contains("start="), "no start on {}?{q}", r.url.path());
        assert!(q.contains("end="), "no end on {}?{q}", r.url.path());
    }
    // Hosts only from the configured jobs; the service
    // inventory from the service label.
    let matchers: std::collections::HashSet<String> = series_reqs
        .iter()
        .filter_map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "match[]")
                .map(|(_, v)| v.to_string())
        })
        .collect();
    assert!(
        matchers.contains("{job=\"node\"}"),
        "no host-job selector: {matchers:?}"
    );
    assert!(
        matchers.contains("{service=~\".+\"}"),
        "no service selector: {matchers:?}"
    );
}

#[tokio::test]
async fn entity_dropped_from_window_goes_stale() {
    // The D2 regression: a backend that honours the discovery window. The
    // windowed call returns only live hosts; an unbounded call returns the
    // whole retention window (live + retired). If discovery regressed to an
    // unbounded call, oldbox would count as seen and never go stale.
    let dir = tmp::TmpDir::new("disc-dropped");
    let p = dir.join("dropped.db");
    let db = Arc::new(Db::open(&p).unwrap());
    let now = chrono::Utc::now().timestamp();
    db.upsert_entity("web1", "host", None, "", now).unwrap();
    db.upsert_entity("oldbox", "host", None, "", now).unwrap();
    // backdate both past the default 10 m grace
    for n in ["web1", "oldbox"] {
        db.upsert_entity(n, "host", None, "", now - 24 * 3600)
            .unwrap();
    }

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(vec![]))
        .mount(&server)
        .await;
    // unbounded (no start) node-job list = the whole retention window
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .and(query_param_is_missing("start"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "up", "job": "node", "instance": "web1:9100"}),
            serde_json::json!({"__name__": "up", "job": "node", "instance": "oldbox:9100"}),
        ]))
        .mount(&server)
        .await;
    // windowed node-job list = the live hosts only
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "up", "job": "node", "instance": "web1:9100"}),
        ]))
        .mount(&server)
        .await;

    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    let disc = Discovery::new(&cfg, Arc::clone(&db));
    disc.refresh().await.unwrap();

    let status = |n: &str| {
        db.list_entities()
            .unwrap()
            .iter()
            .find(|e| e.name == n)
            .unwrap()
            .status
            .clone()
    };
    assert_eq!(
        status("web1"),
        "ok",
        "seen in the window: last_seen refreshed"
    );
    assert_eq!(
        status("oldbox"),
        "stale",
        "dropped from the window past the grace"
    );
}

#[tokio::test]
async fn service_instance_is_not_a_host() {
    // Only instances of the configured host jobs become
    // hosts. A service's series carry their own instance (scorer-box:8080
    // here) — it must not appear as a host entity.
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "http_server_request_duration_seconds_count", "service": "scorer", "instance": "scorer-box:8080"}),
        ]))
        .mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "up", "job": "node", "instance": "db1:9100"}),
        ]))
        .mount(&server)
        .await;

    let dir = tmp::TmpDir::new("disc-selfscrape");
    let p = dir.join("self.db");
    let db = Arc::new(Db::open(&p).unwrap());
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    let disc = Discovery::new(&cfg, Arc::clone(&db));
    disc.refresh().await.unwrap();

    let names: Vec<String> = db
        .list_entities()
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(
        names,
        vec!["db1", "scorer"],
        "no host from the service's own instance"
    );
}

#[tokio::test]
async fn ip_instance_resolves_via_node_uname_info() {
    // An IP-addressed node target takes its name from
    // node_uname_info{nodename}, not the IP.
    let server = MockServer::start().await;
    mount_series(&server, &[], &["10.0.0.5:9100"]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "node_uname_info{instance=~\"10.0.0.5:[0-9]+\"}"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [
                { "metric": { "instance": "10.0.0.5:9100", "nodename": "db1" }, "value": [1700000000, "1"] }
            ] }
        })))
        .mount(&server)
        .await;

    let dir = tmp::TmpDir::new("disc-uname");
    let p = dir.join("uname.db");
    let db = Arc::new(Db::open(&p).unwrap());
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    let disc = Discovery::new(&cfg, Arc::clone(&db));
    disc.refresh().await.unwrap();

    let names: Vec<String> = db
        .list_entities()
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, vec!["db1"], "IP resolved to its nodename");
}

#[tokio::test]
async fn service_host_comes_from_own_series() {
    // "scorer on db1" — the service's host is the
    // instance head on its own series, not from the host inventory.
    let server = MockServer::start().await;
    // the service's own series live on db1:8080
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "http_server_request_duration_seconds_count", "service": "scorer", "instance": "db1:8080"}),
        ]))
        .mount(&server)
        .await;
    // the node job sees db1 on its exporter port
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "up", "job": "node", "instance": "db1:9100"}),
        ]))
        .mount(&server)
        .await;

    let dir = tmp::TmpDir::new("disc-svchost");
    let p = dir.join("svchost.db");
    let db = Arc::new(Db::open(&p).unwrap());
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    let disc = Discovery::new(&cfg, Arc::clone(&db));
    disc.refresh().await.unwrap();

    let svc = db
        .list_entities()
        .unwrap()
        .into_iter()
        .find(|e| e.name == "scorer")
        .unwrap();
    assert_eq!(svc.kind, "service");
    assert_eq!(
        svc.host.as_deref(),
        Some("db1"),
        "breadcrumb 'scorer on db1'"
    );
    let host = db
        .list_entities()
        .unwrap()
        .into_iter()
        .find(|e| e.name == "db1")
        .unwrap();
    assert_eq!(host.kind, "host");
}

// a Prometheus that scrapes its own node_exporter as localhost:9100
// labels it host="web1"; with host_label set, that is the host's name, and a
// relayed service riding on another host's node job belongs to that host.
#[tokio::test]
async fn host_label_names_hosts_and_owners() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(vec![serde_json::json!(
            {"__name__": "mi_daemon_up", "service": "shop", "instance": "db1:9100", "host": "db1", "job": "node"})]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "up", "job": "node", "instance": "localhost:9100", "host": "web1"}),
            serde_json::json!({"__name__": "up", "job": "node", "instance": "db1:9100", "host": "db1"}),
        ]))
        .mount(&server)
        .await;
    let dir = tmp::TmpDir::new("disc-hl");
    let db = Arc::new(Db::open(&dir.join("d.db")).unwrap());
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.discovery.host_label = Some("host".into());
    let d = Discovery::new(&cfg, Arc::clone(&db));
    d.refresh().await.unwrap();
    let mut names: Vec<(String, String, Option<String>)> = db
        .list_entities()
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.kind, e.host))
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            ("db1".into(), "host".into(), None),
            ("shop".into(), "service".into(), Some("db1".into())),
            ("web1".into(), "host".into(), None),
        ],
        "no host named localhost"
    );
}

#[test]
fn instance_head_strips_the_port() {
    assert_eq!(discover::instance_head("web1:9100"), "web1");
    assert_eq!(discover::instance_head("localhost"), "localhost");
    assert_eq!(discover::instance_head("10.0.0.5:9100"), "10.0.0.5");
    assert_eq!(discover::instance_head(""), "");
}

#[test]
fn instance_head_strips_ipv6_brackets() {
    assert_eq!(discover::instance_head("[::1]:9100"), "::1");
    assert_eq!(discover::instance_head("[2001:db8::5]:80"), "2001:db8::5");
}

#[tokio::test]
async fn resolve_hostname_passthrough_and_ip_fallbacks() {
    use prom::PromClient;
    // a hostname is used as-is (no query)
    let server = MockServer::start().await;
    let c = PromClient::new(&server.uri(), None);
    assert_eq!(discover::resolve_hostname(&c, "web1").await, "web1");
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        0,
        "no query for a non-IP head"
    );

    // an IP with an empty node_uname_info result keeps the IP
    let empty = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .mount(&empty)
        .await;
    let c2 = PromClient::new(&empty.uri(), None);
    assert_eq!(
        discover::resolve_hostname(&c2, "10.0.0.9").await,
        "10.0.0.9",
        "no rows: the IP is the fallback"
    );

    // an IP whose nodename is empty also falls back to the IP
    let blank = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [
                { "metric": { "nodename": "" }, "value": [1, "1"] }
            ] }
        })))
        .mount(&blank)
        .await;
    let c3 = PromClient::new(&blank.uri(), None);
    assert_eq!(
        discover::resolve_hostname(&c3, "10.0.0.9").await,
        "10.0.0.9"
    );
}

// a service with series on two hosts is placed on both, so each host
// page lists it; its owner stays the first host, as before.
#[tokio::test]
async fn a_service_on_two_hosts_is_placed_on_both() {
    let server = MockServer::start().await;
    let sets = vec![
        serde_json::json!({"__name__": "wiki_msgs_total", "service": "wiki", "instance": "build1:9100"}),
        serde_json::json!({"__name__": "wiki_msgs_total", "service": "wiki", "instance": "web1:9100"}),
    ];
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(sets))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "up", "job": "node", "instance": "build1:9100"}),
            serde_json::json!({"__name__": "up", "job": "node", "instance": "web1:9100"}),
        ]))
        .mount(&server)
        .await;
    let dir = tmp::TmpDir::new("disc-two-hosts");
    let db = Arc::new(Db::open(&dir.join("disc.db")).unwrap());
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    Discovery::new(&cfg, Arc::clone(&db))
        .refresh()
        .await
        .unwrap();

    let grace = cfg.discovery.stale_grace.secs();
    assert_eq!(
        db.services_on("web1", grace).unwrap(),
        vec!["wiki".to_string()]
    );
    assert_eq!(
        db.services_on("build1", grace).unwrap(),
        vec!["wiki".to_string()]
    );
    let e = db
        .list_entities()
        .unwrap()
        .into_iter()
        .find(|e| e.name == "wiki")
        .unwrap();
    assert_eq!(e.host.as_deref(), Some("build1"));
}

/// answers /api/v1/series as Prometheus would for the unit selector
/// discovery sends: the stored node_systemd_unit_state sets whose `name`
/// matches the selector's `name=~` regex (anchored) and `state`.
struct UnitSeries(Vec<serde_json::Value>);

impl wiremock::Respond for UnitSeries {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let sel = req
            .url
            .query_pairs()
            .find(|(k, _)| k == "match[]")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default();
        let label = |key: &str| -> Option<String> {
            let rest = sel.split(key).nth(1)?;
            let body = rest.strip_prefix('"')?;
            let mut out = String::new();
            let mut chars = body.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => out.push(chars.next()?),
                    '"' => return Some(out),
                    c => out.push(c),
                }
            }
            None
        };
        let (Some(re), Some(state)) = (label("name=~"), label("state=")) else {
            return series_ok(vec![]);
        };
        let re = regex::Regex::new(&format!("^(?:{re})$")).unwrap();
        series_ok(
            self.0
                .iter()
                .filter(|s| {
                    re.is_match(s["name"].as_str().unwrap()) && s["state"] == state.as_str()
                })
                .cloned()
                .collect(),
        )
    }
}

fn unit_set(name: &str, instance: &str) -> serde_json::Value {
    serde_json::json!({"__name__": "node_systemd_unit_state", "job": "node", "instance": instance, "name": name, "state": "active"})
}

async fn units_only_setup(
    tag: &str,
    units: Vec<serde_json::Value>,
) -> (MockServer, tmp::TmpDir, Arc<Db>, Discovery) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{service=~\".+\"}"))
        .respond_with(series_ok(vec![]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .and(query_param("match[]", "{job=\"node\"}"))
        .respond_with(series_ok(vec![
            serde_json::json!({"__name__": "up", "job": "node", "instance": "web1:9100"}),
            serde_json::json!({"__name__": "up", "job": "node", "instance": "build1:9100"}),
        ]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .respond_with(UnitSeries(units))
        .mount(&server)
        .await;
    let dir = tmp::TmpDir::new(&format!("disc-uo-{tag}"));
    let db = Arc::new(Db::open(&dir.join("disc.db")).unwrap());
    let mut cfg = Config::default();
    cfg.backends.metrics = server.uri();
    cfg.services = vec![config::ServiceConfig {
        host: Some("web1".into()),
        ..serde_json::from_value(serde_json::json!({
            "name": "pi-hole",
            "units": {"match": ["pihole-FTL.service", "pihole-*.timer"]}
        }))
        .unwrap()
    }];
    let disc = Discovery::new(&cfg, Arc::clone(&db));
    (server, dir, db, disc)
}

// a units-only service is a service on its host while
// its unit reports there, with no series of its own.
#[tokio::test]
async fn a_units_only_service_is_seen_on_its_host() {
    let (_s, _d, db, disc) = units_only_setup(
        "seen",
        vec![
            unit_set("pihole-FTL.service", "web1:9100"),
            unit_set("nginx.service", "web1:9100"),
        ],
    )
    .await;
    disc.refresh().await.unwrap();
    let e = db
        .list_entities()
        .unwrap()
        .into_iter()
        .find(|e| e.name == "pi-hole")
        .expect("pi-hole listed");
    assert_eq!(
        (e.kind.as_str(), e.host.as_deref(), e.status.as_str()),
        ("service", Some("web1"), "ok")
    );
    assert_eq!(
        db.services_on("web1", 600).unwrap(),
        vec!["pi-hole".to_string()]
    );
}

// Its units on another host, or a glob that only nearly matches, do not
// make it seen ("pihole-FTLxservice" would match an unescaped '.').
#[tokio::test]
async fn a_units_only_service_needs_its_unit_on_its_own_host() {
    let (_s, _d, db, disc) = units_only_setup(
        "elsewhere",
        vec![
            unit_set("pihole-FTL.service", "build1:9100"),
            unit_set("pihole-FTLxservice", "web1:9100"),
        ],
    )
    .await;
    disc.refresh().await.unwrap();
    assert!(db
        .list_entities()
        .unwrap()
        .iter()
        .all(|e| e.name != "pi-hole"));
}

// a label value becomes an entity name and reaches PromQL, so a crafted
// one (a textfile writer or a scraped /metrics can set it) is skipped.
#[tokio::test]
async fn crafted_label_values_are_not_entities() {
    let (_s, _dir, db, disc) = setup(
        "crafted",
        &["web", "web\"} or vector(1) #", "a b", &"x".repeat(129)],
        &["web1:9100", "bad$host:9100"],
    )
    .await;
    let views = disc.refresh().await.unwrap();
    let names: Vec<(String, String)> = views
        .iter()
        .map(|v| (v.name.clone(), v.kind.clone()))
        .collect();
    assert_eq!(
        names,
        vec![
            ("web1".into(), "host".into()),
            ("web".into(), "service".into())
        ]
    );
    assert_eq!(
        db.get_entity("web").unwrap().unwrap().host.as_deref(),
        Some("web1")
    );
}

// a service named like a host would make the host a service
// and stop its host alerts; it is skipped, whether the host is seen in this
// pass or only known from an earlier one.
#[tokio::test]
async fn a_service_named_like_a_host_is_skipped() {
    let (_s, _dir, db, disc) = setup("svc-host", &["web1", "web", "db1"], &["web1:9100"]).await;
    db.upsert_entity("db1", "host", None, "", 1).unwrap();
    disc.refresh().await.unwrap();
    assert_eq!(db.get_entity("web1").unwrap().unwrap().kind, "host");
    assert_eq!(db.get_entity("db1").unwrap().unwrap().kind, "host");
    assert_eq!(db.get_entity("web").unwrap().unwrap().kind, "service");
}
