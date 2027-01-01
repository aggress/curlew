use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, Query, RawQuery, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{get, post, post_service};
use axum::{Extension, Form, Router};
use serde::Deserialize;
use tera::Tera;

use crate::agents;
use crate::alert;
use crate::cache::{BackendStatus, Cache};
use crate::config::Config;
use crate::db::{AlertState, Db};
use crate::prom::PromClient;
use crate::pushover::Pushover;

/// Application state shared by all handlers.
#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub db: Arc<Db>,
    pub cache: Arc<Cache>,
    pub pushover: Arc<Pushover>,
    /// direct backend access for the out-of-cache series endpoint.
    pub prom: Arc<PromClient>,
    /// sliding-window rate limit for that endpoint (requests per 60 s).
    series_limiter: Arc<std::sync::Mutex<std::collections::VecDeque<std::time::Instant>>>,
    /// the logs stores, each with its HTTP client.
    pub logs: Arc<crate::logs::Stores>,
    /// /api/v1/metadata, cached for 10 min (fetched when the picker opens).
    metadata: Arc<
        std::sync::Mutex<
            Option<(
                i64,
                Arc<std::collections::HashMap<String, crate::prom::MetricMeta>>,
            )>,
        >,
    >,
    /// the per-token MCP query budget. the first
    /// three tools run no backend queries and deliberately skip
    /// `take_budget`; the querying tools consume it.
    #[allow(dead_code)] // the querying tools consume it
    pub mcp_budget: Arc<crate::mcp::Budget>,
    /// Feeds composed at a past cursor (see
    /// `feed_at_cached`). Per state, so two apps in one process never share it.
    #[allow(clippy::type_complexity)]
    feed_at_cache:
        Arc<std::sync::Mutex<std::collections::HashMap<(i64, i64), Vec<crate::cache::FeedItem>>>>,
    // Shared: AppState is cloned per route layer and per request (5 Dec 2026: a by-value Tera was ~80 MB).
    tera: Arc<Tera>,
    /// this app serves the `[sign_in]` socket, not `bind`.
    on_sign_in: bool,
    /// `[ui] theme_dir`'s kit; None serves the built-in look.
    kit: Option<Arc<crate::theme::KitSource>>,
}

impl AppState {
    /// the store holding this entity's lines: its host's, else that of another host its series are on
    /// (wiki is placed on build1, its server ships from mon1).
    pub fn logs_for(&self, entity: &str) -> Option<&crate::logs::Store> {
        let grace = self.cfg.discovery.stale_grace.secs();
        let others = self.db.hosts_of(entity, grace).unwrap_or_default();
        self.logs.for_hosts(
            crate::capture::host_of(&self.db, entity)
                .iter()
                .chain(&others),
        )
    }

    /// with `[sign_in]` set, log lines are read only after signing in (or through
    /// the bearer MCP), never on `bind`, which has no token.
    fn logs_gated(&self) -> bool {
        self.cfg.sign_in.is_some() && !self.on_sign_in
    }

    /// `logs_for`, unless this app is gated.
    fn logs_open(&self, entity: &str) -> Option<&crate::logs::Store> {
        self.logs_for(entity).filter(|_| !self.logs_gated())
    }

    pub fn new(cfg: Arc<Config>, db: Arc<Db>, cache: Arc<Cache>, pushover: Arc<Pushover>) -> Self {
        // .html names make Tera autoescape the templates as HTML.
        let mut tera = Tera::default();
        // all at once: tera 2 resolves an include when its template is added.
        tera.add_raw_templates([
            ("base.html", include_str!("../templates/base.html")),
            ("home.html", include_str!("../templates/home.html")),
            ("entity.html", include_str!("../templates/entity.html")),
            ("alerts.html", include_str!("../templates/alerts.html")),
            ("catalog.html", include_str!("../templates/catalog.html")),
            // the rail partial (feed + entities), shared by home and
            // entity pages.
            (
                "partials/rail.html",
                include_str!("../templates/partials/rail.html"),
            ),
            (
                "partials/feed_item.html",
                include_str!("../templates/partials/feed_item.html"),
            ),
            (
                "partials/events.html",
                include_str!("../templates/partials/events.html"),
            ),
        ])
        .expect("bundled templates are valid");
        let logs = Arc::new(crate::logs::Stores::new(
            &cfg.backends,
            std::time::Duration::from_secs(10),
        ));
        let prom = Arc::new(PromClient::new(
            &cfg.backends.metrics,
            cfg.backends.metrics_auth.clone(),
        ));
        Self {
            cfg,
            db,
            cache,
            pushover,
            prom,
            series_limiter: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            // 10 s ceiling: the logs endpoint must not hold a handler task
            // open when the backend hangs.
            logs,
            metadata: Arc::new(std::sync::Mutex::new(None)),
            mcp_budget: Arc::new(crate::mcp::Budget::default()),
            feed_at_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            tera: Arc::new(tera),
            on_sign_in: false,
            kit: None,
        }
    }

    /// the kit to serve now (theme_dir is looked at again on each call).
    fn kit(&self) -> Option<Arc<crate::theme::Kit>> {
        self.kit.as_ref().map(|k| k.kit())
    }

    pub fn with_kit(mut self, kit: Option<crate::theme::KitSource>) -> Self {
        self.kit = kit.map(Arc::new);
        self
    }

    /// the same state (token store, caches) for the `[sign_in]` socket's app.
    pub fn on_sign_in(mut self) -> Self {
        self.on_sign_in = true;
        self
    }

    pub fn app(self) -> Router {
        let gate = axum::middleware::from_fn_with_state(self.clone(), write_gate);
        let r = Router::new()
            .route("/", get(home))
            .route("/entity/{name}", get(entity_page))
            .route("/entity/{name}/series", get(entity_series))
            // The canonical path; same handler.
            .route("/api/entities/{name}/series", get(entity_series))
            // entity logs over the VictoriaLogs backend (DESIGN §5).
            .route("/api/entities/{name}/logs", get(entity_logs))
            .route("/metrics", get(metrics))
            .route("/alerts", get(alerts_page))
            // the feed section alone, at a cursor (`?at=`), for the scrubber.
            .route("/feed", get(feed_fragment))
            .route(
                "/alerts/{rule_id}/{entity}/ack",
                // the gate wraps only the POST: the Pushover token ack stays on `bind`
                post(ack).route_layer(gate.clone()).get(token_ack),
            )
            .route(
                "/alerts/{rule_id}/{entity}/unack",
                post(unack).route_layer(gate.clone()),
            )
            .route("/silences", post(silence_create).route_layer(gate.clone()))
            .route(
                "/silences/{id}/remove",
                post(silence_remove).route_layer(gate.clone()),
            )
            .route("/events/deploy", post(post_deploy))
            // another host's capture records; its own token, at most 72 KB.
            .route(
                "/units/capture",
                post(post_unit_capture).layer(axum::extract::DefaultBodyLimit::max(72 * 1024)),
            )
            .route("/api/snapshot", get(snapshot_api))
            // read-only alert history window (Grafana side-by-side), mesh-only like the snapshot (D3).
            .route("/api/alert-events", get(alert_events_api))
            // the metric picker, pins, hides, catalog.
            .route("/api/entities/{name}/metrics", get(picker_metrics))
            .route("/api/entities/{name}/preview", get(picker_preview))
            .route("/api/pins", post(pin_create).route_layer(gate.clone()))
            .route(
                "/api/pins/{id}/{action}",
                post(pin_action).route_layer(gate.clone()),
            )
            .route(
                "/api/panels/{panel}/{action}",
                post(panel_visibility).route_layer(gate),
            )
            .route("/catalog", get(catalog_page))
            // the MCP endpoint — stateless Streamable
            // HTTP behind the Bearer-token + mesh/LAN gate.
            .route(
                "/mcp",
                post_service(crate::mcp::service(self.clone()))
                    .layer(axum::middleware::from_fn_with_state(self.clone(), mcp_auth)),
            )
            .route("/healthz", get(healthz))
            .route("/assets/app.css", get(asset_app_css))
            .route(
                "/assets/plain.css",
                get(|RawQuery(q): RawQuery| async move {
                    static_resp("text/css; charset=utf-8", PLAIN_CSS, q.as_deref())
                }),
            )
            .route("/assets/app.js", get(asset_app_js))
            .route(
                "/assets/theme.js",
                get(|RawQuery(q): RawQuery| async move {
                    static_resp(
                        "text/javascript; charset=utf-8",
                        PLAIN_THEME_JS,
                        q.as_deref(),
                    )
                }),
            )
            .route(
                "/assets/shell.js",
                get(|RawQuery(q): RawQuery| async move {
                    static_resp(
                        "text/javascript; charset=utf-8",
                        PLAIN_SHELL_JS,
                        q.as_deref(),
                    )
                }),
            )
            .route("/assets/favicon.svg", get(asset_favicon))
            .route("/theme/apps.js", get(theme_apps))
            .route("/theme/{file}", get(theme_file))
            .route("/theme/fonts/{name}", get(theme_font))
            .route("/theme/birds/{name}", get(theme_bird))
            .route(
                "/assets/fonts/instrument-sans-latin.woff2",
                get(|| async { static_resp("font/woff2", SANS, None) }),
            )
            .route(
                "/assets/fonts/jetbrains-mono-latin.woff2",
                get(|| async { static_resp("font/woff2", MONO, None) }),
            );
        r.route_layer(axum::middleware::from_fn_with_state(
            self.clone(),
            token_gate,
        ))
        .layer(axum::middleware::map_response(security_headers))
        .with_state(self)
    }
}

/* ---------------- rendering helpers ---------------- */

/// The summary card's headline while alerts are active: a status ("1 alert
/// firing", "2 alerts firing · 1 acknowledged"), not the alert sentence the
/// row below already carries (critique 2026-10-02).
fn alert_status(rows: &[serde_json::Value]) -> String {
    let n = |st: &str| {
        rows.iter()
            .filter(|a| a["state"] == st && a["sev"] != "info")
            .count()
    };
    let (f, a) = (n("firing"), n("acked"));
    let plural = |k: usize, w: &str| {
        if k == 1 {
            format!("1 {w}")
        } else {
            format!("{k} {w}s")
        }
    };
    match (f, a) {
        (0, a) => format!("{} acknowledged", plural(a, "alert")),
        (f, 0) => format!("{} firing", plural(f, "alert")),
        (f, a) => format!("{} firing · {a} acknowledged", plural(f, "alert")),
    }
}

/// The summary headline while a non-info alert is firing or acked. Its
/// tone is the worst firing one's; acked alone is ink.
fn alert_headline(rows: &[serde_json::Value]) -> Option<serde_json::Value> {
    let live = |a: &&serde_json::Value| a["sev"] != "info";
    rows.iter()
        .filter(live)
        .find(|a| a["state"] == "firing" || a["state"] == "acked")?;
    let firing: Vec<_> = rows
        .iter()
        .filter(live)
        .filter(|a| a["state"] == "firing")
        .collect();
    let tone = if firing.iter().any(|a| a["sev"] == "page") {
        "bad"
    } else if firing.is_empty() {
        ""
    } else {
        "warn"
    };
    Some(serde_json::json!({ "text": alert_status(rows), "tone": tone }))
}

/// a host's services section — the rail's rows owned by the
/// host, or with series on it.
fn host_services(
    state: &AppState,
    rows: &[serde_json::Value],
    host: &str,
) -> Vec<serde_json::Value> {
    let also = state
        .db
        .services_on(host, state.cfg.discovery.stale_grace.secs())
        .unwrap_or_else(|e| {
            tracing::warn!(%host, "services_on: {e}");
            Vec::new()
        });
    rows.iter()
        .filter(|r| r["kind"] == "service")
        .filter(|r| {
            r["host"].as_str() == Some(host)
                || r["name"]
                    .as_str()
                    .is_some_and(|n| also.iter().any(|a| a == n))
        })
        .cloned()
        .collect()
}

fn fmt_ago(ts: i64, now: i64) -> String {
    let d = now.saturating_sub(ts);
    if d < 60 {
        format!("{d}s ago")
    } else if d < 3600 {
        format!("{}m ago", d / 60)
    } else if d < 86400 {
        format!("{}h ago", d / 3600)
    } else {
        format!("{}d ago", d / 86400)
    }
}

/// a JSON object's entries in document order. `serde_json::Map`
/// sorts keys (the preserve_order feature is off); the Facts card lists
/// them in the order the service wrote them.
#[derive(Debug, Clone)]
struct OrderedPairs(Vec<(String, serde_json::Value)>);

impl<'de> serde::Deserialize<'de> for OrderedPairs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct V;
        impl<'a> serde::de::Visitor<'a> for V {
            type Value = OrderedPairs;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'a>>(
                self,
                mut map: A,
            ) -> Result<OrderedPairs, A::Error> {
                let mut out = Vec::new();
                while let Some((k, v)) = map.next_entry()? {
                    out.push((k, v));
                }
                Ok(OrderedPairs(out))
            }
        }
        deserializer.deserialize_map(V)
    }
}

/// a fact's value as card text — scalars as text, arrays as
/// "A, B +N more" (first two), nested objects as compact JSON capped at
/// 80 chars. A number under a `*_at` / `*_timestamp` key in the
/// unix-seconds range reads as a time (the page's own time formatter),
/// not digits. The template autoescapes the result: service text is
/// never markup.
fn fact_value(key: &str, v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => {
            // 1e9..4e9 unix seconds is roughly 2001..2096 — a
            // plausible timestamp, not a counter.
            if let Some(ts) = n.as_i64() {
                if (key.ends_with("_at") || key.ends_with("_timestamp"))
                    && (1_000_000_000..=4_000_000_000).contains(&ts)
                {
                    return fmt_ts_full(ts);
                }
            }
            n.to_string()
        }
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => "—".into(),
        serde_json::Value::Array(items) => {
            let words: Vec<String> = items
                .iter()
                .map(|x| match x {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect();
            match words.len() {
                0 => "—".into(),
                n if n <= 2 => words.join(", "),
                n => format!("{0}, {1} +{2} more", words[0], words[1], n - 2),
            }
        }
        serde_json::Value::Object(_) => {
            let s = v.to_string();
            if s.chars().count() > 80 {
                s.chars().take(80).collect::<String>() + "…"
            } else {
                s
            }
        }
    }
}

/// "14:50" inside the last 24 h, "Thu 14:50" inside the
/// week, "6 Oct 14:50" beyond it (a weekday alone read as this week).
/// A future time (a silence's end) names its day unless it is today's.
fn fmt_ts_full(ts: i64) -> String {
    let now = chrono::Utc::now().timestamp();
    let age = now - ts;
    let today = |t| crate::narrate::clock_fmt(t, "%F");
    let pattern = if age < 0 && today(ts) != today(now) {
        if -age < 518_400 {
            "%a %H:%M %Z"
        } else {
            "%-d %b %H:%M %Z"
        }
    } else if age < 86_400 {
        "%H:%M %Z"
    } else if age < 518_400 {
        "%a %H:%M %Z"
    } else {
        "%-d %b %H:%M %Z"
    };
    crate::narrate::clock_fmt(ts, pattern)
}

/// "40 min", "5 h", "32 days" — how long the oldest acknowledged
/// alert has fired.
fn age_words(secs: i64) -> String {
    let s = secs.max(0);
    if s < 3_600 {
        format!("{} min", s / 60)
    } else if s < 172_800 {
        format!("{} h", s / 3_600)
    } else {
        format!("{} days", s / 86_400)
    }
}

/// a `split` panel's lines become cards of their
/// own ("disk write · nvme1n1"), each on its own scale and toned by the
/// catalog's bounds; the rest pass through. Each comes with the catalog id
/// its card menu acts on.
fn shown_panels<'a>(
    panels: &'a [crate::cache::Panel],
    catalog: &crate::catalog::Catalog,
) -> Vec<(&'a str, std::borrow::Cow<'a, crate::cache::Panel>)> {
    use std::borrow::Cow;
    let mut out = Vec::new();
    for p in panels {
        let spec = catalog.panels.iter().find(|s| s.id == p.id && s.split);
        let Some(spec) = spec.filter(|_| !p.series.lines.is_empty()) else {
            out.push((p.id.as_str(), Cow::Borrowed(p)));
            continue;
        };
        for l in &p.series.lines {
            let current = l.points.iter().rev().map(|s| s.v).find(|v| v.is_finite());
            out.push((
                p.id.as_str(),
                Cow::Owned(crate::cache::Panel {
                    left_out: false,
                    id: format!("{}:{}", p.id, l.label),
                    title: format!("{} · {}", p.title, l.label),
                    unit: p.unit.clone(),
                    current,
                    tone: crate::catalog::tone_for(spec, current),
                    series: crate::cache::PanelSeries {
                        points: l.points.clone(),
                        threshold: p.series.threshold,
                        threshold_label: p.series.threshold_label.clone(),
                        deploys: p.series.deploys.clone(),
                        // Yesterday is the total's: one drive's only when it is the total.
                        ghost: if p.series.lines.len() == 1 {
                            p.series.ghost.clone()
                        } else {
                            vec![]
                        },
                        lines: vec![],
                    },
                }),
            ));
        }
    }
    out
}

fn fmt_val(v: Option<f64>, unit: &str) -> String {
    let Some(v) = v.filter(|x| x.is_finite()) else {
        return "—".into();
    };
    let mut s = if v.abs() >= 100.0 {
        format!("{v:.0}")
    } else if v.abs() >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    };
    if !unit.is_empty() {
        s.push(' ');
        s.push_str(unit);
    }
    s
}

/// an entity that has been stale (unseen) for longer
/// than `[discovery] stale_visible_days` leaves the main list — the home
/// rail, the header fleet counts, the home stage. It stays reachable by
/// URL (/entity/<name>) and on /alerts: the snapshot and the database are
/// untouched; the filter lives in the listing layer only.
fn entity_visible(e: &crate::db::Entity, cfg: &Config, now: i64) -> bool {
    if e.status != "stale" {
        return true;
    }
    let cutoff = now - (cfg.discovery.stale_visible_days as i64) * 86_400;
    e.last_seen >= cutoff
}

fn visible_rows<'a>(
    entities: &'a [crate::db::Entity],
    cfg: &Config,
    now: i64,
) -> Vec<&'a crate::db::Entity> {
    entities
        .iter()
        .filter(|e| entity_visible(e, cfg, now))
        .collect()
}

fn brand_sub(entities: &[&crate::db::Entity], word: &str) -> String {
    let hosts = entities.iter().filter(|e| e.kind == "host").count();
    let services = entities.iter().filter(|e| e.kind == "service").count();
    // "1 service · 2 hosts", never "1 services".
    let n = |k: usize, one: &str, many: &str| format!("{k} {}", if k == 1 { one } else { many });
    format!(
        "{} · {} · {word}",
        n(services, "service", "services"),
        n(hosts, "host", "hosts")
    )
}

fn worst_status(snap: &crate::cache::Snapshot) -> BackendStatus {
    let rank = |s: &BackendStatus| match s {
        BackendStatus::Ok => 0,
        BackendStatus::Stale => 1,
        BackendStatus::Down => 2,
    };
    let mut w = BackendStatus::Ok;
    for b in &snap.backends {
        if rank(&b.status) > rank(&w) {
            w = b.status;
        }
    }
    w
}

/// the fleet's worst word — the entities' pass-computed statuses
/// (down > degraded > stale) against backend freshness, whichever is
/// worse. The header word reflects the whole fleet, not only backends.
fn fleet_word(snap: &crate::cache::Snapshot) -> &'static str {
    const RANK: [(&str, u8); 4] = [("down", 3), ("degraded", 2), ("stale", 1), ("ok", 0)];
    let rank_of = |w: &str| {
        RANK.iter()
            .find(|(s, _)| *s == w)
            .map(|(_, r)| *r)
            .unwrap_or(0)
    };
    let mut worst = 0u8;
    for e in &snap.entities {
        worst = worst.max(rank_of(&e.entity.status));
    }
    match worst_status(snap) {
        BackendStatus::Down => worst = worst.max(3),
        BackendStatus::Stale => worst = worst.max(1),
        BackendStatus::Ok => {}
    }
    RANK.iter()
        .find(|(_, r)| *r == worst)
        .map(|(w, _)| *w)
        .unwrap_or("ok")
}

fn stale_banner(snap: &crate::cache::Snapshot, now: i64) -> String {
    let worst = worst_status(snap);
    match worst {
        BackendStatus::Ok => String::new(),
        BackendStatus::Stale => {
            let age = snap
                .backends
                .iter()
                .find_map(|b| b.sample_age_secs)
                .map(|a| fmt_ago(now - a, now))
                .unwrap_or_else(|| "unknown".into());
            format!(
                "Backends are reporting stale data (last sample {age}). Alerts are held open until data returns."
            )
        }
        BackendStatus::Down => {
            "Metrics backend unreachable. Showing last known state; alerts are held open, not cleared.".into()
        }
    }
}

fn render(
    state: &AppState,
    tpl: &str,
    ctx: &mut serde_json::Map<String, serde_json::Value>,
) -> Response {
    let now = chrono::Utc::now().timestamp();
    let snap = state.cache.get();
    let entities = state.db.list_entities().unwrap_or_default();
    // the badge is what paged or warned and nobody
    // has taken — unacked page/warn alerts plus backend stale; acked and
    // info alerts do not count.
    let firing = snap
        .alert_states
        .values()
        .filter(|a| {
            a.state == "firing"
                && (a.rule_id == crate::poller::BACKEND_STALE_RULE_ID
                    || a.severity == "page"
                    || a.severity == "warn")
        })
        .count();
    ctx.entry("title".to_string())
        .or_insert(serde_json::Value::Null);
    // asset URLs carry a content hash, so a new build's CSS/JS is
    // fetched at once instead of after the 24 h max-age runs out.
    ctx.entry("asset_v".to_string())
        .or_insert(serde_json::json!(asset_version()));
    ctx.entry("tz".to_string())
        .or_insert(serde_json::json!(crate::narrate::display_tz_name()));
    // the kit's links and their ?v=; without a kit, the built-in look's.
    ctx.insert(
        "kit_v".into(),
        serde_json::json!(state.kit().map(|k| k.version.clone())),
    );
    ctx.insert(
        "apps".into(),
        serde_json::json!(state.kit.is_some() && state.cfg.ui.apps.is_some()),
    );
    // no unwrap on a request path — json! cannot fail. The
    // fleet's counts sit beside the search box, under the top bar.
    ctx.entry("brand_sub".to_string())
        .or_insert(serde_json::json!(brand_sub(
            &visible_rows(&entities, &state.cfg, now),
            fleet_word(&snap)
        )));
    // the top bar; the page names its tab, else the entity's is current.
    ctx.entry("nav".to_string())
        .or_insert(serde_json::json!(""));
    // the top bar's app menu and user. With no [sign_in] (a dev or test run, off
    // the sign-in domain) there is no app menu. The version is in the footer.
    let (menu_domain, menu_user) = match &state.cfg.sign_in {
        // the app menu is the kit's, so the built-in look has none.
        Some(s) => (
            menu_domain(&s.url).filter(|_| state.kit.is_some()),
            s.user.as_str(),
        ),
        None => (None, ""),
    };
    ctx.entry("menu_domain".to_string())
        .or_insert(serde_json::json!(menu_domain));
    ctx.entry("menu_user".to_string())
        .or_insert(serde_json::json!(menu_user));
    ctx.entry("build_line".to_string())
        .or_insert(serde_json::json!(build_line()));
    ctx.entry("alert_count".to_string())
        .or_insert(serde_json::json!(firing));
    ctx.entry("stale_banner".to_string())
        .or_insert(serde_json::json!(stale_banner(&snap, now)));
    ctx.entry("generated_ago".to_string())
        .or_insert(serde_json::json!(fmt_ago(snap.generated_at.max(1), now)));
    ctx.entry("has_scrub".to_string())
        .or_insert(serde_json::json!(false));
    // only the entity page with a logs backend sets this true.
    ctx.entry("has_window".to_string())
        .or_insert(serde_json::json!(false));
    ctx.entry("data_json".to_string())
        .or_insert(serde_json::Value::Null);
    // rail/stage split. Only home and entity pages carry the rail;
    // the tab default is the panel the visitor came for.
    ctx.entry("show_rail".to_string())
        .or_insert(serde_json::json!(false));
    ctx.entry("tab_default".to_string())
        .or_insert(serde_json::json!("feed"));
    // the bottom bar's section buttons and entity button.
    ctx.entry("rail_hosts".to_string())
        .or_insert(serde_json::json!([]));
    ctx.entry("rail_services".to_string())
        .or_insert(serde_json::json!([]));
    ctx.entry("rail_jobs".to_string())
        .or_insert(serde_json::json!([]));
    ctx.entry("entity_tab_name".to_string())
        .or_insert(serde_json::json!(""));

    let c = match tera::Context::from_serialize(&*ctx) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, template = tpl, "template context failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "render error").into_response();
        }
    };
    match state.tera.render(tpl, &c) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!(error = %e, template = tpl, "template render failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("render error: {e}"),
            )
                .into_response()
        }
    }
}

/* ---------------- pages ---------------- */

/// the rail, shared by home and entity pages — "What changed in the
/// last 24 h" + the entity list. `active` marks the current entity row.
/// the rail is four sections — feed (Events), hosts, services and the
/// services' job rows — so the split lists are built here, not in the template.
pub struct RailCtx {
    pub feed: Vec<serde_json::Value>,
    /// the feed below "Needs you" (rolled up).
    pub feed_rest: Vec<serde_json::Value>,
    /// acknowledged alerts still firing, `{line, rows}`, or null.
    pub feed_acked: serde_json::Value,
    /// "HH:MM" when the feed is composed at a past cursor.
    pub feed_at: Option<String>,
    /// review: that moment (unix s), for the section's `data-at`.
    pub feed_at_ts: Option<i64>,
    /// Every visible entity row (all kinds); host pages filter it for their
    /// stage "services" section.
    pub entities: Vec<serde_json::Value>,
    pub hosts: Vec<serde_json::Value>,
    pub services: Vec<serde_json::Value>,
    /// one row per job of a visible service, from the snapshot
    /// (`EntitySnapshot.jobs`). The row links to its service.
    pub jobs: Vec<serde_json::Value>,
}

/// tier 2, "Last 24 h". A resolved
/// page and a warn/page line outside tier 1 (a failed run an alert already
/// covers) keep their own sentence rows; an entity with a single event keeps
/// its sentence; the rest of an entity's events become one row — title the
/// entity, support what happened with counts, most notable first, bar the
/// worst, tap → the entity at its newest event. Newest first; rows past
/// [`TIER2_CAP`] carry `fold` and open with "+ N more".
pub const TIER2_CAP: usize = 12;
/// a fleet row needs this many entities…
const FLEET_MIN: usize = 3;
/// …whose newest events fall within this window (seconds).
const FLEET_WINDOW: i64 = 2 * 3600;

fn tier2_rows(
    feed: &[crate::cache::FeedItem],
    kinds: &std::collections::HashMap<String, String>,
    item: &dyn Fn(&crate::cache::FeedItem) -> serde_json::Value,
) -> Vec<serde_json::Value> {
    let mut rows: Vec<(i64, serde_json::Value)> = Vec::new();
    let mut per: Vec<(String, Vec<&crate::cache::FeedItem>)> = Vec::new();
    for f in feed.iter().filter(|f| !f.needs) {
        // a reboot flag out of tier 1 is closed; it reads in the host's line.
        let own = f.resolved.is_none()
            && !f.id.starts_with("reboot_required:")
            && (f.id.starts_with("resolved:") || f.sev == "page" || f.sev == "warn");
        if own {
            rows.push((f.at, item(f)));
            continue;
        }
        match per.iter_mut().find(|(e, _)| *e == f.entity) {
            Some(g) => g.1.push(f),
            None => per.push((f.entity.clone(), vec![f])),
        }
    }
    // An entity's routine events as clauses, most notable first.
    let clauses_of = |entity: &str, items: &[&crate::cache::FeedItem]| -> Vec<String> {
        let class = |f: &&crate::cache::FeedItem| f.id.split(':').next().unwrap_or("").to_string();
        let of = |c: &str| {
            items
                .iter()
                .filter(|f| class(f) == c)
                .copied()
                .collect::<Vec<_>>()
        };
        let strip = |t: &str| {
            t.strip_prefix(&format!("{entity} "))
                .unwrap_or(t)
                .to_string()
        };
        let mut clauses: Vec<String> = Vec::new();
        let resolved: usize = items.iter().filter_map(|f| f.resolved).sum();
        if resolved > 0 {
            clauses.push(format!(
                "{resolved} {} resolved",
                if resolved == 1 { "alert" } else { "alerts" }
            ));
        }
        let runs = of("run");
        match runs.len() {
            0 => {}
            // Failed runs never get here (they keep their own row).
            1 if runs[0].sev == "ok" => clauses.push("run finished ok".into()),
            1 => clauses.push("run finished".into()),
            n => clauses.push(format!("{n} runs finished")),
        }
        let deploys = of("deploy");
        if let Some(latest) = deploys.iter().max_by_key(|f| f.at) {
            let v = strip(&latest.title);
            clauses.push(match deploys.len() {
                1 => v,
                n => format!(
                    "{n} deploys (latest {})",
                    v.trim_start_matches("deployed").trim()
                ),
            });
        }
        match of("reboot").len() {
            0 => {}
            1 => clauses.push("rebooted".into()),
            n => clauses.push(format!("rebooted {n}×")),
        }
        if let Some(k) = of("kernel").iter().max_by_key(|f| f.at) {
            clauses.push(match k.title.split_once(" kernel ") {
                Some((_, rest)) => format!("kernel {}", rest.split(" (").next().unwrap_or(rest)),
                None => "kernel changed".into(),
            });
        }
        // only a cleared flag says anything; one a reboot closed is "rebooted".
        if let Some(r) = of("reboot_required").iter().max_by_key(|f| f.at) {
            if r.sev == "ok" {
                clauses.push(strip(&r.title));
            }
        }
        for f in items.iter().filter(|f| {
            f.resolved.is_none()
                && !matches!(
                    class(f).as_str(),
                    "run" | "deploy" | "reboot" | "kernel" | "reboot_required"
                )
        }) {
            clauses.push(strip(&f.title));
        }
        clauses
    };
    let worst = |items: &[&crate::cache::FeedItem]| {
        if items.iter().any(|f| f.sev == "info") {
            "info"
        } else {
            "ok"
        }
    };

    // the same clauses on ≥ 3 entities whose newest
    // events fall within 2 h are one fleet row — "25 hosts: rebooted,
    // kernel 6.12.47" — listing the entities on its support line. Fewer
    // than three never roll up, so a lone unexpected reboot stays its own row.
    let mut keyed: Vec<(String, Vec<&crate::cache::FeedItem>, i64, String)> = per
        .into_iter()
        .map(|(e, items)| {
            let newest = items.iter().map(|f| f.at).max().unwrap_or(0);
            let key = clauses_of(&e, &items).join(", ");
            (e, items, newest, key)
        })
        .collect();
    keyed.sort_by(|a, b| a.3.cmp(&b.3).then(a.2.cmp(&b.2)));
    let mut i = 0;
    while i < keyed.len() {
        let mut j = i + 1;
        while j < keyed.len() && keyed[j].3 == keyed[i].3 && keyed[j].2 - keyed[i].2 <= FLEET_WINDOW
        {
            j += 1;
        }
        if j - i >= FLEET_MIN {
            let group: Vec<_> = keyed.drain(i..j).collect();
            let newest = group.iter().map(|g| g.2).max().unwrap_or(0);
            let all: Vec<&crate::cache::FeedItem> =
                group.iter().flat_map(|g| g.1.iter().copied()).collect();
            let kind = {
                let ks: Vec<&str> = group
                    .iter()
                    .map(|g| kinds.get(&g.0).map(String::as_str).unwrap_or(""))
                    .collect();
                match ks.first() {
                    Some(&"host") if ks.iter().all(|k| *k == "host") => "hosts",
                    Some(&"service") if ks.iter().all(|k| *k == "service") => "services",
                    _ => "entities",
                }
            };
            rows.push((
                newest,
                serde_json::json!({
                    "sev": worst(&all),
                    "title": format!("{} {kind}: {}", group.len(), group[0].3),
                    "support": group.iter().map(|g| g.0.as_str()).collect::<Vec<_>>().join(", "),
                    "entity": "",
                    "when": fmt_ts_full(newest),
                    "link": if kind == "services" { "#sec-services" } else { "#sec-hosts" },
                    "acked": false,
                    "resolved": null,
                }),
            ));
            continue;
        }
        i += 1;
    }

    for (entity, items, newest, key) in keyed {
        if items.len() == 1 && items[0].resolved.is_none() {
            rows.push((newest, item(items[0])));
            continue;
        }
        rows.push((
            newest,
            serde_json::json!({
                "sev": worst(&items),
                "title": entity,
                "support": key,
                "entity": entity,
                "when": fmt_ts_full(newest),
                "link": format!("/entity/{entity}?at={newest}"),
                "acked": false,
                "resolved": null,
            }),
        ));
    }
    rows.sort_by_key(|a| std::cmp::Reverse(a.0));
    rows.into_iter()
        .enumerate()
        .map(|(i, (_, mut v))| {
            if i >= TIER2_CAP {
                v["fold"] = serde_json::json!(true);
            }
            v
        })
        .collect()
}

/// the feed section's parts — "Needs you", the tier-2
/// rows, and the moment it is composed at (None = live). Shared by the
/// rail and by `/feed` (the scrubber's fragment computes
/// only the feed, not the entity rows and sparklines).
pub struct FeedParts {
    pub feed: Vec<serde_json::Value>,
    pub feed_rest: Vec<serde_json::Value>,
    pub feed_acked: serde_json::Value,
    pub feed_at: Option<String>,
    pub feed_at_ts: Option<i64>,
}

/// review: feeds composed at a past cursor, keyed by the moment and
/// the pass that produced the live snapshot (a new pass may have recorded
/// new transitions), so the same settle or deep link reads the database once
/// per pass. Bounded: cleared at 64 entries. Held in `AppState`.
fn feed_at_cached(
    state: &AppState,
    generated: i64,
    t: i64,
) -> anyhow::Result<Vec<crate::cache::FeedItem>> {
    // Keyed on the exact moment: a feed link's `?at=` is the event's own
    // second, and rounding it down would drop that event (round-2 review).
    let cache = &state.feed_at_cache;
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&(t, generated))
    {
        return Ok(hit.clone());
    }
    let items = crate::poller::feed_at(&state.db, &state.cfg, t)?;
    let mut c = cache.lock().unwrap_or_else(|p| p.into_inner());
    if c.len() >= 64 {
        c.clear();
    }
    c.insert((t, generated), items.clone());
    Ok(items)
}

fn feed_parts(state: &AppState, snap: &crate::cache::Snapshot, at: Option<i64>) -> FeedParts {
    let now = chrono::Utc::now().timestamp();
    // the feed follows the cursor — a moment more
    // than 5 min back composes the feed as it was then; otherwise the
    // pass's live feed.
    let past = at.filter(|t| *t < now - 300);
    let feed_items: Vec<crate::cache::FeedItem> = match past {
        Some(t) => feed_at_cached(state, snap.generated_at, t).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "feed at the cursor failed; showing the live feed");
            snap.feed.clone()
        }),
        None => snap.feed.clone(),
    };

    // the raw feed (sorted by band, tier 1
    // uncapped) splits into "Needs you" and the rest. Stale entities fold:
    // into the backend-stale row's support line while it fires, else into
    // one row at three or more.
    let item = |f: &crate::cache::FeedItem| {
        serde_json::json!({
            "sev": f.sev,
            "title": f.title,
            "support": f.support,
            "entity": f.entity,
            "when": fmt_ts_full(f.at),
            "link": f.link,
            "acked": f.acked,
            "resolved": f.resolved,
            // no sparkline on feed items (DESIGN §4 item shape;
            // it drew the entity's first panel, not what alerted).
        })
    };
    let is_stale = |f: &crate::cache::FeedItem| f.id.starts_with("entity_stale:");
    let stale: Vec<&crate::cache::FeedItem> = feed_items
        .iter()
        .filter(|f| f.needs && is_stale(f))
        .collect();
    let backend = feed_items
        .iter()
        .any(|f| f.needs && f.id.starts_with("backend_stale:"));
    let fold = backend || stale.len() >= 3;
    let without = |n: usize| {
        format!(
            "{n} {} without samples",
            if n == 1 { "entity" } else { "entities" }
        )
    };
    let mut feed: Vec<serde_json::Value> = Vec::new();
    // acknowledged alerts leave "Needs you" for one
    // folded line under it; their rows drop the description.
    let mut acked: Vec<serde_json::Value> = Vec::new();
    let mut oldest = i64::MAX;
    for f in feed_items.iter().filter(|f| f.needs) {
        if is_stale(f) && fold {
            continue;
        }
        if f.acked {
            let mut v = item(f);
            v["fold"] = true.into();
            acked.push(v);
            oldest = oldest.min(f.at);
            continue;
        }
        let mut v = item(f);
        if f.id.starts_with("backend_stale:") && !stale.is_empty() {
            v["support"] = serde_json::json!(format!("{} · {}", f.support, without(stale.len())));
        }
        feed.push(v);
    }
    if fold && !backend && !stale.is_empty() {
        let at = stale.iter().map(|f| f.at).max().unwrap_or(now);
        let row = serde_json::json!({
            "sev": "warn",
            "title": without(stale.len()),
            "support": stale.iter().map(|f| f.entity.as_str()).collect::<Vec<_>>().join(", "),
            "entity": "",
            "when": fmt_ts_full(at),
            "link": "#sec-hosts",
            "acked": false,
            "resolved": null,
        });
        // Stale entities' band: after the alerts, before info still firing.
        let pos = feed.iter().filter(|v| v["sev"] != "info").count();
        feed.insert(pos.min(feed.len()), row);
    }
    let kinds: std::collections::HashMap<String, String> = state
        .db
        .list_entities()
        .unwrap_or_default()
        .into_iter()
        .map(|e| (e.name, e.kind))
        .collect();
    let feed_rest = tier2_rows(&feed_items, &kinds, &item);
    let feed_acked = match acked.len() {
        0 => serde_json::Value::Null,
        n => {
            let age = age_words(past.unwrap_or(now) - oldest);
            let line = if n == 1 {
                format!("1 acknowledged, still firing for {age}")
            } else {
                format!("{n} acknowledged, still firing; oldest {age}")
            };
            serde_json::json!({ "line": line, "rows": acked })
        }
    };
    FeedParts {
        feed,
        feed_rest,
        feed_acked,
        // the day too, as the rows' times ("Fri 06:48 GMT").
        feed_at: past.map(fmt_ts_full),
        feed_at_ts: past,
    }
}

fn rail_ctx(
    state: &AppState,
    snap: &crate::cache::Snapshot,
    active: Option<&str>,
    at: Option<i64>,
) -> RailCtx {
    let now = chrono::Utc::now().timestamp();
    // Sparkline for an entity's primary panel, 24 h ending at `at`.
    let spark = |entity: &str, at: i64| -> String {
        snap.entities
            .iter()
            .find(|e| e.entity.name == entity)
            .map(|e| crate::chart::spark(&e.panels, at))
            .unwrap_or_default()
    };

    let FeedParts {
        feed,
        feed_rest,
        feed_acked,
        feed_at,
        feed_at_ts,
    } = feed_parts(state, snap, at);

    let entities = state.db.list_entities().unwrap_or_default();
    // stale entities past stale_visible_days leave the rail.
    let visible: Vec<_> = visible_rows(&entities, &state.cfg, now);
    let stale_map: std::collections::HashMap<String, bool> = snap
        .entities
        .iter()
        .map(|e| (e.entity.name.clone(), e.stale))
        .collect();
    let ent_rows: Vec<serde_json::Value> = visible
        .iter()
        .map(|e| {
            let stale = stale_map.get(&e.name).copied().unwrap_or(true);
            // the bar carries the pass-computed status — red when
            // a page-severity alert fires, amber for degraded or stale.
            let (bad, warn) = match e.status.as_str() {
                "down" => (true, false),
                "degraded" | "stale" => (false, true),
                _ => (false, stale),
            };
            serde_json::json!({
                "name": e.name,
                "kind": e.kind,
                // a service known by its units alone says so.
                "kind_label": if state.cfg.services.iter().any(|s| s.name == e.name && s.host.is_some()) { "units" } else { e.kind.as_str() },
                "desc": e.desc,
                // raw host, so a host page can filter its services.
                "host": e.host,
                "host_label": e.host.as_deref().map(|h| format!("on {h}")).unwrap_or_default(),
                "stale": stale,
                "when": fmt_ago(e.last_seen, now),
                "bad": bad,
                "warn": warn,
                "on": Some(e.name.as_str()) == active,
                "spark": spark(&e.name, now),
            })
        })
        .collect();
    let hosts: Vec<serde_json::Value> = ent_rows
        .iter()
        .filter(|r| r["kind"] == "host")
        .cloned()
        .collect();
    let services: Vec<serde_json::Value> = ent_rows
        .iter()
        .filter(|r| r["kind"] == "service")
        .cloned()
        .collect();
    let jobs = ent_rows
        .iter()
        .filter(|r| r["kind"] == "service")
        .flat_map(|r| {
            let name = r["name"].as_str().unwrap_or_default();
            let rows = snap
                .entities
                .iter()
                .find(|e| e.entity.name == name)
                .map(|e| e.jobs.clone())
                .unwrap_or_default();
            rows.into_iter().map(move |j| {
                serde_json::json!({
                    "name": name,
                    "sentence": j.sentence,
                    "warn": j.warn,
                })
            })
        })
        .collect();
    RailCtx {
        feed_rest,
        feed_acked,
        feed_at,
        feed_at_ts,
        feed,
        entities: ent_rows,
        hosts,
        services,
        jobs,
    }
}

/// the feed section composed at `?at=` (live
/// without it), swapped in by the scrubber once the cursor settles.
async fn feed_fragment(
    State(state): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let snap = state.cache.get();
    let parts = feed_parts(
        &state,
        &snap,
        q.get("at").and_then(|v| v.parse::<i64>().ok()),
    );
    let mut ctx = serde_json::Map::new();
    ctx.insert(
        "feed_more".into(),
        serde_json::json!(parts.feed_rest.len().saturating_sub(TIER2_CAP)),
    );
    ctx.insert("feed".into(), serde_json::Value::Array(parts.feed));
    ctx.insert("feed_at".into(), serde_json::json!(parts.feed_at));
    ctx.insert("feed_acked".into(), parts.feed_acked);
    ctx.insert("feed_at_ts".into(), serde_json::json!(parts.feed_at_ts));
    ctx.insert(
        "feed_rest".into(),
        serde_json::Value::Array(parts.feed_rest),
    );
    render(&state, "partials/events.html", &mut ctx)
}

async fn home(
    State(state): State<AppState>,
    Query(mut q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let snap = state.cache.get();
    let now = chrono::Utc::now().timestamp();

    // the home stage is an entity, with the
    // scrubber — the newest firing entity, else the worst status, else the
    // first entity. The fleet card alone is left for an empty fleet.
    // an entity that left the main list must not be the home stage
    // either (it is still reachable by URL).
    let visible: Vec<_> = snap
        .entities
        .iter()
        .filter(|e| entity_visible(&e.entity, &state.cfg, now))
        .collect();
    let active = snap
        .feed
        .iter()
        // tier 1 only — a reboot or routine run line
        // is not "firing".
        .filter(|f| f.needs && (f.sev == "page" || f.sev == "warn"))
        .max_by_key(|f| f.at)
        .map(|f| f.entity.clone())
        .filter(|n| visible.iter().any(|e| &e.entity.name == n));
    let rank = |s: &str| match s {
        "down" => 3,
        "degraded" => 2,
        "stale" => 1,
        _ => 0,
    };
    let worst = visible
        .iter()
        .max_by_key(|e| rank(&e.entity.status))
        .filter(|e| rank(&e.entity.status) > 0)
        .map(|e| e.entity.name.clone());
    let all_ok = active.is_none()
        && worst.is_none()
        && snap
            .alert_states
            .values()
            .all(|a| a.state != "firing" && a.state != "acked");
    if let Some(name) = active
        .or(worst)
        .or_else(|| visible.first().map(|e| e.entity.name.clone()))
    {
        q.insert(
            "__home".into(),
            if all_ok { "ok".into() } else { "alert".into() },
        );
        return entity_page(State(state), Path(name), Query(q)).await;
    }

    let rail = rail_ctx(&state, &snap, None, None);

    // The stage is the fleet summary: the active alert list, or the
    // sentence that says there is none (DESIGN §5 empty states). Deploys
    // are one-off events, not alerts, so they stay in the rail only.
    let firing: Vec<serde_json::Value> = snap
        .feed
        .iter()
        .filter(|f| f.needs) // the fleet's "firing" list is tier 1
        .map(|f| {
            serde_json::json!({
                "sev": f.sev,
                "title": f.title,
                "support": f.support,
                "when": fmt_ts_full(f.at),
                "link": f.link,
            })
        })
        .collect();
    let fleet_word = fleet_word(&snap);
    let metrics_ago = snap
        .backends
        .iter()
        .find_map(|b| b.sample_age_secs)
        .map(|a| fmt_ago(now - a, now))
        .unwrap_or_else(|| "unknown".into());

    let mut ctx = serde_json::Map::new();
    ctx.insert("title".into(), "fleet".into());
    ctx.insert("nav".into(), "fleet".into());
    ctx.insert("feed".into(), serde_json::Value::Array(rail.feed));
    ctx.insert(
        "feed_more".into(),
        serde_json::json!(rail.feed_rest.len().saturating_sub(TIER2_CAP)),
    );
    ctx.insert("feed_at".into(), serde_json::json!(rail.feed_at));
    ctx.insert("feed_acked".into(), rail.feed_acked);
    ctx.insert("feed_at_ts".into(), serde_json::json!(rail.feed_at_ts));
    ctx.insert("feed_rest".into(), serde_json::Value::Array(rail.feed_rest));
    ctx.insert("entities".into(), serde_json::Value::Array(rail.entities));
    // the rail's four sections (the stage's "services" section keeps
    // its own `services` key, so the rail's lists get `rail_` names).
    ctx.insert("rail_hosts".into(), serde_json::Value::Array(rail.hosts));
    ctx.insert(
        "rail_services".into(),
        serde_json::Value::Array(rail.services),
    );
    ctx.insert("rail_jobs".into(), serde_json::Value::Array(rail.jobs));
    ctx.insert("show_rail".into(), true.into());
    ctx.insert("tab_default".into(), "feed".into());
    ctx.insert("fleet_word".into(), fleet_word.into());
    ctx.insert(
        "fleet_sub".into(),
        brand_sub(
            &visible_rows(
                &state.db.list_entities().unwrap_or_default(),
                &state.cfg,
                now,
            ),
            fleet_word,
        )
        .into(),
    );
    ctx.insert("metrics_ago".into(), metrics_ago.into());
    ctx.insert("firing".into(), serde_json::Value::Array(firing));
    render(&state, "home.html", &mut ctx)
}

/// "14:02 (7 m ago)" when the entity's telemetry is older than the stale
/// grace — produced-at for an entity with its own clock, else the
/// last time discovery saw its series. None while fresh.
fn last_seen_line(
    state: &AppState,
    name: &str,
    produced_at: Option<i64>,
    now: i64,
) -> Option<String> {
    let seen = match (produced_at, state.cfg.produced_at(name)) {
        (Some(t), Some(_)) => t,
        _ => state.db.get_entity(name).ok().flatten()?.last_seen,
    };
    if seen >= now - state.cfg.discovery.stale_grace.secs() {
        return None;
    }
    let hhmm = crate::narrate::clock(seen);
    Some(format!("{hhmm} ({})", fmt_ago(seen, now)))
}

/// the scrub track's health band — [start, end, sev]
/// per firing interval of the entity's alerts over [from, now]. Firing
/// opens an interval; resolved/absent closes it; still open runs to `now`.
/// Severity is the rule's (the backend rule is a page); info rules do not
/// colour the band. From its ack the interval is "acked".
fn firing_intervals(state: &AppState, entity: &str, from: i64, now: i64) -> Vec<serde_json::Value> {
    // Look back a day further so an interval that began before `from` is seen.
    let events = state
        .db
        .entity_events_since(entity, from - 86_400)
        .unwrap_or_default();
    // rule -> (start, acked)
    let mut open: std::collections::HashMap<String, (i64, bool)> = std::collections::HashMap::new();
    let mut out = Vec::new();
    let push = |out: &mut Vec<serde_json::Value>, rule: &str, (a, acked): (i64, bool), b: i64| {
        let sev = alert_sev(&state.cfg, rule, "firing");
        if sev == "info" || b <= from {
            return;
        }
        out.push(serde_json::json!([
            a.max(from),
            b,
            if acked { "acked" } else { sev }
        ]));
    };
    for e in &events {
        let acked = match e.state.as_str() {
            "firing" | "unacked" => false,
            "acked" => true,
            _ => {
                if let Some(o) = open.remove(&e.rule_id) {
                    push(&mut out, &e.rule_id, o, e.at);
                }
                continue;
            }
        };
        match open.get(&e.rule_id) {
            Some(&(_, was)) if was == acked => {}
            Some(&o) => {
                push(&mut out, &e.rule_id, o, e.at);
                open.insert(e.rule_id.clone(), (e.at, acked));
            }
            None => {
                open.insert(e.rule_id.clone(), (e.at, acked));
            }
        }
    }
    for (rule, o) in open {
        push(&mut out, &rule, o, now);
    }
    out
}

/// the scheduled card's stats, headline, stage strip and freshness
/// list. Times are "HH:MM"; durations in minutes against the budget.
fn schedule_ctx(
    sv: &crate::cache::ScheduleView,
    now: i64,
) -> (
    Vec<serde_json::Value>,
    serde_json::Value,
    Vec<serde_json::Value>,
    serde_json::Value,
) {
    let hhmm = |t: i64| crate::narrate::clock(t);
    let mins = |s: f64| format!("{:.0} min", s / 60.0);
    let mut stats = Vec::new();
    // 1. last run duration against its budget
    if let Some(d) = sv.duration_s {
        let (n, tone) = match sv.budget_s {
            Some(b) => (
                // Over budget but rounding to it: one decimal shows the breach (90.3 / 90).
                if d > b && (d / 60.0).round() <= (b / 60.0).round() {
                    format!("{:.1} min / {:.0}", d / 60.0, b / 60.0)
                } else {
                    format!("{} / {:.0}", mins(d), b / 60.0)
                },
                if d > b {
                    "bad"
                } else if d > 0.85 * b {
                    "warn"
                } else {
                    "good"
                },
            ),
            None => (mins(d), ""),
        };
        stats.push(serde_json::json!({ "k": "last run took", "n": n, "tone": tone }));
    }
    // 2. sources fresh
    if !sv.sources.is_empty() {
        let fresh = sv
            .sources
            .iter()
            .filter(|(_, age)| *age <= sv.fresh_within_s)
            .count();
        let tone = if fresh == sv.sources.len() {
            "good"
        } else {
            "warn"
        };
        stats.push(serde_json::json!({ "k": "sources fresh", "n": format!("{fresh} / {}", sv.sources.len()), "tone": tone }));
    }
    // 3. next run (and armed)
    match (sv.next_run_at, sv.armed) {
        (_, Some(false)) => {
            stats.push(serde_json::json!({ "k": "scheduler", "n": "not armed", "tone": "bad" }))
        }
        (Some(t), _) => {
            stats.push(serde_json::json!({ "k": "next run", "n": hhmm(t), "tone": "" }))
        }
        _ => {}
    }
    // headline: the last run in a sentence
    let worst = ["failed", "partial", "skipped"].iter().find_map(|w| {
        sv.stages
            .iter()
            .find(|(_, st)| st == w)
            .map(|(n, st)| (n.clone(), st.clone()))
    });
    let headline = match (sv.last_run_at, worst) {
        (None, _) => serde_json::json!({ "text": "no run recorded", "tone": "" }),
        (Some(t), Some((stage, st))) if st == "failed" => {
            serde_json::json!({ "text": format!("last run failed at {stage} ({})", hhmm(t)), "tone": "bad" })
        }
        (Some(t), Some((stage, st))) if st == "partial" => {
            serde_json::json!({ "text": format!("last run {} with {stage} partial", hhmm(t)), "tone": "warn" })
        }
        (Some(t), _) => {
            serde_json::json!({ "text": format!("last run ok at {}", hhmm(t)), "tone": "good" })
        }
    };
    let stages = sv
        .stages
        .iter()
        .map(|(n, st)| serde_json::json!({ "name": n, "st": st }))
        .collect();
    // freshness: the stale sources only (stalest first, top 8) + "N more";
    // all fresh, no rows, and the stat says it.
    let shown: Vec<serde_json::Value> = sv
        .sources
        .iter()
        .filter(|(_, age)| *age > sv.fresh_within_s)
        .take(8)
        .map(|(n, age)| serde_json::json!({ "name": n, "ago": fmt_ago(now - age, now), "stale": true }))
        .collect();
    let stale_n = sv
        .sources
        .iter()
        .filter(|(_, age)| *age > sv.fresh_within_s)
        .count();
    let sources = serde_json::json!({
        "rows": shown,
        "more_stale": stale_n - shown.len(),
        "more": sv.sources.len() - stale_n,
        "within": format!("{} h", sv.fresh_within_s / 3600),
    });
    (stats, headline, stages, sources)
}

/// Constant-time byte comparison (length is not secret).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// deploy tick inbound from any mesh host. Bearer token from
/// config; an empty token disables the endpoint (the CLI records locally).
/// a capture record pushed by a host in `[units] push_tokens`, checked (capture::accept_push) and
/// kept under `<data_dir>/unit-capture/<host>/` for the same reader as this host's own records.
async fn post_unit_capture(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let h = crate::agents::hash(bearer);
    // Every entry is compared, so the time doesn't say which host's hash was near.
    let host = state
        .cfg
        .units
        .push_tokens
        .iter()
        .fold(None, |found, (host, want)| {
            if ct_eq(h.as_bytes(), want.as_bytes()) && !bearer.is_empty() {
                Some(host.clone())
            } else {
                found
            }
        });
    let Some(host) = host else {
        return unauthorized();
    };
    let now = chrono::Utc::now().timestamp();
    // S-d: the install's self-test unit is accepted from every pushing host, so its 2xx proves the path end to end.
    let listed = |unit: &str| {
        unit == crate::capture::SELFTEST_UNIT
            || state.cfg.services.iter().any(|s| {
                s.units.as_ref().is_some_and(|u| {
                    u.r#match
                        .iter()
                        .any(|g| crate::config::unit_glob_match(g, unit))
                }) && crate::capture::host_of(&state.db, &s.name).as_deref() == Some(host.as_str())
            })
    };
    let rec = serde_json::from_slice::<serde_json::Value>(&body)
        .map_err(|_| "it isn't JSON".to_string())
        .and_then(|v| crate::capture::accept_push(&v, &host, listed, now));
    let rec = match rec {
        Ok(r) => r,
        Err(why) => {
            tracing::warn!(%host, "refused a unit record from {host}: {why}");
            return (StatusCode::BAD_REQUEST, format!("refused: {why}")).into_response();
        }
    };
    let Some(dir) = state.cfg.capture_dir(&host) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    };
    match crate::capture::store_pushed(&dir, &rec, now) {
        Ok(crate::capture::Stored::Kept) => (StatusCode::OK, "kept").into_response(),
        Ok(crate::capture::Stored::Older) => {
            (StatusCode::OK, "already have as new").into_response()
        }
        Ok(crate::capture::Stored::Full) => {
            let n = crate::capture::MAX_UNITS;
            tracing::warn!(%host, "refused a unit record from {host}: it already has {n} units' records");
            (
                StatusCode::BAD_REQUEST,
                format!("refused: {host} already has {n} units' records"),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(%host, error = %e, "keeping a unit record from {host} failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

async fn post_deploy(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> (StatusCode, Json<serde_json::Value>) {
    let token = state.cfg.events.deploy_token.clone(); // CURLEW_DEPLOY_TOKEN overrides
    if token.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "deploy events not enabled" })),
        );
    }
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // constant-time compare — the token is a secret.
    if !ct_eq(auth.as_bytes(), format!("Bearer {token}").as_bytes()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "bad token" })),
        );
    }
    let v: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "expected JSON" })),
            );
        }
    };
    let entity = v.get("entity").and_then(|e| e.as_str()).unwrap_or("");
    if entity.len() > 128
        || !entity
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "bad entity" })),
        );
    }
    let note = v.get("note").and_then(|n| n.as_str()).unwrap_or("");
    match crate::poller::append_deploy(&state.cfg.data_dir, entity, note) {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        ),
    }
}

/// Windows the client offers; anything else falls back to 6 h.
/// the chart span around the cursor, minutes (DESIGN §3: ~6 h).
const SPAN_MIN: i64 = 360;

/// severity class for an alert row — the rule's severity while the
/// alert is firing or acked (the synthetic backend rule is a page), else
/// "info" (pending, resolved).
fn alert_sev(cfg: &crate::config::Config, rule_id: &str, state: &str) -> &'static str {
    if state != "firing" && state != "acked" {
        return "info";
    }
    if rule_id == crate::poller::BACKEND_STALE_RULE_ID {
        return "page";
    }
    cfg.alerts
        .rules
        .iter()
        .find(|r| r.id == rule_id)
        .map(|r| r.severity.as_str())
        .unwrap_or("warn")
}

/// The landing line for an entity page: ?at=<ts> resolves a feed item
/// (DESIGN §4, D8 — the same composed item on feed, Pushover and
/// landing); ?land=<rule_id> (token-ack deep link) renders the
/// acked alert state itself. Null when there is no match.
fn landing_line(
    state: &AppState,
    name: &str,
    q: &std::collections::HashMap<String, String>,
    snap: &crate::cache::Snapshot,
) -> serde_json::Value {
    q.get("at")
        .and_then(|a| a.parse::<i64>().ok())
        .and_then(|at| {
            snap.feed
                .iter()
                // By the link, not `at`: a resolved page row is dated by its
                // resolve but links its firing moment (round-2 review).
                .find(|f| {
                    f.entity == name
                        && f.resolved.is_none()
                        && (f.at == at || f.link == format!("/entity/{name}?at={at}"))
                })
                .map(|f| {
                    serde_json::json!({
                        "sev": f.sev,
                        "title": f.title,
                        "support": f.support,
                        "when": fmt_ts_full(f.at),
                        "acked": f.acked,
                    })
                })
        })
        .or_else(|| {
            q.get("land").and_then(|rid| {
                let rid = rid.as_str();
                let st = state
                    .db
                    .load_alert_states()
                    .ok()
                    .into_iter()
                    .flatten()
                    .find(|s| s.entity == name && s.rule_id == rid && s.state == "acked")?;
                // The "when" is the ack event's wall time, not the firing ts.
                let when = state
                    .db
                    .recent_events(50)
                    .ok()
                    .into_iter()
                    .flatten()
                    .find(|e| e.rule_id == rid && e.entity == name && e.state == "acked")
                    .map(|e| e.at)
                    .unwrap_or(st.since);
                Some(serde_json::json!({
                    "sev": "info",
                    "title": "acknowledged",
                    "support": st.description,
                    "when": fmt_ts_full(when),
                    "acked": true,
                }))
            })
        })
        // S2: the link's token was refused, expired or lost at sign-in.
        .or_else(|| {
            q.contains_key("ackfail").then(|| {
                serde_json::json!({
                    "sev": "warn",
                    "title": "The notification's link didn't acknowledge it",
                    "support": "A link works once, for 5 minutes, and a fresh sign-in drops it. Acknowledge it below.",
                    "when": fmt_ts_full(chrono::Utc::now().timestamp()),
                    "acked": false,
                })
            })
        })
        .unwrap_or(serde_json::Value::Null)
}

/// one Changes-card row. The sentence is the feed's sentence for the
/// event, with the entity's own name off it (it is on that entity's page);
/// `reboot_required` is the only warn row. The run/crash wording mirrors
/// the poller's feed loop so both surfaces read alike.
fn change_sentence(
    entity: &str,
    class: &str,
    status: &str,
    note: &str,
    at: i64,
    cur: i64,
) -> Option<(String, bool)> {
    let ev = crate::narrate::Event {
        fired_at: None,
        class: match class {
            "reboot" => crate::narrate::Class::Reboot,
            "kernel" => crate::narrate::Class::Kernel,
            "reboot_required" => crate::narrate::Class::RebootRequired,
            "deploy" => crate::narrate::Class::Deploy,
            "run" | "crash" => crate::narrate::Class::Run,
            _ => return None,
        },
        entity: entity.to_string(),
        at,
        severity: if status == "cleared" { "ok" } else { "info" }.into(),
        state: "info".into(),
        summary: match (class, status) {
            ("run", "failed") if !note.is_empty() => {
                format!("{entity}'s run failed at stage {note}")
            }
            ("run", "failed") => format!("{entity}'s run failed"),
            ("run", "partial") if !note.is_empty() => {
                format!("{entity}'s run finished with {note} partial")
            }
            ("run", "unknown") => format!("{entity}'s run finished"),
            ("run", _) => format!("{entity}'s run finished ok"),
            ("crash", _) => format!("{entity}'s run crashed"),
            _ => String::new(),
        },
        description: String::new(),
        value: None,
        note: if note.is_empty() {
            None
        } else {
            Some(note.to_string())
        },
    };
    let sentence = if class == "deploy" {
        // the card's history line carries its own clock (DESIGN
        // §5), so the sentence drops " at HH:MM": "Deployed 32.29.43",
        // or a bare "Deployed" with no note — never the time twice.
        if note.is_empty() {
            "Deployed".into()
        } else {
            format!("Deployed {note}")
        }
    } else {
        let mut s = ev.sentence(cur).0;
        for p in [format!("{entity}'s "), format!("{entity} ")] {
            if let Some(rest) = s.strip_prefix(p.as_str()) {
                s = rest.to_string();
                break;
            }
        }
        // same rule for the other classes — the reboot sentence
        // reads "Rebooted at 21:56 (up 12 min)" and the row's clock
        // column already says 21:56, so an embedded " at HH:MM" equal
        // to the row's clock is dropped.
        let at_clock = crate::narrate::clock(at);
        if !at_clock.is_empty() {
            s = s.replace(&format!(" at {at_clock}"), "");
        }
        capitalise(&s)
    };
    Some((sentence, class == "reboot_required" && status != "cleared"))
}

/// A card row is a sentence: capitalise the first letter once the entity's
/// own name is off it.
fn capitalise(s: &str) -> String {
    let mut ch = s.chars();
    match ch.next() {
        Some(f) => f.to_uppercase().collect::<String>() + &s[f.len_utf8()..],
        None => String::new(),
    }
}

/// a captured record as the Units card shows it: counts, the capture
/// time, and each "2026-11-24T12:03:41Z <3> msg" line split into time,
/// level and message. The message is escaped by the template.
fn unit_journal_view(r: &serde_json::Value) -> serde_json::Value {
    let at = r["failed_at"].as_i64();
    let lines: Vec<serde_json::Value> = r["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l.as_str())
        .map(|l| {
            let (t, rest) = l.split_once(' ').unwrap_or(("", l));
            let (p, m) = rest
                .strip_prefix('<')
                .and_then(|x| x.split_once("> "))
                .unwrap_or(("-", rest));
            let lv = match p.parse::<u8>() {
                Ok(0..=3) => "error",
                Ok(4) => "warn",
                _ => "info",
            };
            let t = chrono::DateTime::parse_from_rfc3339(t)
                .map(|d| crate::narrate::clock_fmt(d.timestamp(), "%H:%M:%S"))
                .unwrap_or_else(|_| t.to_string());
            serde_json::json!({"t": t, "lv": lv, "m": m})
        })
        .collect();
    // Strings only: Tera autoescapes strings, not arrays or objects.
    let text = |k: &str| r[k].as_str().filter(|v| !v.is_empty());
    serde_json::json!({
        "clock": at.map(|t| crate::narrate::clock_fmt(t, "%H:%M")),
        "at": at.map(|t| crate::narrate::clock_fmt(t, "%-d %b %H:%M:%S %Z")),
        "error": text("error"),
        "n": lines.len(),
        "redacted": r["redacted"].as_u64().unwrap_or(0),
        "result": text("result"),
        "exit_status": text("exit_status"),
        "lines": lines,
    })
}

async fn entity_page(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if name.len() > 128
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let snap = state.cache.get();
    let esnap = match snap.entities.iter().find(|e| e.entity.name == name) {
        Some(e) => e,
        None => {
            // Unknown entity: render an empty page if we have a record.
            // Use the stored kind (and description), not a guess.
            let stored = state
                .db
                .list_entities()
                .ok()
                .and_then(|v| v.into_iter().find(|e| e.name == name));
            if let Some(stored) = &stored {
                let rail = rail_ctx(
                    &state,
                    &snap,
                    Some(&name),
                    q.get("at").and_then(|v| v.parse::<i64>().ok()),
                );
                let mut ctx = serde_json::Map::new();
                ctx.insert("title".into(), name.clone().into());
                ctx.insert(
                    "entity".into(),
                    serde_json::json!({ "name": name, "kind": stored.kind, "desc": stored.desc, "stale": true, "host": stored.host }),
                );
                ctx.insert("panels".into(), serde_json::Value::Array(vec![]));
                // the summary card renders even with no data.
                ctx.insert("alerts".into(), serde_json::Value::Array(vec![]));
                ctx.insert("sum_alerts".into(), serde_json::Value::Array(vec![]));
                ctx.insert("deploy".into(), serde_json::Value::Null);
                // no stats yet; the headline says so plainly.
                ctx.insert("stats".into(), serde_json::Value::Array(vec![]));
                ctx.insert("slos".into(), serde_json::Value::Array(vec![]));
                ctx.insert(
                    "headline".into(),
                    serde_json::json!({ "text": "no data yet", "tone": "" }),
                );
                // the rail still renders; there is just no data yet.
                ctx.insert("show_rail".into(), true.into());
                ctx.insert("tab_default".into(), "entity".into());
                // the bottom bar's entity button, named after the page.
                ctx.insert("entity_tab_name".into(), name.clone().into());
                ctx.insert("feed".into(), serde_json::Value::Array(rail.feed));
                ctx.insert(
                    "feed_more".into(),
                    serde_json::json!(rail.feed_rest.len().saturating_sub(TIER2_CAP)),
                );
                ctx.insert("feed_at".into(), serde_json::json!(rail.feed_at));
                ctx.insert("feed_acked".into(), rail.feed_acked);
                ctx.insert("feed_at_ts".into(), serde_json::json!(rail.feed_at_ts));
                ctx.insert("feed_rest".into(), serde_json::Value::Array(rail.feed_rest));
                // the rail's four sections.
                ctx.insert("rail_hosts".into(), serde_json::Value::Array(rail.hosts));
                ctx.insert(
                    "rail_services".into(),
                    serde_json::Value::Array(rail.services),
                );
                ctx.insert("rail_jobs".into(), serde_json::Value::Array(rail.jobs));
                // a host's services section — the rail's rows, filtered by host.
                if stored.kind == "host" {
                    let services = host_services(&state, &rail.entities, &name);
                    ctx.insert("services".into(), serde_json::Value::Array(services));
                }
                ctx.insert("entities".into(), serde_json::Value::Array(rail.entities));
                // A token-ack deep link can land on a stale/absent entity too.
                ctx.insert("landing".into(), landing_line(&state, &name, &q, &snap));
                ctx.insert("ack_rule".into(), ack_rule(&state, &q, &name).into());
                ctx.insert("has_scrub".into(), false.into());
                // the layer strip and the detail window only exist
                // when a logs backend is configured.
                let logs_on = state.logs_open(&name).is_some();
                ctx.insert("logs_on".into(), logs_on.into());
                ctx.insert("has_window".into(), logs_on.into());
                return render(&state, "entity.html", &mut ctx);
            }
            return (StatusCode::NOT_FOUND, "not found").into_response();
        }
    };

    // The catalog's warn/bad bounds per panel id, so the client can colour
    // the value at a scrubbed cursor the way the server colours "now".
    let catalog = crate::catalog::Catalog::current();
    let shown = shown_panels(&esnap.panels, &catalog);
    let panels_json: Vec<serde_json::Value> = shown
        .iter()
        .map(|(base, p)| {
            let spec = catalog.panels.iter().find(|s| s.id == *base);
            serde_json::json!({
                "id": p.id,
                "title": p.title,
                "unit": p.unit,
                "tone": p.tone,
                "warn_at": spec.and_then(|s| s.warn_at),
                "bad_at": spec.and_then(|s| s.bad_at),
                "lower_is_better": spec.map(|s| s.lower_is_better).unwrap_or(false),
                // the chart's "now" in its accessible name.
                "current": p.current,
                "threshold": p.series.threshold,
                "threshold_label": p.series.threshold_label,
                "points": p.series.points,
                "ghost": p.series.ghost,
                "deploys": p.series.deploys,
                // the client re-renders a lines panel's lines from
                // the blob; absent for single-series panels.
                "lines": p.series.lines,
            })
        })
        .collect();
    // First-paint cursor: ?at=, defaulting to the newest sample of
    // the primary panel — the same T0/T1 the client clamps against.
    let primary = esnap.panels.iter().find(|p| p.series.points.len() > 1);
    let (pt0, pt1): (f64, f64) = match primary {
        Some(p) => (
            p.series.points.first().map_or(0.0, |s| s.ts),
            p.series.points.last().map_or(0.0, |s| s.ts),
        ),
        None => (0.0, chrono::Utc::now().timestamp() as f64),
    };
    let now = chrono::Utc::now().timestamp();
    // the chart span is fixed; `?w=` is ignored.
    let win_min: i64 = SPAN_MIN;
    let win_secs = win_min as f64 * 60.0;
    // min/max in the client's order: a window wider than the data span
    // clamps to the newest sample, not to a panic.
    let cur = q
        .get("at")
        .and_then(|a| a.parse::<i64>().ok())
        .map(|a| a as f64)
        .unwrap_or(pt1)
        .max(pt0 + win_secs)
        .min(pt1);
    let from = pt0.max(cur - win_secs);

    let panels_ctx: Vec<serde_json::Value> = shown
        .iter()
        .map(|(base, p)| {
            // the chart's accessible name — a sentence with a
            // number, like the feed (DESIGN §4), not the raw query.
            let label = format!(
                "{} chart, {} to {}, now {}",
                p.title,
                crate::narrate::clock(from as i64),
                crate::narrate::clock(cur as i64),
                fmt_val(p.current, &p.unit)
            );
            let svg = crate::chart::chart(&crate::chart::ChartSpec {
                series: &p.series,
                unit: &p.unit,
                tone: &p.tone,
                from,
                to: cur,
                cur,
                axes: true,
                label: Some(label),
            });
            // the template legend pairs each line with the same
            // shade its path draws (chart::line_opacities owns the math).
            let lines: Vec<serde_json::Value> = crate::chart::line_opacities(&p.series.lines)
                .iter()
                .zip(p.series.lines.iter())
                .map(|(op, l)| serde_json::json!({"label": l.label, "op": op}))
                .collect();
            serde_json::json!({
                "id": p.id,
                // The card menu hides the catalog panel: every split card.
                "menu_id": base,
                "title": p.title,
                "tone": p.tone,
                "current_fmt": fmt_val(p.current, &p.unit),
                "svg": svg,
                "lines": lines,
                // The legend names the marker only when there is one.
                "has_marks": !p.series.deploys.is_empty(),
                "has_data": !p.series.points.is_empty(),
                "left_out": p.left_out,
            })
        })
        .collect();

    let data_json = serde_json::json!({
        "entity": name,
        "now": now,
        "panels": panels_json,
        "alerts": firing_intervals(&state, &name, now - 86_400, now),
    })
    .to_string()
    // Rendered raw inside <script>: a label value holding "</script>" must not close it.
    .replace('<', "\\u003c")
    .replace('>', "\\u003e")
    .replace('&', "\\u0026");

    // the summary card carries the weighted actions of
    // the page — the entity's active alerts, Acknowledge as the only primary
    // button. /alerts remains the silence admin page.
    let mut active_alerts = state
        .db
        .load_alert_states()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.entity == name && (s.state == "firing" || s.state == "acked"))
        .collect::<Vec<_>>();
    // most severe first, then newest; exactly one
    // primary — the first firing, non-info alert. The rest are secondary.
    let sev_rank = |sev: &str| match sev {
        "page" => 0,
        "warn" => 1,
        _ => 2,
    };
    active_alerts.sort_by(|a, b| {
        sev_rank(alert_sev(&state.cfg, &a.rule_id, &a.state))
            .cmp(&sev_rank(alert_sev(&state.cfg, &b.rule_id, &b.state)))
            .then(b.since.cmp(&a.since))
    });
    let primary_idx = active_alerts
        .iter()
        .position(|a| a.state == "firing" && alert_sev(&state.cfg, &a.rule_id, &a.state) != "info");
    let alert_rows: Vec<serde_json::Value> = active_alerts
        .iter()
        .enumerate()
        .map(|(i, a)| {
            serde_json::json!({
                "primary": Some(i) == primary_idx,
                "silenceable": silenceable(&state.cfg, &a.rule_id),
                "rule_id": a.rule_id,
                "entity": a.entity,
                "state": a.state,
                "summary": a.summary,
                // The feed's support line (e.g. "above the 68 °C comfort
                // line"), so the row says what the limit is.
                "desc": a.description,
                "when": fmt_ago(a.since, now),
                "since_clock": crate::narrate::clock(a.since),
                "acked_at": acked_clock(&state, a),
                "value_fmt": fmt_val(
                    a.value,
                    state
                        .cfg
                        .alerts
                        .rules
                        .iter()
                        .find(|r| r.id == a.rule_id)
                        .and_then(|r| r.unit.as_deref())
                        .unwrap_or(""),
                ),
                // the bar is the rule's severity, not
                // the state — a firing warn is amber, not red.
                "sev": alert_sev(&state.cfg, &a.rule_id, &a.state),
            })
        })
        .collect();
    // Deploy pill (DESIGN §5): newest deploy inside the visible span, from
    // the same JSONL that draws the chart ticks.
    let deploy = esnap
        .panels
        .iter()
        .find(|p| !p.series.deploys.is_empty())
        .and_then(|p| {
            p.series
                .deploys
                .iter()
                .filter(|(t, _)| *t >= cur - win_secs && *t <= cur)
                .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(t, l)| {
                    serde_json::json!({
                        // an unlabelled deploy reads "deployed at 07:08".
                        "label": if l == "deploy" { None } else { Some(l) },
                        "when": crate::narrate::clock(*t as i64),
                    })
                })
        })
        .unwrap_or(serde_json::Value::Null);

    // deep links land on a composed line.
    let landing = landing_line(&state, &name, &q, &snap);

    // the rail — same feed + entity list as home, active row marked.
    let rail = rail_ctx(
        &state,
        &snap,
        Some(&name),
        q.get("at").and_then(|v| v.parse::<i64>().ok()),
    );

    let mut ctx = serde_json::Map::new();
    ctx.insert("show_rail".into(), true.into());
    ctx.insert("tab_default".into(), "entity".into());
    // the bottom bar's entity button, named after the page.
    ctx.insert("entity_tab_name".into(), name.clone().into());
    ctx.insert("feed".into(), serde_json::Value::Array(rail.feed));
    ctx.insert(
        "feed_more".into(),
        serde_json::json!(rail.feed_rest.len().saturating_sub(TIER2_CAP)),
    );
    ctx.insert("feed_at".into(), serde_json::json!(rail.feed_at));
    ctx.insert("feed_acked".into(), rail.feed_acked);
    ctx.insert("feed_at_ts".into(), serde_json::json!(rail.feed_at_ts));
    ctx.insert("feed_rest".into(), serde_json::Value::Array(rail.feed_rest));
    // the rail's four sections.
    ctx.insert("rail_hosts".into(), serde_json::Value::Array(rail.hosts));
    ctx.insert(
        "rail_services".into(),
        serde_json::Value::Array(rail.services),
    );
    ctx.insert("rail_jobs".into(), serde_json::Value::Array(rail.jobs));
    // a host's services section — the rail's rows, filtered by host.
    if esnap.entity.kind == "host" {
        let services = host_services(&state, &rail.entities, &name);
        ctx.insert("services".into(), serde_json::Value::Array(services));
    }
    ctx.insert("entities".into(), serde_json::Value::Array(rail.entities));
    ctx.insert("landing".into(), landing);
    // S2: the form app.js posts a fragment link's token with.
    ctx.insert("ack_rule".into(), ack_rule(&state, &q, &name).into());
    ctx.insert(
        "alerts".into(),
        serde_json::Value::Array(alert_rows.clone()),
    );
    // the card leaves an acknowledged alert to its headline and the feed.
    ctx.insert(
        "sum_alerts".into(),
        alert_rows
            .iter()
            .filter(|a| a["state"] != "acked")
            .cloned()
            .collect::<Vec<_>>()
            .into(),
    );
    ctx.insert(
        "has_acked".into(),
        alert_rows
            .iter()
            .any(|a| a["state"] == "acked" && a["sev"] != "info")
            .into(),
    );
    ctx.insert("deploy".into(), deploy);
    ctx.insert("title".into(), name.clone().into());
    ctx.insert(
        "entity".into(),
        serde_json::json!({
            "name": esnap.entity.name,
            "kind": esnap.entity.kind,
            "desc": esnap.entity.desc,
            // the breadcrumb links a service back to its host.
            "host": esnap.entity.host,
            "stale": esnap.stale,
            // when a relayed entity's telemetry was last produced.
            "produced": esnap.produced_at.map(crate::narrate::clock),
            // a stale entity says when it was last
            // seen, whatever its alert state — a firing alert outranks
            // "stale" in the status word but must not hide the gap.
            "last_seen": last_seen_line(&state, &name, esnap.produced_at, now),
        }),
    );
    // the one card that matters — three headline
    // stats (host: cpu / memory / temperature; service: p95 / error rate /
    // request rate, until SLOs), and a headline: the most severe firing
    // alert's sentence, else "healthy".
    let wanted: &[&str] = if esnap.entity.kind == "host" {
        &["host.cpu", "host.mem", "host.temp"]
    } else {
        &["svc.p95", "svc.err", "svc.rate"]
    };
    let mut stats: Vec<serde_json::Value> = wanted
        .iter()
        .filter_map(|id| panels_ctx.iter().find(|p| p["id"] == *id))
        .map(|p| serde_json::json!({ "k": p["title"], "n": p["current_fmt"], "tone": p["tone"] }))
        .collect();
    if stats.is_empty() {
        stats = panels_ctx
            .iter()
            .take(3)
            .map(|p| serde_json::json!({ "k": p["title"], "n": p["current_fmt"], "tone": p["tone"] }))
            .collect();
    }
    let headline = alert_headline(&alert_rows).unwrap_or_else(|| {
        // a gap is not health.
        if stats.iter().all(|s| s["n"] == "—") {
            serde_json::json!({ "text": "no data", "tone": "" })
        } else {
            serde_json::json!({ "text": "healthy", "tone": "good" })
        }
    });
    // a scheduled service's card is its runs.
    let (stats, headline) = match &esnap.schedule {
        Some(sv) => {
            let (sched_stats, run_line, stages_ctx, sources_ctx) = schedule_ctx(sv, now);
            ctx.insert("stages".into(), serde_json::Value::Array(stages_ctx));
            ctx.insert("sources".into(), sources_ctx);
            ctx.insert("sched".into(), true.into());
            (sched_stats, alert_headline(&alert_rows).unwrap_or(run_line))
        }
        None => (stats, headline),
    };
    ctx.insert(
        "chart_marks".into(),
        panels_ctx.iter().any(|p| p["has_marks"] == true).into(),
    );
    ctx.insert("stats".into(), serde_json::Value::Array(stats));
    ctx.insert("headline".into(), headline);
    // each window SLO as one line — the promise, the count,
    // and what is left of the budget in days.
    let mut slos: Vec<serde_json::Value> = esnap
        .slos
        .iter()
        .map(|v| {
            let left = v.allowed_bad as i64 - v.bad as i64;
            let tone = if left < 0 { "bad" } else if left == 0 && v.bad > 0 { "warn" } else { "good" };
            let days = |n: i64| if n == 1 { "1 bad day".to_string() } else { format!("{n} bad days") };
            let count = match &v.since {
                Some(since) => format!("{} of {} days on time since {since}", v.good, v.counted),
                None => format!("{} of {} days on time", v.good, v.counted),
            };
            let budget = if left < 0 {
                format!("{} over budget", days(-left))
            } else {
                format!("{} left of {}", days(left), v.allowed_bad)
            };
            serde_json::json!({ "objective": v.objective, "count": count, "budget": budget, "tone": tone, "note": v.note })
        })
        .collect();
    // a ratio SLO joins the same list as one more
    // line — its objective, the budget left (and when it runs out), and
    // the bad requests of the last hour. A gap reads "not readable".
    for v in &esnap.ratio_slos {
        let count = match v.budget_left {
            Some(left) => {
                let pct = (left * 100.0).round() as i64;
                let mut c = if pct < 0 {
                    format!("over budget by {}%", -pct)
                } else {
                    format!("{}% of the budget left", pct)
                };
                if let Some(secs) = v.exhausted_in {
                    c.push_str(&format!(
                        ", gone in {}",
                        crate::poller::fmt_duration(secs as i64)
                    ));
                }
                c
            }
            None => "budget not readable".to_string(),
        };
        let budget = match v.bad_1h {
            Some(n) => {
                let n = n.round() as i64;
                if n == 1 {
                    "1 bad request in the last hour".to_string()
                } else {
                    format!("{n} bad requests in the last hour")
                }
            }
            None => "bad requests not readable".to_string(),
        };
        slos.push(serde_json::json!({ "objective": v.objective, "count": count, "budget": budget, "tone": v.tone, "note": serde_json::Value::Null }));
    }
    ctx.insert("slos".into(), serde_json::Value::Array(slos));
    // While an alert is active, the charts in trouble come first (bad, then
    // warn; otherwise catalog order), so the cause sits under the alert.
    let mut panels_ctx = panels_ctx;
    if alert_rows
        .iter()
        .any(|a| a["state"] == "firing" || a["state"] == "acked")
    {
        let rank = |p: &serde_json::Value| match p["tone"].as_str() {
            Some("bad") => 0,
            Some("warn") => 1,
            _ => 2,
        };
        panels_ctx.sort_by_key(rank);
    }
    // the Changes card — the
    // entity's reboots, kernel changes, pending reboots, deploys and runs
    // in the 24 h up to the page cursor, newest first, at most 5 rows.
    let cur_ts = cur as i64;
    let mut change_rows: Vec<(i64, String, bool, String)> = state
        .db
        .service_events_since(cur_ts - 86_400)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(e, class, at, status, note)| {
            (e == name && at <= cur_ts)
                .then(|| change_sentence(&e, &class, &status, &note, at, cur_ts))
                .flatten()
                .map(|(s, warn)| (at, s, warn, class))
        })
        .collect();
    change_rows.sort_by_key(|(at, _, _, _)| std::cmp::Reverse(*at));
    // a pending reboot stays warn only until a later reboot or flag row.
    let mut closed = false;
    for r in change_rows.iter_mut() {
        r.2 &= !closed;
        closed |= r.3 == "reboot" || r.3 == "reboot_required";
    }
    let change_total = change_rows.len();
    if change_total > 0 {
        let changes: Vec<serde_json::Value> = change_rows
            .iter()
            .take(5)
            .map(|(at, s, warn, _)| {
                serde_json::json!({ "sentence": s, "clock": crate::narrate::clock(*at), "warn": warn })
            })
            .collect();
        ctx.insert("changes".into(), serde_json::Value::Array(changes));
        ctx.insert("changes_count".into(), change_total.into());
        ctx.insert(
            "changes_more".into(),
            (change_total as i64).saturating_sub(5).into(),
        );
    }
    // the Units card, straight from
    // the snapshot — the poller already ran the unit queries this pass and
    // leaves it None on a data gap, so a gap never reads as healthy here.
    if let Some(u) = &esnap.units {
        // a failed unit's row carries the journal captured for this
        // failure: a record no older than the open alert that names the unit
        // (a gap or an earlier run's record shows none).
        let host = crate::capture::host_of(&state.db, &name);
        let sources = state.cfg.captures() || state.logs.any();
        let open: Vec<crate::db::AlertState> = match &host {
            Some(_) if sources && u.tone == "bad" => state
                .db
                .load_alert_states()
                .unwrap_or_default()
                .into_iter()
                .filter(|a| a.entity == name)
                .collect(),
            _ => Vec::new(),
        };
        let mut rows: Vec<serde_json::Value> = Vec::new();
        // A store that failed once isn't asked again on this page, so a hung
        // store costs one timeout, not one per failed unit.
        let mut store_err: Option<String> = None;
        for t in &u.rows {
            // a row "… failed on <host>" is another host's, whose
            // captures this host's folder doesn't hold: no journal line.
            let unit = t.strip_suffix(" failed");
            // The open alert naming this unit bounds the record; with none,
            // the row says nothing about a journal either way.
            let since = unit.and_then(|unit| {
                open.iter()
                    .filter(|a| crate::capture::names(&a.summary, unit))
                    .map(|a| a.pending_since.unwrap_or(a.since).min(a.since))
                    .min()
            });
            let dir = host.as_deref().and_then(|h| state.cfg.capture_dir(h));
            let mut journal = match (dir, &host, unit, since) {
                (Some(dir), Some(h), Some(unit), Some(since)) => {
                    crate::capture::records_for(&dir, h, unit, since)
                        .into_iter()
                        .find(|r| r["unit"].as_str() == Some(unit))
                }
                _ => None,
            };
            // stage 2: no capture record (db1 has none), so the run
            // the collector shipped, from the day before the alert; a store
            // that doesn't answer says so rather than reading as no journal.
            if let (None, Some(store), Some(h), Some(unit), Some(since)) =
                (&journal, state.logs_open(&name), &host, unit, since)
            {
                let now = chrono::Utc::now().timestamp();
                if store_err.is_none() {
                    match crate::capture::from_logs(
                        &store.http,
                        &store.base,
                        h,
                        unit,
                        since - 86_400,
                        now,
                    )
                    .await
                    {
                        Ok(r) => journal = r,
                        Err(e) => store_err = Some(format!("the logs store didn't answer: {e}")),
                    }
                }
                if let Some(e) = &store_err {
                    journal = Some(serde_json::json!({"unit": unit, "error": e}));
                }
            }
            let failed = since.is_some();
            let journal = journal.map(|r| unit_journal_view(&r));
            rows.push(serde_json::json!({"t": t, "failed": failed, "journal": journal}));
        }
        ctx.insert(
            "units".into(),
            serde_json::json!({
                "status": u.status,
                "tone": u.tone,
                "rows": rows,
                "summary": u.summary,
            }),
        );
    }
    // the Facts card — the
    // service's newest status report's key/value facts, straight from
    // report_state; no backend queries, same row the
    // `service_facts` tool reads. The card appears only when it has
    // something to show (DESIGN §5: never an empty frame).
    if esnap.entity.kind == "service" {
        let report = state
            .cfg
            .services
            .iter()
            .find(|s| s.name == name)
            .and_then(|s| s.report.as_ref());
        let row = state.db.get_report_state(&name).ok().flatten();
        if let (
            Some(rep),
            Some((generated_at, _contract, _build, reachable, facts_json, _updated)),
        ) = (report, row)
        {
            let age = fmt_ago(generated_at, now);
            let stale = now.saturating_sub(generated_at) > rep.max_age.secs();
            // The reporter could not reach the service: no facts, one line.
            let note =
                (!reachable).then(|| "The reporter could not reach the service.".to_string());
            let pairs = note
                .is_none()
                .then(|| {
                    facts_json
                        .as_deref()
                        .and_then(|f| serde_json::from_str::<OrderedPairs>(f).ok())
                })
                .flatten()
                .filter(|OrderedPairs(pairs)| pairs.iter().any(|(k, _)| k != "v"));
            if note.is_some() || pairs.is_some() {
                let rows: Vec<serde_json::Value> = pairs
                    .map(|OrderedPairs(pairs)| {
                        pairs
                            .iter()
                            .filter(|(k, _)| k != "v")
                            .take(20)
                            .map(
                                |(k, v)| serde_json::json!({ "key": k, "value": fact_value(k, v) }),
                            )
                            .collect()
                    })
                    .unwrap_or_default();
                // The age without " ago": "Facts are 2h old; …" (DESIGN §5).
                let stale_prose = stale.then(|| {
                    format!(
                        "Facts are {} old; the service may have stopped reporting.",
                        age.trim_end_matches(" ago")
                    )
                });
                ctx.insert(
                    "facts".into(),
                    serde_json::json!({
                        "title": format!("What {name} reports"),
                        "age": age,
                        "stale": stale,
                        "stale_prose": stale_prose,
                        "note": note,
                        "rows": rows,
                    }),
                );
            }
        }
    }
    // the Jobs card — the service's declared jobs,
    // straight from the snapshot. Rows exist only for jobs whose data is
    // not a gap, so the card never reads healthy on missing data.
    if !esnap.jobs.is_empty() {
        let warn_n = esnap.jobs.iter().filter(|r| r.warn).count();
        ctx.insert(
            "jobs".into(),
            serde_json::json!({
                "status": if warn_n == 0 {
                    "on time".to_string()
                } else if warn_n == 1 {
                    "1 overdue".to_string()
                } else {
                    format!("{warn_n} need attention")
                },
                "tone": if warn_n == 0 { "good" } else { "warn" },
                "rows": esnap.jobs.iter().map(|r| serde_json::json!({ "sentence": r.sentence, "warn": r.warn })).collect::<Vec<_>>(),
            }),
        );
    }
    // charts with no data become one sentence.
    let nodata: Vec<&str> = panels_ctx
        .iter()
        .filter(|p| p["has_data"] == false && p["left_out"] == false)
        .filter_map(|p| p["title"].as_str())
        .collect();
    if !nodata.is_empty() {
        let list = match nodata.split_last() {
            Some((last, [])) => last.to_string(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
            None => String::new(),
        };
        ctx.insert(
            "nodata".into(),
            format!("No data yet from {name} for {list}.").into(),
        );
    }
    // a chart the budget left out keeps its card and says why.
    ctx.insert(
        "left_out".into(),
        format!(
            "Not drawn this pass: Curlew's {} queries per pass were all used.",
            state.cfg.poll.max_queries_per_pass
        )
        .into(),
    );
    ctx.insert("panels".into(), serde_json::Value::Array(panels_ctx));
    ctx.insert("has_scrub".to_string(), (!esnap.panels.is_empty()).into());
    ctx.insert("data_json".into(), serde_json::Value::String(data_json));
    // logs layer + the 15 m / 1 h / 6 h detail window (DESIGN §3).
    let logs_on = state.logs_open(&name).is_some();
    ctx.insert("logs_on".into(), logs_on.into());
    ctx.insert("has_window".into(), logs_on.into());
    // rendered as the home stage. The feed stays the mobile default;
    // an all-clear fleet gets its one line above the entity.
    if let Some(mode) = q.get("__home") {
        ctx.insert("tab_default".into(), "feed".into());
        ctx.insert("title".into(), "fleet".into());
        ctx.insert("nav".into(), "fleet".into());
        if mode == "ok" {
            ctx.insert(
                "fleet_ok".into(),
                "All clear — nothing firing for any entity.".into(),
            );
        }
    }
    render(&state, "entity.html", &mut ctx)
}

async fn alerts_page(State(state): State<AppState>) -> Response {
    let now = chrono::Utc::now().timestamp();
    let mut active: Vec<AlertState> = state
        .db
        .load_alert_states()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.state != "absent" && s.state != "resolved")
        .collect();
    active.sort_by_key(|a| std::cmp::Reverse(a.since));

    let active_rows: Vec<serde_json::Value> = active
        .iter()
        .map(|a| {
            serde_json::json!({
                "rule_id": a.rule_id,
                "entity": a.entity,
                "state": a.state,
                "summary": a.summary,
                "when": fmt_ago(a.since, now),
                "acked_at": acked_clock(&state, a),
                "value_fmt": fmt_val(
                    a.value,
                    state
                        .cfg
                        .alerts
                        .rules
                        .iter()
                        .find(|r| r.id == a.rule_id)
                        .and_then(|r| r.unit.as_deref())
                        .unwrap_or(""),
                ),
                // the bar is the rule's severity, not
                // the state — a firing warn is amber, not red.
                "sev": alert_sev(&state.cfg, &a.rule_id, &a.state),
                // Make explicit when the low-traffic guard is
                // skipped (rule has no samples_expr). The synthetic backend
                // rule is not in the config, so it is not so marked.
                "guard_off": state
                    .cfg
                    .alerts
                    .rules
                    .iter()
                    .any(|r| r.id == a.rule_id && r.samples_expr.is_none()),
            })
        })
        .collect();

    let silences = state.db.all_silences(now, 20).unwrap_or_default();
    // a wildcard silence skips rules marked silence = "never"; say so.
    let any_never = state
        .cfg
        .alerts
        .rules
        .iter()
        .any(|r| r.silence == crate::config::SilencePolicy::Never);
    let except = if any_never {
        " except rules that cannot be silenced"
    } else {
        ""
    };
    let silence_rows: Vec<serde_json::Value> = silences
        .iter()
        .map(|s| {
            let target = if s.rule_id.is_empty() && s.entity.is_empty() {
                format!("everything{except}")
            } else if s.entity.is_empty() {
                format!("rule {}", s.rule_id)
            } else if s.rule_id.is_empty() {
                format!("entity {}{except}", s.entity)
            } else {
                format!("{}/{}", s.rule_id, s.entity)
            };
            // one stored before the rule was marked never applies.
            let target = if !s.rule_id.is_empty() && !silenceable(&state.cfg, &s.rule_id) {
                format!("{target} (ignored: this rule cannot be silenced)")
            } else {
                target
            };
            serde_json::json!({
                "id": s.id,
                "target": target,
                "comment": s.comment,
                "ends_when": fmt_ts_full(s.ends),
                "active": s.ends > now,
            })
        })
        .collect();

    let rules: Vec<serde_json::Value> = state
        .cfg
        .alerts
        .rules
        .iter()
        // a rule that cannot be silenced is not offered.
        .filter(|r| r.silence != crate::config::SilencePolicy::Never)
        .map(|r| serde_json::json!({ "id": r.id }))
        .collect();
    let entities = state.db.list_entities().unwrap_or_default();
    let entity_names: Vec<String> = entities.iter().map(|e| e.name.clone()).collect();

    // entities that left the main list (entity_visible)
    // must stay findable here, not only by URL. Newest last-seen first.
    let mut hidden: Vec<&crate::db::Entity> = entities
        .iter()
        .filter(|e| !entity_visible(e, &state.cfg, now))
        .collect();
    hidden.sort_by_key(|e| -e.last_seen);
    let hidden_rows: Vec<serde_json::Value> = hidden
        .iter()
        .map(|e| {
            serde_json::json!({
                "name": e.name,
                "s": format!("{} · last seen {} · hidden after {} days stale",
                    e.kind, fmt_ago(e.last_seen, now), state.cfg.discovery.stale_visible_days),
            })
        })
        .collect();

    // one row per alert episode, its transitions in a line
    // ("pending 05:59 · firing 06:01 · resolved 06:03"); 8 rows, newest first.
    let mut events = state.db.recent_events(60).unwrap_or_default();
    let window_full = events.len() == 60;
    events.reverse();
    let mut open: std::collections::HashMap<(String, String), usize> = Default::default();
    let mut episodes: Vec<Vec<&crate::db::AlertEvent>> = Vec::new();
    for e in &events {
        let key = (e.rule_id.clone(), e.entity.clone());
        let i = *open.entry(key.clone()).or_insert_with(|| {
            episodes.push(Vec::new());
            episodes.len() - 1
        });
        episodes[i].push(e);
        if e.state == "resolved" {
            open.remove(&key);
        }
    }
    let mut episodes: Vec<(usize, Vec<&crate::db::AlertEvent>)> =
        episodes.into_iter().enumerate().collect();
    episodes.sort_by_key(|(i, ep)| std::cmp::Reverse((ep.last().map_or(0, |e| e.at), *i)));
    let event_rows: Vec<serde_json::Value> = episodes
        .iter()
        .take(8)
        .filter_map(|(_, ep)| {
            let last = ep.last()?;
            let sev = match last.state.as_str() {
                "firing" => "page",
                "resolved" => "ok",
                _ => "info",
            };
            let trail: Vec<String> = ep
                .iter()
                .map(|e| format!("{} {}", e.state, fmt_ts_full(e.at)))
                .collect();
            Some(serde_json::json!({
                "summary": last.summary,
                "trail": trail.join(" · "),
                "sev": sev,
            }))
        })
        .collect();
    let n = episodes.len().saturating_sub(8);
    let ctx_more_events = match (n, window_full) {
        (0, false) => String::new(),
        (n, false) => format!("+ {n} more"),
        (n, true) => format!("+ {n} more and older"),
    };

    // rule instances the last pass could not query within the budget
    // are a sentence on the page, not only a log line.
    let skipped: Vec<serde_json::Value> = state
        .cache
        .get()
        .rules_skipped
        .iter()
        .map(|s| serde_json::json!({ "summary": s.summary }))
        .collect();

    let mut ctx = serde_json::Map::new();
    ctx.insert("title".into(), "alerts".into());
    ctx.insert("nav".into(), "alerts".into());
    ctx.insert("active".into(), serde_json::Value::Array(active_rows));
    ctx.insert("skipped".into(), serde_json::Value::Array(skipped));
    ctx.insert("silences".into(), serde_json::Value::Array(silence_rows));
    ctx.insert("rules".into(), serde_json::Value::Array(rules));
    ctx.insert("entity_names".into(), serde_json::json!(entity_names));
    ctx.insert("hidden".into(), serde_json::Value::Array(hidden_rows));
    ctx.insert("events".into(), serde_json::Value::Array(event_rows));
    ctx.insert("events_more".into(), ctx_more_events.into());
    render(&state, "alerts.html", &mut ctx)
}

/* ---------------- actions ---------------- */

#[derive(Deserialize)]
struct TokenQ {
    token: Option<String>,
}

/// the deep-link ack is mesh/LAN only. True for IPv4 loopback,
/// RFC 1918 and the Tailscale CGNAT range 100.64.0.0/10; for IPv6 loopback,
/// ULA (fc00::/7, which covers Tailscale's fd7a:115c:a1e0::/48) and
/// link-local. An IPv4-mapped IPv6 address is judged by its embedded v4.
/// `pub` for the range-edge tests in tests/web_test.rs.
pub fn mesh_or_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4_lan(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4_lan(v4),
            None => {
                let s = v6.segments();
                v6.is_loopback() // ::1
                    || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 ULA
                    || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
            }
        },
    }
}

fn v4_lan(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 127 // 127.0.0.0/8 loopback
        || o[0] == 10 // 10.0.0.0/8
        || (o[0] == 172 && (16..=31).contains(&o[1])) // 172.16.0.0/12
        || (o[0] == 192 && o[1] == 168) // 192.168.0.0/16
        || (o[0] == 100 && (64..=127).contains(&o[1])) // 100.64.0.0/10 Tailscale CGNAT
}

/// with `[sign_in]` set, the UI's writes are served only
/// on its socket, where nginx's forward-auth always sets `Remote-User`.
async fn write_gate(State(state): State<AppState>, req: Request, next: Next) -> Response {
    // A browser names where a request came from; a write from another site's page rides the sign-in cookie, so
    // refuse it (modern-web-guidance security §3.7). Non-browser clients send no header and pass to the checks below.
    if let Some(site) = req.headers().get("sec-fetch-site") {
        if !matches!(site.as_bytes(), b"same-origin" | b"none") {
            return (
                StatusCode::FORBIDDEN,
                "Changes to Curlew can only be made from Curlew's own pages.",
            )
                .into_response();
        }
    }
    let Some(s) = &state.cfg.sign_in else {
        return next.run(req).await;
    };
    if !state.on_sign_in {
        return (
            StatusCode::FORBIDDEN,
            format!(
                "Acknowledging, silencing and pinning work only at {} after signing in.",
                s.url
            ),
        )
            .into_response();
    }
    let mut users = req.headers().get_all("remote-user").iter();
    match (users.next(), users.next()) {
        (Some(u), None) if u.as_bytes() == s.user.as_bytes() => next.run(req).await,
        _ => (
            StatusCode::FORBIDDEN,
            format!("Only {} can change alerts, silences and pins here.", s.user),
        )
            .into_response(),
    }
}

/// the gate in front of `POST /mcp`. The source check
/// comes first — a leaked token is useless outside the mesh — then the Bearer
/// token. A good token is touched (at most once a minute, the db layer
/// guards it) and its row is put into the request extensions so the MCP tool
/// handlers can pick it up as `db::AgentTokenRow`.
async fn mcp_auth(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    mut req: Request,
    next: Next,
) -> Response {
    if !peer.is_some_and(|Extension(ConnectInfo(addr))| mesh_or_lan(addr.ip())) {
        return (StatusCode::FORBIDDEN, "forbidden: mesh or LAN only").into_response();
    }
    match bearer_row(&state, &req) {
        Ok(row) => {
            req.extensions_mut().insert(row);
            next.run(req).await
        }
        Err(r) => *r,
    }
}

/// with `[agents] require_token`, every TCP route needs an agent
/// bearer (mcp_auth's lookup, without its source check: nginx fences the
/// network). Exempt: `/healthz`, `/events/deploy` (its own token) and `/mcp`
/// (mcp_auth, so it is looked up once). The sign-in socket is the people door.
async fn token_gate(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    req: Request,
    next: Next,
) -> Response {
    let exempt = matches!(
        req.uri().path(),
        "/healthz" | "/events/deploy" | "/units/capture" | "/mcp"
    );
    if !state.on_sign_in {
        // before require_token, a presented bearer is looked up (never refused), so the log proves it.
        // Exempt routes check their own tokens (and audit them once).
        let token = (!exempt
            && !state.cfg.agents.require_token
            && req.headers().contains_key(header::AUTHORIZATION))
        .then(|| bearer_row(&state, &req).map_or("invalid".into(), |r| r.name));
        note_reader(peer.map(|Extension(ConnectInfo(a))| a.ip()), &req, token);
    }
    if state.on_sign_in || !state.cfg.agents.require_token || exempt {
        return next.run(req).await;
    }
    match bearer_row(&state, &req) {
        // the UI's pages span the fleet, so only a token for every entity opens them;
        // /metrics is Curlew's own counters (db1's heartbeat reads it).
        Ok(row) if row.reads_all() || req.uri().path() == "/metrics" => next.run(req).await,
        Ok(_) => (
            StatusCode::FORBIDDEN,
            "this token reads only its own entities, through /mcp",
        )
            .into_response(),
        Err(r) => *r,
    }
}

/// before `require_token`, who reads `bind`: each new (caller, route, bearer or not,
/// and the bearer's token name or "invalid") is logged once per process, at info, for the owner to check.
fn note_reader(ip: Option<std::net::IpAddr>, req: &Request, token: Option<String>) {
    type Key = (Option<std::net::IpAddr>, String, bool, Option<String>);
    static SEEN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<Key>>> =
        std::sync::LazyLock::new(Default::default);
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or_else(|| req.uri().path().to_string(), |m| m.as_str().to_string());
    let bearer = req.headers().contains_key(header::AUTHORIZATION);
    let new = SEEN.lock().unwrap_or_else(|p| p.into_inner()).insert((
        ip,
        route.clone(),
        bearer,
        token.clone(),
    ));
    if new {
        let caller = ip.map_or("unknown".to_string(), |i| i.to_string());
        let token = token.as_deref().unwrap_or("-");
        tracing::info!(%caller, %route, bearer, %token, "bind reader");
    }
}

/// The agent token row for this request's `Authorization: Bearer`. A good
/// token is touched (at most once a minute, the db layer guards it); a
/// denied one whose prefix is recognisable is audited (AGENTIF §5.1).
fn bearer_row(state: &AppState, req: &Request) -> Result<crate::db::AgentTokenRow, Box<Response>> {
    let now = chrono::Utc::now().timestamp();
    let bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .ok_or_else(|| Box::new(unauthorized()))?;
    match state.db.agent_token_lookup(&agents::hash(bearer), now) {
        Ok(Some(row)) => {
            if let Err(e) = state.db.agent_token_touch(row.id, now) {
                tracing::error!(error = %e, "agent_token_touch failed");
            }
            Ok(row)
        }
        Ok(None) => {
            // The audit keeps the prefix, never the token.
            if let Some((id, prefix)) = denied_by_prefix(&state.db, bearer, now) {
                if let Err(e) = state
                    .db
                    .agent_call_insert(now, id, "auth", &prefix, 0, 0, "denied")
                {
                    tracing::error!(error = %e, "denied audit row failed");
                }
            }
            Err(Box::new(unauthorized()))
        }
        Err(e) => {
            tracing::error!(error = %e, "agent token lookup failed");
            Err(Box::new(
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response(),
            ))
        }
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        "unauthorized",
    )
        .into_response()
}

/// The still-stored row this `cwa_` token (unknown to `agent_token_lookup`,
/// i.e. revoked or expired) belongs to: its id and 8-hex prefix. The newest
/// row when a rotation left several with the same prefix. `None` when the
/// token is not in the `cwa_<8 hex>…` shape or no row matches.
fn denied_by_prefix(db: &Db, token: &str, now: i64) -> Option<(i64, String)> {
    let hex = token.strip_prefix("cwa_")?;
    let prefix: String = hex.chars().take(8).collect();
    if prefix.len() != 8 || !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    db.agent_token_list(now)
        .ok()?
        .into_iter()
        .filter(|t| t.prefix == prefix)
        .max_by_key(|t| t.created_at)
        .map(|t| (t.id, t.prefix))
}

/// Deep link from a push notification: single-use ack token.
async fn token_ack(
    State(state): State<AppState>,
    Query(q): Query<TokenQ>,
    Path((rule_id, entity)): Path<(String, String)>,
    // `Extension` (not `ConnectInfo` directly) so a missing peer is `None`
    // rather than a rejection: tests build requests without connect info.
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: axum::http::HeaderMap,
) -> Response {
    // on the sign-in socket there is no TCP peer; the check is
    // the sign-in gate's (nginx's forward-auth sets `Remote-User`).
    if state.on_sign_in {
        let user = state.cfg.sign_in.as_ref().map(|s| s.user.as_bytes());
        let mut users = headers.get_all("remote-user").iter();
        if !matches!((users.next(), users.next(), user), (Some(u), None, Some(want)) if u.as_bytes() == want)
        {
            return (StatusCode::FORBIDDEN, "Sign in to acknowledge.").into_response();
        }
    // the deep link is LAN/tailnet only. The peer is the TCP
    // connect info; X-Forwarded-For and any other header are never trusted.
    // A 403 here does not consume the token, so a later LAN tap still works.
    } else if !peer.is_some_and(|Extension(ConnectInfo(addr))| mesh_or_lan(addr.ip())) {
        return (
            StatusCode::FORBIDDEN,
            "Acknowledging from a notification works only from the LAN or the tailnet.",
        )
            .into_response();
    }
    let Some(tok) = q.token else {
        // S2: a fragment link reaches here without its token; the
        // browser keeps `#token=` across this redirect for the page to post.
        if !state.db.alert_known(&rule_id, &entity).unwrap_or(false) {
            return axum::response::Redirect::to("/alerts").into_response();
        }
        return axum::response::Redirect::to(&format!("/entity/{entity}?ack={rule_id}"))
            .into_response();
    };
    if ack_by_token(&state, &tok, &rule_id, &entity) {
        // D8: the tap lands on the entity page with an
        // "acknowledged: …" landing line, not a bounce to /alerts.
        return axum::response::Redirect::to(&format!("/entity/{entity}?land={rule_id}"))
            .into_response();
    }
    axum::response::Redirect::to("/alerts").into_response()
}

/// S2: the rule the page's ack form posts to, only when it is an
/// alert Curlew knows on this entity: `?ack=` must never steer the form's
/// auto-POST at another write (DG round, 1 Dec, must-fix 1).
fn ack_rule(
    state: &AppState,
    q: &std::collections::HashMap<String, String>,
    entity: &str,
) -> Option<String> {
    q.get("ack")
        .filter(|r| state.db.alert_known(r, entity).unwrap_or(false))
        .cloned()
}

/// Consumes a notification's ack token and acks what it lists; true when an
/// alert was acked. A token may list several rules of one
/// entity. It is valid when the entity matches and the path rule is in the
/// list; every listed rule is then acked (non-firing ones are skipped).
fn ack_by_token(state: &AppState, tok: &str, rule_id: &str, entity: &str) -> bool {
    let Some((rule_ids, ent)) = state.pushover.consume_ack_token(tok) else {
        return false;
    };
    if ent != entity || !rule_ids.iter().any(|r| r == rule_id) {
        return false;
    }
    let now = chrono::Utc::now().timestamp();
    let mut any = false;
    for rid in &rule_ids {
        match alert::ack(&state.db, rid, &ent, now, "acknowledged from notification") {
            Ok(true) => any = true,
            Ok(false) => {} // not firing: skip
            Err(e) => tracing::error!(rule = %rid, entity = %ent, error = %e, "token ack failed"),
        }
    }
    any
}

/// App-relative path+query of the Referer, when present. An ack or silence
/// posted from an entity page round-trips to that page instead of
/// bouncing to /alerts; only the path is taken, so it cannot redirect off-site.
fn referer_path(headers: &axum::http::HeaderMap) -> Option<String> {
    let v = headers.get(axum::http::header::REFERER)?.to_str().ok()?;
    let v = v.rsplit("://").next().unwrap_or(v);
    let rest: String = v.split('/').skip(1).collect::<Vec<_>>().join("/");
    // "//host" would leave the site, and browsers drop tabs and read "\" as "/".
    if rest.is_empty()
        || rest.starts_with('/')
        || rest.contains(|c: char| c.is_control() || c == '\\')
    {
        None
    } else {
        Some(format!("/{rest}"))
    }
}

/// "18:30 GMT" ("3 Oct 18:30 GMT" when older) for an
/// acked alert's line; empty otherwise.
fn acked_clock(state: &AppState, a: &AlertState) -> String {
    if a.state != "acked" {
        return String::new();
    }
    let at = state
        .db
        .acked_at(&a.rule_id, &a.entity)
        .ok()
        .flatten()
        .unwrap_or(a.since);
    // An ack days old names its day, as the feed does.
    fmt_ts_full(at)
}

fn back_redirect(headers: &axum::http::HeaderMap, fallback: &str) -> Response {
    let target = referer_path(headers).unwrap_or_else(|| fallback.to_string());
    axum::response::Redirect::to(&target).into_response()
}

async fn ack(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((rule_id, entity)): Path<(String, String)>,
    form: Result<Form<TokenQ>, axum::extract::rejection::FormRejection>,
) -> Response {
    // S2: the entity page posts a fragment link's token here.
    if let Ok(Form(TokenQ { token: Some(tok) })) = form {
        let to = if ack_by_token(&state, &tok, &rule_id, &entity) {
            "land"
        } else {
            "ackfail"
        };
        return axum::response::Redirect::to(&format!("/entity/{entity}?{to}={rule_id}"))
            .into_response();
    }
    let now = chrono::Utc::now().timestamp();
    match alert::ack(
        &state.db,
        &rule_id,
        &entity,
        now,
        "acknowledged from web ui",
    ) {
        Ok(true) => back_redirect(&headers, "/alerts"),
        // Already acked or resolved (a double tap, a stale page): the page
        // it came from shows the alert's state. An unknown alert conflicts.
        Ok(false) if state.db.alert_known(&rule_id, &entity).unwrap_or(false) => {
            back_redirect(&headers, "/alerts")
        }
        Ok(false) => (StatusCode::CONFLICT, "no such alert").into_response(),
        Err(e) => {
            tracing::error!(error = %e, "ack failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to acknowledge alert",
            )
                .into_response()
        }
    }
}

/// An acked alert's Undo (on the item since 11 Nov, the owner). Not
/// acked any more (resolved, or undone twice) conflicts, and the page says so.
async fn unack(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path((rule_id, entity)): Path<(String, String)>,
) -> Response {
    let now = chrono::Utc::now().timestamp();
    match alert::unack(
        &state.db,
        &rule_id,
        &entity,
        now,
        "acknowledgement undone from web ui",
    ) {
        Ok(true) => back_redirect(&headers, "/alerts"),
        Ok(false) => (
            StatusCode::CONFLICT,
            "That alert is no longer acknowledged.",
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "unack failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to undo the acknowledgement",
            )
                .into_response()
        }
    }
}

#[derive(Deserialize)]
struct SilenceForm {
    rule_id: Option<String>,
    entity: Option<String>,
    duration: Option<String>,
    comment: Option<String>,
}

/// false for a rule marked `silence = "never"`; built-in rules
/// (not in the config) stay silenceable.
fn silenceable(cfg: &crate::config::Config, rule_id: &str) -> bool {
    !cfg.alerts
        .rules
        .iter()
        .any(|r| r.id == rule_id && r.silence == crate::config::SilencePolicy::Never)
}

async fn silence_create(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Form(f): Form<SilenceForm>,
) -> Response {
    let now = chrono::Utc::now().timestamp();
    let dur: i64 = f
        .duration
        .as_deref()
        .and_then(|d| d.parse().ok())
        .unwrap_or(14400)
        .clamp(300, 7 * 86400);
    let rule_id = f.rule_id.unwrap_or_default();
    let entity = f.entity.unwrap_or_default();
    let comment = f.comment.unwrap_or_default();
    // a `silence = "never"` rule is refused here; a wildcard silence
    // is stored but the poller skips such rules.
    if !silenceable(&state.cfg, &rule_id) {
        return (
            StatusCode::FORBIDDEN,
            format!("Rule {rule_id} cannot be silenced: its owner marked it silence = \"never\"."),
        )
            .into_response();
    }
    match state
        .db
        .add_silence(&rule_id, &entity, &comment, now, now + dur, now)
    {
        // the page's script asks for the id, for its Undo.
        Ok(id)
            if headers
                .get(axum::http::header::ACCEPT)
                .is_some_and(|v| v.as_bytes().starts_with(b"application/json")) =>
        {
            Json(serde_json::json!({ "id": id })).into_response()
        }
        Ok(_) => back_redirect(&headers, "/alerts"),
        Err(e) => {
            tracing::error!(error = %e, "silence insert failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to create silence",
            )
                .into_response()
        }
    }
}

async fn silence_remove(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    if let Err(e) = state.db.remove_silence(id) {
        tracing::warn!(error = %e, "silence remove failed");
    }
    axum::response::Redirect::to("/alerts").into_response()
}

/* ---------------- api + static assets ---------------- */

async fn snapshot_api(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.cache.get().as_ref().clone())
}

/// query params as strings so a bad number is our 400, not the
/// extractor's.
#[derive(Deserialize)]
struct AlertEventsQuery {
    from: Option<String>,
    to: Option<String>,
    limit: Option<String>,
    after: Option<String>,
}

async fn alert_events_api(
    State(state): State<AppState>,
    Query(q): Query<AlertEventsQuery>,
) -> Response {
    // the relay's cursor (`after`, with `from`
    // after a restore). Each event carries its id, its rule's owner and
    // severity ("" when the rule is gone).
    if let Some(a) = q.after {
        let Ok(after) = a.parse::<i64>() else {
            return (StatusCode::BAD_REQUEST, "after must be an event id").into_response();
        };
        let Ok(from) = q.from.as_deref().unwrap_or("0").parse::<i64>() else {
            return (StatusCode::BAD_REQUEST, "from must be unix seconds").into_response();
        };
        let (rows, max_id) = match state.db.events_after(after, from, 200) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "alert-events query failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
            }
        };
        let events: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|(id, e)| {
                // By id alone: a `__host__` rule's events carry the host.
                let rule = state.cfg.alerts.rules.iter().find(|r| r.id == e.rule_id);
                let mut v = serde_json::json!(e);
                // The relay never forwards an alert's words, so it isn't given them.
                if let Some(o) = v.as_object_mut() {
                    o.remove("summary");
                    o.remove("description");
                }
                v["id"] = id.into();
                v["owner"] = rule.map_or("", |r| state.cfg.owner_of(r, &e.entity)).into();
                v["severity"] = rule.map_or("", |r| r.severity.as_str()).into();
                // a failed unit's journal as counts only, never its lines.
                let host = crate::capture::host_of(&state.db, &e.entity);
                let dir = host.as_deref().and_then(|h| state.cfg.capture_dir(h));
                if let (Some(dir), "firing", Some(h)) = (dir, e.state.as_str(), &host) {
                    // A capture that failed has no lines to count: no journal key.
                    let recs = crate::capture::records_for(&dir, h, &e.summary, e.at);
                    if let Some((r, lines)) =
                        recs.first().and_then(|r| Some((r, r["lines"].as_array()?)))
                    {
                        v["journal"] = serde_json::json!({
                            "lines": lines.len(),
                            "redacted": r["redacted"].as_u64().unwrap_or(0),
                        });
                    }
                }
                v
            })
            .collect();
        return Json(serde_json::json!({ "after": after, "max_id": max_id, "events": events }))
            .into_response();
    }
    let now = chrono::Utc::now().timestamp();
    let to = match q.to {
        None => now,
        Some(s) => match s.parse::<i64>() {
            Ok(v) => v,
            Err(_) => return (StatusCode::BAD_REQUEST, "to must be unix seconds").into_response(),
        },
    };
    let from = match q.from {
        None => to - 86_400,
        Some(s) => match s.parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return (StatusCode::BAD_REQUEST, "from must be unix seconds").into_response()
            }
        },
    };
    if from >= to {
        return (StatusCode::BAD_REQUEST, "from must be earlier than to").into_response();
    }
    let limit = match q.limit {
        None => 5_000,
        Some(s) => match s.parse::<usize>() {
            Ok(v) => v.clamp(1, 20_000),
            Err(_) => {
                return (StatusCode::BAD_REQUEST, "limit must be a whole number").into_response()
            }
        },
    };
    let events = match state.db.events_between(from, to, None, None, limit) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!(error = %e, "alert-events query failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "db error").into_response();
        }
    };
    Json(serde_json::json!({ "from": from, "to": to, "events": events })).into_response()
}

/* ---------------- self-metrics + out-of-cache series ---------------- */

/// Build identity uses Curlew settings first, then the build service values.
/// Missing labels are reported as unknown. The schema comes from the database code.
pub fn build_info() -> String {
    format!(
        "release={} commit={} schema={}",
        first_set(
            option_env!("CURLEW_BUILD_RELEASE"),
            option_env!("GSHANK_RELEASE")
        ),
        first_set(
            option_env!("CURLEW_BUILD_COMMIT"),
            option_env!("GSHANK_COMMIT")
        ),
        crate::db::schema_step()
    )
}

/// the footer's "Curlew v0.8.19 · ca1095f · schema 8".
fn build_line() -> String {
    let release = first_set(
        option_env!("CURLEW_BUILD_RELEASE"),
        option_env!("GSHANK_RELEASE"),
    );
    let commit = first_set(
        option_env!("CURLEW_BUILD_COMMIT"),
        option_env!("GSHANK_COMMIT"),
    );
    let short = commit.get(..7).unwrap_or(commit);
    format!(
        "Curlew {release} · {short} · schema {}",
        crate::db::schema_step()
    )
}

/// "https://curlew.home.example/x" -> "home.example".
pub fn menu_domain(url: &str) -> Option<&str> {
    let host = url.split("://").nth(1)?.split(['/', ':']).next()?;
    host.split_once('.')
        .map(|(_, d)| d)
        .filter(|d| d.contains('.'))
}

/// The first value that is set and non-empty, else "unknown".
pub fn first_set<'a>(a: Option<&'a str>, b: Option<&'a str>) -> &'a str {
    a.into_iter()
        .chain(b)
        .find(|v| !v.is_empty())
        .unwrap_or("unknown")
}

/// Which build is serving, for a deploy's health step, and once a pass has
/// finished its time: a tokenless liveness read when `/metrics` needs one.
async fn healthz(State(state): State<AppState>) -> String {
    let at = state.cache.get().generated_at;
    if at > 0 {
        format!("ok {} last_pass={at}", build_info())
    } else {
        format!("ok {}", build_info())
    }
}

/// Self-metrics (ARCH §8 phase 1): the pass timing, query count and
/// backend freshness the operator would otherwise watch by hand, in
/// Prometheus text format so the fleet's Prometheus scrapes Curlew itself.
async fn metrics(State(state): State<AppState>) -> Response {
    let snap = state.cache.get();
    let mut s = String::new();
    s.push_str(
        "# HELP curlew_last_pass_timestamp_seconds Wall time of the last completed poll pass.\n",
    );
    s.push_str("# TYPE curlew_last_pass_timestamp_seconds gauge\n");
    s.push_str(&format!(
        "curlew_last_pass_timestamp_seconds {}\n",
        snap.generated_at
    ));
    // base units.
    s.push_str("# HELP curlew_pass_duration_seconds Duration of the last completed poll pass.\n");
    s.push_str("# TYPE curlew_pass_duration_seconds gauge\n");
    s.push_str(&format!(
        "curlew_pass_duration_seconds {}\n",
        snap.pass_duration_ms as f64 / 1000.0
    ));
    s.push_str("# HELP curlew_pass_queries Prometheus queries issued in the last poll pass.\n");
    s.push_str("# TYPE curlew_pass_queries gauge\n");
    s.push_str(&format!("curlew_pass_queries {}\n", snap.pass_queries));
    if let Some(age) = snap.backends.first().and_then(|b| b.sample_age_secs) {
        s.push_str("# HELP curlew_backend_sample_age_seconds Age of the newest sample in the metrics backend.\n");
        s.push_str("# TYPE curlew_backend_sample_age_seconds gauge\n");
        s.push_str(&format!("curlew_backend_sample_age_seconds {age}\n"));
    }
    s.push_str("# HELP curlew_entities Tracked entities.\n");
    s.push_str("# TYPE curlew_entities gauge\n");
    s.push_str(&format!("curlew_entities {}\n", snap.entities.len()));
    // delivery backlog and today's Pushover usage (SQLite-backed).
    if let Ok(depth) = state.db.outbox_depth() {
        s.push_str("# HELP curlew_outbox_depth Notifications queued and not yet delivered.\n");
        s.push_str("# TYPE curlew_outbox_depth gauge\n");
        s.push_str(&format!("curlew_outbox_depth {depth}\n"));
    }
    let today = format!("day=\"{}\"", chrono::Utc::now().format("%Y-%m-%d"));
    s.push_str("# HELP curlew_pushover_messages_today Pushover messages (x users reached) sent today, UTC.\n");
    s.push_str("# TYPE curlew_pushover_messages_today gauge\n");
    s.push_str(&format!(
        "curlew_pushover_messages_today {}\n",
        state
            .db
            .counter(crate::pushover::PUSHOVER_DAY, &today)
            .unwrap_or(0)
    ));
    // counters live in SQLite, so they survive restarts.
    let help = |name: &str| match name {
        "curlew_passes_total" => "Poll passes by outcome.",
        "curlew_queries_total" => "Backend queries issued by poll passes.",
        "curlew_notifications_total" => "Notification delivery attempts by channel and outcome.",
        "curlew_pushover_messages_total" => "Pushover messages (x users reached) by severity.",
        _ => "",
    };
    let mut last = String::new();
    for (name, labels, value) in state.db.counters().unwrap_or_default() {
        if help(&name).is_empty() {
            continue; // internal rows (per-day usage) are exposed as gauges above
        }
        if name != last {
            s.push_str(&format!(
                "# HELP {name} {}\n# TYPE {name} counter\n",
                help(&name)
            ));
            last = name.clone();
        }
        if labels.is_empty() {
            s.push_str(&format!("{name} {value}\n"));
        } else {
            s.push_str(&format!("{name}{{{labels}}} {value}\n"));
        }
    }
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        s,
    )
        .into_response()
}

/// series outside the cached 24 h span, served from the backend
/// directly with a per-endpoint rate limit (ARCH §3). The in-cache overlap
/// comes from the published snapshot; the out-of-cache part is one
/// `query_range` per panel at a step that keeps the response bounded.
#[derive(Deserialize)]
struct SeriesQuery {
    from: i64,
    to: i64,
}

/// Sliding-window limit for the series endpoint: 30 requests per 60 s,
/// per process. The app is a trusted mesh/LAN surface (ARCH §5.3, D3), so
/// the limit protects the metrics backend, not against attackers.
fn series_allowed(
    limiter: &std::sync::Mutex<std::collections::VecDeque<std::time::Instant>>,
) -> bool {
    const LIMIT: usize = 30;
    let window = std::time::Duration::from_secs(60);
    let mut q = limiter.lock().unwrap_or_else(|p| p.into_inner());
    let cutoff = std::time::Instant::now() - window;
    while q.front().is_some_and(|t| *t < cutoff) {
        q.pop_front();
    }
    if q.len() >= LIMIT {
        false
    } else {
        q.push_back(std::time::Instant::now());
        true
    }
}

async fn entity_series(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<SeriesQuery>,
) -> Response {
    let now = chrono::Utc::now().timestamp();
    // Validate the window before spending anything on it.
    if q.to <= q.from || q.to - q.from > 30 * 86_400 || q.to > now + 300 {
        return (
            StatusCode::BAD_REQUEST,
            "bad window: need from < to, span <= 30 days, to not in the future",
        )
            .into_response();
    }
    let Ok(Some(ent)) = state.db.get_entity(&name) else {
        return (StatusCode::NOT_FOUND, format!("no entity {name}")).into_response();
    };
    let Some(kind) = crate::catalog::EntityKind::parse(&ent.kind) else {
        return (
            StatusCode::BAD_REQUEST,
            format!("unknown kind {}", ent.kind),
        )
            .into_response();
    };
    if !series_allowed(&state.series_limiter) {
        return (
            [(header::RETRY_AFTER, "60")],
            (StatusCode::TOO_MANY_REQUESTS, "series rate limit exceeded"),
        )
            .into_response();
    }

    // Step: keep any response at ~288 points per panel, never coarser than
    // the poller's own 300 s resolution.
    let step = ((q.to - q.from) as f64 / 288.0).max(300.0).ceil();
    let cached_start = now - 86_400;
    let snap = state.cache.get();
    let cached = snap.entities.iter().find(|e| e.entity.name == name);
    let catalog = crate::catalog::Catalog::current();

    let mut panels: Vec<serde_json::Value> = Vec::new();
    for spec in catalog.panels_for(kind) {
        {
            let mut points: Vec<crate::prom::Sample> = Vec::new();
            // The in-cache overlap: straight from the published snapshot.
            if let Some(c) = cached {
                for p in c.panels.iter().filter(|p| p.id == spec.id) {
                    for s in &p.series.points {
                        if s.ts as i64 >= q.from && s.ts as i64 <= q.to {
                            points.push(*s);
                        }
                    }
                }
            }
            // The out-of-cache part: one query_range to the backend.
            if q.from < cached_start {
                let from = q.from as f64;
                let to = (q.to as f64).min(now as f64);
                if to >= from {
                    match state
                        .prom
                        .query_range(&spec.render_expr(&name), from, to, step)
                        .await
                    {
                        Ok(series) => {
                            let mut vecs: Vec<Vec<crate::prom::Sample>> = series
                                .into_iter()
                                .map(|s| {
                                    s.values
                                        .into_iter()
                                        .filter(|p| p.ts >= from && p.ts <= to)
                                        .collect()
                                })
                                .collect();
                            // A lines panel's headline folds its lines per
                            // timestamp, as the poller does.
                            if spec.top_n_by.is_some() {
                                vecs = vec![if spec.top_n_max {
                                    crate::cache::max_per_ts(&vecs)
                                } else {
                                    crate::cache::sum_per_ts(&vecs)
                                }];
                            }
                            points.extend(vecs.into_iter().flatten());
                        }
                        Err(e) => {
                            tracing::warn!(entity = %name, panel = spec.id, error = %e, "series fetch failed")
                        }
                    }
                }
            }
            points.sort_by(|a, b| a.ts.partial_cmp(&b.ts).unwrap_or(std::cmp::Ordering::Equal));
            points.dedup_by(|a, b| (a.ts - b.ts).abs() < 1e-9);
            panels.push(serde_json::json!({
                "id": spec.id,
                "title": spec.title,
                "unit": spec.unit,
                "points": points,
            }));
        }
    }

    Json(serde_json::json!({
        "entity": name,
        "from": q.from,
        "to": q.to,
        "step": step,
        "panels": panels,
    }))
    .into_response()
}

/* ---------------- entity logs (DESIGN §5) ---------------- */

#[derive(Deserialize)]
struct LogsQuery {
    /// Cursor in unix seconds; the window ends here. Defaults to now.
    at: Option<i64>,
    /// Window in minutes: 15 | 60 | 360. Defaults to 15.
    win: Option<i64>,
    /// only lines whose message contains this text (case-insensitive).
    q: Option<String>,
    /// only lines at this level or worse: error | warn | info.
    level: Option<String>,
}

/// How many lines a logs response may carry (patterns cover the wider
/// fetch; the response itself is capped). `LOGS_FETCH` is pub so the MCP
/// `logs` tool runs the same cap; both are used only by
/// `entity_logs` here.
pub const LOGS_FETCH: usize = 2000;
pub const LOGS_SHOW: usize = 200;

async fn entity_logs(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<LogsQuery>,
) -> Response {
    // DESIGN §3: the global window is 15 m / 1 h / 6 h, nothing else.
    let win = match q.win {
        Some(w) if matches!(w, 15 | 60 | 360) => w,
        Some(_) => {
            return (StatusCode::BAD_REQUEST, "win must be 15, 60 or 360 minutes").into_response();
        }
        None => 15,
    };
    let min_rank = match q.level.as_deref() {
        None | Some("") => 0,
        Some(l @ ("error" | "warn" | "info")) => crate::logs::rank(l),
        Some(_) => {
            return (StatusCode::BAD_REQUEST, "level must be error, warn or info").into_response();
        }
    };
    let text = q.q.as_deref().map(str::trim).unwrap_or("");
    let needle = text.to_lowercase();
    if text.chars().count() > 200 {
        return (StatusCode::BAD_REQUEST, "q is at most 200 characters").into_response();
    }
    let now = chrono::Utc::now().timestamp();
    let at = q.at.unwrap_or(now).clamp(now - 30 * 86_400, now);
    let Ok(Some(ent)) = state.db.get_entity(&name) else {
        return (StatusCode::NOT_FOUND, format!("no entity {name}")).into_response();
    };
    let Some(kind) = crate::catalog::EntityKind::parse(&ent.kind) else {
        return (
            StatusCode::BAD_REQUEST,
            format!("unknown kind {}", ent.kind),
        )
            .into_response();
    };
    // No logs backend, or one `bind` may not read: a configured flag, not an error — the UI hides the tab.
    let Some(store) = state.logs_open(&name) else {
        return Json(serde_json::json!({ "configured": false })).into_response();
    };
    if !series_allowed(&state.series_limiter) {
        return (
            [(header::RETRY_AFTER, "60")],
            (StatusCode::TOO_MANY_REQUESTS, "series rate limit exceeded"),
        )
            .into_response();
    }
    // A service rides on service.name, a host on host.name (every
    // VictoriaLogs line carries both).
    let field = match kind {
        crate::catalog::EntityKind::Host => "host.name",
        crate::catalog::EntityKind::Service => "service.name",
    };
    let from = at - win * 60;
    // Fetch LOGS_FETCH + 1 so `truncated` is honest about the limit.
    match crate::logs::fetch(
        &store.http,
        &store.base,
        field,
        &name,
        from * 1000,
        at * 1000,
        LOGS_FETCH + 1,
    )
    .await
    {
        Err(e) => {
            tracing::warn!(entity = %name, error = %e, "logs fetch failed");
            (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "configured": true, "error": e })),
            )
                .into_response()
        }
        Ok(mut lines) => {
            // The contract is newest-first; the LogsQL `sort by` is the
            // primary source of order, this is the backstop.
            lines.sort_by_key(|a| std::cmp::Reverse(a.t));
            // The extra line only proves there were more; it is not counted.
            let truncated = lines.len() > LOGS_FETCH;
            lines.truncate(LOGS_FETCH);
            let total = lines.len();
            // the filters run on the fetched lines, as the MCP `logs` tool's do, so the
            // patterns describe exactly the lines shown; the unfiltered counts stay for the sentence.
            // The day-earlier and before-deploy lines are filtered the same way, so the new and
            // jumped flags compare like with like.
            let keep = |l: &crate::logs::LogLine| {
                crate::logs::rank(&l.level) >= min_rank
                    && (needle.is_empty() || l.msg.to_lowercase().contains(&needle))
            };
            let patterns_total = crate::logs::patterns(&lines).len();
            lines.retain(keep);
            let matched = lines.len();
            let mut patterns = crate::logs::patterns(&lines);
            // "new since deploy" flags — the newest deploy tick at
            // or before `at` from the snapshot (DESIGN §5). When it is
            // inside the last 24 h, an equal-length window ending at the
            // deploy is fetched the same way; a fetch failure only turns
            // the flags off, it never 502s the main answer.
            let deploy: Option<(i64, String)> = {
                let snap = state.cache.get();
                let newest = snap
                    .entities
                    .iter()
                    .find(|e| e.entity.name == name)
                    .and_then(|e| {
                        e.panels
                            .iter()
                            .flat_map(|p| p.series.deploys.iter())
                            .filter(|(t, _)| *t <= at as f64)
                            .max_by(|a, b| {
                                a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)
                            })
                    })
                    .filter(|(t, _)| *t >= at as f64 - 86_400.0)
                    .map(|(t, l)| (*t as i64, l.clone()));
                // a service's known patterns, from its module.
                let known: Vec<crate::config::KnownLog> = match kind {
                    crate::catalog::EntityKind::Service => state
                        .cfg
                        .services
                        .iter()
                        .find(|s| s.name == name)
                        .map(|s| s.known_logs.clone())
                        .unwrap_or_default(),
                    crate::catalog::EntityKind::Host => Vec::new(),
                };
                // the same window one day earlier — part of
                // the new-since-deploy baseline (like with like) and the
                // yardstick for a known pattern's jump.
                let day_before = if newest.is_some() || !known.is_empty() {
                    match crate::logs::fetch(
                        &store.http,
                        &store.base,
                        field,
                        &name,
                        (from - 86_400) * 1000,
                        (at - 86_400) * 1000,
                        LOGS_FETCH + 1,
                    )
                    .await
                    {
                        Ok(mut l) => {
                            l.retain(keep);
                            Some(l)
                        }
                        Err(e) => {
                            tracing::warn!(entity = %name, error = %e, "day-earlier logs fetch failed; new/jumped flags stay off");
                            None
                        }
                    }
                } else {
                    None
                };
                let out = match newest {
                    Some((dt, label)) => {
                        match (
                            crate::logs::fetch(
                                &store.http,
                                &store.base,
                                field,
                                &name,
                                (dt - win * 60) * 1000,
                                dt * 1000,
                                LOGS_FETCH + 1,
                            )
                            .await,
                            &day_before,
                        ) {
                            (Ok(mut before), Some(day)) => {
                                before.retain(keep);
                                before.extend(day.iter().cloned());
                                crate::logs::mark_new(&mut patterns, &before);
                            }
                            (Err(e), _) => tracing::warn!(
                                entity = %name,
                                error = %e,
                                "before-deploy logs fetch failed; new-since-deploy flags stay off"
                            ),
                            (Ok(_), None) => {}
                        }
                        Some((dt, label))
                    }
                    None => None,
                };
                if !known.is_empty() {
                    crate::logs::mark_known(&mut patterns, &known, day_before.as_deref());
                }
                out
            };
            // the filter's result as sentences with numbers.
            let (summary, none) = if needle.is_empty() && min_rank == 0 {
                (None, None)
            } else {
                let words = |one: bool| {
                    let verb = match (text.is_empty(), one) {
                        (false, true) => format!("contains “{text}”"),
                        (false, false) => format!("contain “{text}”"),
                        (true, true) => "is".into(),
                        (true, false) => "are".into(),
                    };
                    match q.level.as_deref() {
                        Some("error") => format!("{verb} at error"),
                        Some(l @ ("warn" | "info")) => format!("{verb} at {l} or above"),
                        _ => verb,
                    }
                };
                let span = format!(
                    "in the {} before {}",
                    match win {
                        15 => "15 min",
                        60 => "1 h",
                        _ => "6 h",
                    },
                    crate::narrate::clock(at)
                );
                let mut sum = if truncated {
                    format!("{matched} of the newest {total} lines {span} {}. Older lines weren’t searched.", words(false))
                } else {
                    format!("{matched} of {total} lines {span} {}.", words(false))
                };
                if matched > LOGS_SHOW {
                    sum.push_str(&format!(
                        " Showing the newest {LOGS_SHOW}; narrow the text or the window for older ones."
                    ));
                }
                let tries: Vec<&str> = [
                    (win != 360).then_some("6 h"),
                    (min_rank > 0).then_some("All levels"),
                ]
                .into_iter()
                .flatten()
                .collect();
                let mut none = format!("No line {span} {}.", words(true));
                if !tries.is_empty() {
                    none.push_str(&format!(" Try {}.", tries.join(", or ")));
                }
                (Some(sum), Some(none))
            };
            let deploy_json = match &deploy {
                Some((dt, label)) => serde_json::json!({ "at": dt, "version": label }),
                None => serde_json::Value::Null,
            };
            let lines: Vec<&crate::logs::LogLine> = lines.iter().take(LOGS_SHOW).collect();
            Json(serde_json::json!({
                "configured": true,
                "from": from,
                "to": at,
                "win": win,
                "total": total,
                "matched": matched,
                "patterns_total": patterns_total,
                "summary": summary,
                "none": none,
                "truncated": truncated,
                "patterns": patterns,
                "deploy": deploy_json,
                "lines": lines,
            }))
            .into_response()
        }
    }
}

const APP_CSS: &[u8] = include_bytes!("../assets/app.css");
const APP_JS: &[u8] = include_bytes!("../assets/app.js");
// The built-in look, served when `[ui] theme_dir` is unset: its tokens and components, the theme pick before
// paint, and the theme toggle.
const PLAIN_CSS: &[u8] = include_bytes!("../assets/plain/plain.css");
const PLAIN_THEME_JS: &[u8] = include_bytes!("../assets/plain/theme.js");
const PLAIN_SHELL_JS: &[u8] = include_bytes!("../assets/plain/shell.js");
const SANS: &[u8] = include_bytes!("../assets/fonts/instrument-sans-latin.woff2");
const MONO: &[u8] = include_bytes!("../assets/fonts/jetbrains-mono-latin.woff2");
// the 02 badge as the favicon.
const FAVICON: &[u8] = include_bytes!("../assets/favicon.svg");

/// `[ui] apps`, the deployment's app list for the kit's menu, read per request so an edit needs no restart.
/// 404 without a kit, when unset (base.html then emits no tag), or unreadable.
async fn theme_apps(State(state): State<AppState>) -> Response {
    let (Some(_), Some(p)) = (&state.kit, &state.cfg.ui.apps) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::fs::read(p).await {
        Ok(b) => (
            [
                (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            b,
        )
            .into_response(),
        Err(e) => {
            tracing::warn!("[ui] apps {}: {e}", p.display());
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// The kit's three files; 404 without a kit. They are asked for as `?v=<kit version>` and then cached for a year
/// (another version's URL, from a page rendered before a kit switch, or none, is not cached).
fn kit_resp(mime: &'static str, b: &[u8], cache: &'static str) -> Response {
    (
        [(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, cache)],
        b.to_vec(),
    )
        .into_response()
}
async fn theme_file(
    State(state): State<AppState>,
    Path(file): Path<String>,
    RawQuery(q): RawQuery,
) -> Response {
    let Some(k) = state.kit() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let cache = match q.as_deref().and_then(|q| q.strip_prefix("v=")) {
        Some(v) if v == k.version => "public, max-age=31536000, immutable",
        Some(_) => "no-cache",
        None => "no-cache",
    };
    let (mime, bytes) = match file.as_str() {
        "kit.css" => ("text/css; charset=utf-8", k.css()),
        "kit-theme.js" => ("text/javascript; charset=utf-8", k.before_paint()),
        "kit.js" => ("text/javascript; charset=utf-8", k.js()),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    kit_resp(mime, bytes, cache)
}
/// a font or bird the kit's stylesheet names relative to itself: no version in its URL, so it is revalidated by
/// its sha256 (a kit switch with no restart must not leave a browser with the old kit's files).
fn kit_part(
    state: &AppState,
    headers: &HeaderMap,
    path: String,
    ext: &str,
    mime: &'static str,
) -> Response {
    let Some(k) = state.kit() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Some(b), Some(sum)) = (k.files.get(&path), k.sums.get(&path)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !path.ends_with(ext) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let etag = format!("\"{sum}\"");
    let matched = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .map(str::trim)
                .any(|t| t == "*" || t.trim_start_matches("W/") == etag)
        });
    if matched {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, "no-cache".to_string()),
            ],
        )
            .into_response();
    }
    (
        [
            (header::CONTENT_TYPE, mime.to_string()),
            (header::CACHE_CONTROL, "no-cache".to_string()),
            (header::ETAG, etag),
        ],
        b.clone(),
    )
        .into_response()
}
async fn theme_font(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    kit_part(
        &state,
        &headers,
        format!("fonts/{name}"),
        ".woff2",
        "font/woff2",
    )
}
async fn theme_bird(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    kit_part(
        &state,
        &headers,
        format!("birds/{name}"),
        ".svg",
        "image/svg+xml",
    )
}

/// a short hash of the embedded CSS/JS, computed once. Appended as
/// `?v=` to their URLs in base.html; the routes ignore the query.
pub fn asset_version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        for b in [APP_CSS, PLAIN_CSS, APP_JS, PLAIN_THEME_JS, PLAIN_SHELL_JS] {
            h.update(b);
        }
        hex::encode(&h.finalize()[..6])
    })
}

/// Every response: the headers nginx adds at the public edge, so the direct LAN and mesh address carries them too.
async fn security_headers(mut res: Response) -> Response {
    let h = res.headers_mut();
    for (k, v) in [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "strict-origin-when-cross-origin"),
        (
            "content-security-policy",
            "default-src 'self'; connect-src 'self'; form-action 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        ),
    ] {
        h.insert(k, header::HeaderValue::from_static(v));
    }
    res
}

/// A page asks for app.css and the like as `?v=<asset_version>`; that exact URL never changes, so it is cached for
/// a year. Anything else (fonts, favicon, an old or missing `v`) for a day.
fn static_resp(mime: &'static str, bytes: &'static [u8], q: Option<&str>) -> Response {
    let versioned = q.and_then(|q| q.strip_prefix("v=")) == Some(asset_version());
    let cache = if versioned {
        "public, max-age=31536000, immutable"
    } else {
        "max-age=86400"
    };
    (
        [(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, cache)],
        bytes,
    )
        .into_response()
}

async fn asset_app_css(RawQuery(q): RawQuery) -> Response {
    static_resp("text/css; charset=utf-8", APP_CSS, q.as_deref())
}
async fn asset_app_js(RawQuery(q): RawQuery) -> Response {
    static_resp("text/javascript; charset=utf-8", APP_JS, q.as_deref())
}
async fn asset_favicon() -> Response {
    static_resp("image/svg+xml", FAVICON, None)
}
/* ---------------- pins ---------------- */

fn kind_of(state: &AppState, name: &str) -> Option<crate::catalog::EntityKind> {
    let e = state.db.get_entity(name).ok().flatten()?;
    crate::catalog::EntityKind::parse(&e.kind)
}

/// The series an entity owns: for a host, only its host-job series (a
/// service riding on the same instance or host label is not the host's).
fn entity_selector(cfg: &Config, kind: crate::catalog::EntityKind, name: &str) -> String {
    match kind {
        crate::catalog::EntityKind::Host => {
            let jobs = cfg.discovery.host_jobs.join("|");
            // A relayed service's series ride on the node job (textfile
            // collector) but carry its service label: they are the
            // service's, not the host's.
            let svc = &cfg.discovery.service_label;
            crate::catalog::render(
                &format!("{{{{host_match}},job=~\"{jobs}\",{svc}=\"\"}}"),
                name,
            )
        }
        crate::catalog::EntityKind::Service => format!("{{service=\"{name}\"}}"),
    }
}

/// The ten-minute metadata cache; returns the map and whether this call
/// hit the backend (the caller names that in `queries_ran`).
async fn metadata(
    state: &AppState,
) -> (
    Arc<std::collections::HashMap<String, crate::prom::MetricMeta>>,
    bool,
) {
    let now = chrono::Utc::now().timestamp();
    if let Some((at, m)) = state
        .metadata
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        if now - at < 600 {
            return (Arc::clone(m), false);
        }
    }
    let m = Arc::new(state.prom.metadata_all().await.unwrap_or_default());
    *state.metadata.lock().unwrap_or_else(|p| p.into_inner()) = Some((now, Arc::clone(&m)));
    (m, true)
}

/// The backend queries one listing of [exported_metrics] can run: the
/// series window, and — only when the ten-minute metadata cache is cold —
/// the metadata fetch.
pub struct ExportedMetrics {
    /// `(name, type, help)` per metric name the entity exported, in name
    /// order. No label keys: the picker never had them.
    pub metrics: Vec<(String, String, String)>,
    /// The backend queries this listing actually ran.
    pub queries: Vec<String>,
}

/// the part the metric picker and the MCP `metric`
/// tool's `names` mode share — every metric name the entity exported in
/// the last 10 minutes, with its type and help, plus the backend queries
/// the listing ran.
pub async fn exported_metrics(
    state: &AppState,
    kind: crate::catalog::EntityKind,
    name: &str,
) -> Result<ExportedMetrics, String> {
    let now = chrono::Utc::now().timestamp() as f64;
    let selector = entity_selector(&state.cfg, kind, name);
    let names: std::collections::BTreeSet<String> = state
        .prom
        .series(std::slice::from_ref(&selector), now - 600.0, now)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|s| s.get("__name__").cloned())
        .collect();
    let mut queries = vec![selector];
    let (meta, meta_queried) = metadata(state).await;
    if meta_queried {
        queries.push("/api/v1/metadata".to_string());
    }
    let metrics = names
        .iter()
        .map(|n| {
            let m = meta.get(n).cloned().unwrap_or_default();
            (n.clone(), m.r#type, m.help)
        })
        .collect();
    Ok(ExportedMetrics { metrics, queries })
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// what the picker offers for one entity — curated suggestions
/// (hosts) not already shown, and every metric the entity exports, by
/// family, with type and help, plus the query budget.
async fn picker_metrics(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    if !valid_name(&name) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let Some(kind) = kind_of(&state, &name) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let exported = match exported_metrics(&state, kind, &name).await {
        Ok(e) => e,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("backend: {e}")).into_response(),
    };
    let names: std::collections::BTreeSet<String> =
        exported.metrics.iter().map(|(n, _, _)| n.clone()).collect();
    let snap = state.cache.get();
    let shown: Vec<String> = snap
        .entities
        .iter()
        .find(|e| e.entity.name == name)
        .map(|e| e.panels.iter().map(|p| p.title.clone()).collect())
        .unwrap_or_default();
    let pinned: Vec<String> = state
        .db
        .pins()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.source)
        .collect();
    let suggested: Vec<serde_json::Value> = if kind == crate::catalog::EntityKind::Host {
        crate::pins::HOST_SUGGESTIONS
            .iter()
            .filter(|s| names.contains(s.metric) && !pinned.iter().any(|p| p == s.key) && !shown.iter().any(|t| t == s.title))
            .map(|s| serde_json::json!({ "key": s.key, "title": s.title, "unit": s.unit, "help": exported.metrics.iter().find(|(n, _, _)| n == s.metric).map(|(_, _, h)| h.clone()).unwrap_or_default() }))
            .collect()
    } else {
        vec![]
    };
    let mut fams: std::collections::BTreeMap<String, Vec<serde_json::Value>> =
        std::collections::BTreeMap::new();
    for (n, mtype, help) in &exported.metrics {
        let Some(shaped) = crate::pins::shape(n, mtype, kind) else {
            continue;
        };
        fams.entry(crate::pins::family(n))
            .or_default()
            .push(serde_json::json!({
                "name": n, "type": mtype, "help": help, "title": shaped.title, "unit": shaped.unit,
                "pinned": pinned.iter().any(|p| p == n),
            }));
    }
    let families: Vec<serde_json::Value> = fams
        .into_iter()
        .map(|(f, ms)| serde_json::json!({ "family": f, "count": ms.len(), "metrics": ms }))
        .collect();
    Json(serde_json::json!({
        "entity": name,
        "kind": if kind == crate::catalog::EntityKind::Host { "host" } else { "service" },
        "suggested": suggested,
        "families": families,
        "total": names.len(),
        // the budget line shows demand (panels skipped still cost
        // against the cap), not the capped pass_queries.
        "queries": snap.pass_demand,
        "cap": state.cfg.poll.max_queries_per_pass,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct PickQuery {
    metric: Option<String>,
    suggest: Option<String>,
}

/// Shape what the picker sent: a suggestion key or a metric name — never
/// PromQL from the client.
async fn resolve_pick(
    state: &AppState,
    kind: crate::catalog::EntityKind,
    q: &PickQuery,
) -> Option<(String, crate::pins::Shaped)> {
    if let Some(k) = &q.suggest {
        return crate::pins::suggestion(k).map(|s| (k.clone(), s));
    }
    let m = q.metric.as_ref()?;
    if m.is_empty()
        || m.len() > 200
        || !m
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
    {
        return None;
    }
    let (meta, _) = metadata(state).await;
    let mtype = meta.get(m).map(|x| x.r#type.clone()).unwrap_or_default();
    crate::pins::shape(m, &mtype, kind).map(|s| (m.clone(), s))
}

/// a 6 h preview of what a pick would chart, for this entity.
async fn picker_preview(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<PickQuery>,
) -> Response {
    if !valid_name(&name) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let Some(kind) = kind_of(&state, &name) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    if !series_allowed(&state.series_limiter) {
        return (StatusCode::TOO_MANY_REQUESTS, "slow down").into_response();
    }
    let Some((source, shaped)) = resolve_pick(&state, kind, &q).await else {
        return (StatusCode::BAD_REQUEST, "not a chartable metric").into_response();
    };
    let expr = crate::catalog::render(&shaped.expr, &name);
    let now = chrono::Utc::now().timestamp() as f64;
    let points: Vec<[f64; 2]> = match state
        .prom
        .query_range(&expr, now - 6.0 * 3600.0, now, 300.0)
        .await
    {
        Ok(series) => series
            .into_iter()
            .next()
            .map(|s| s.values.iter().map(|p| [p.ts, p.v]).collect())
            .unwrap_or_default(),
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("backend: {e}")).into_response(),
    };
    Json(serde_json::json!({ "source": source, "title": shaped.title, "unit": shaped.unit, "expr": expr, "points": points })).into_response()
}

#[derive(Deserialize)]
struct PinForm {
    entity: String,
    metric: Option<String>,
    suggest: Option<String>,
    /// "kind" (every host/service) or "entity" (this one only).
    scope: Option<String>,
}

/// pin a metric; the poller is woken so the card appears now.
async fn pin_create(State(state): State<AppState>, Form(f): Form<PinForm>) -> Response {
    if !valid_name(&f.entity) {
        return (StatusCode::BAD_REQUEST, "bad entity").into_response();
    }
    let Some(kind) = kind_of(&state, &f.entity) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let q = PickQuery {
        metric: f.metric,
        suggest: f.suggest,
    };
    let Some((source, shaped)) = resolve_pick(&state, kind, &q).await else {
        return (StatusCode::BAD_REQUEST, "not a chartable metric").into_response();
    };
    // refuse past the query cap — against the pass's demand
    //, not the capped pass_queries, so a pin is not smuggled in
    // while panels are being skipped.
    let snap = state.cache.get();
    let entities_of_kind = snap
        .entities
        .iter()
        .filter(|e| crate::catalog::EntityKind::parse(&e.entity.kind) == Some(kind))
        .count()
        .max(1);
    let scope_entity = if f.scope.as_deref() == Some("entity") {
        f.entity.clone()
    } else {
        String::new()
    };
    let extra = if scope_entity.is_empty() {
        entities_of_kind
    } else {
        1
    };
    if snap.pass_demand as usize + extra > state.cfg.poll.max_queries_per_pass {
        return (StatusCode::CONFLICT, Json(serde_json::json!({ "error": "over the query budget", "queries": snap.pass_demand, "cap": state.cfg.poll.max_queries_per_pass }))).into_response();
    }
    let kind_s = if kind == crate::catalog::EntityKind::Host {
        "host"
    } else {
        "service"
    };
    let now = chrono::Utc::now().timestamp();
    match state.db.add_pin(
        kind_s,
        &scope_entity,
        &source,
        &shaped.title,
        &shaped.unit,
        &shaped.expr,
        now,
    ) {
        Ok(id) => {
            state.cache.wake.notify_one();
            Json(serde_json::json!({ "id": id, "title": shaped.title, "scope": if scope_entity.is_empty() { format!("all {kind_s}s") } else { scope_entity } })).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "pin insert failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "pin failed").into_response()
        }
    }
}

/// remove / restore (the Undo) / up / down.
async fn pin_action(
    State(state): State<AppState>,
    Path((id, action)): Path<(i64, String)>,
) -> Response {
    let now = chrono::Utc::now().timestamp();
    let r = match action.as_str() {
        "remove" => state.db.set_pin_deleted(id, true, now),
        "restore" => state.db.set_pin_deleted(id, false, now),
        "up" => state.db.move_pin(id, true),
        "down" => state.db.move_pin(id, false),
        _ => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    match r {
        Ok(changed) => {
            state.cache.wake.notify_one();
            Json(serde_json::json!({ "ok": true, "changed": changed })).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "pin action failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "failed").into_response()
        }
    }
}

#[derive(Deserialize)]
struct VisForm {
    /// Empty = the whole kind.
    #[serde(default)]
    entity: String,
}

/// hide / show a built-in panel for a kind or one entity.
async fn panel_visibility(
    State(state): State<AppState>,
    Path((panel, action)): Path<(String, String)>,
    Form(f): Form<VisForm>,
) -> Response {
    if panel.len() > 64
        || !panel
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return (StatusCode::BAD_REQUEST, "bad panel").into_response();
    }
    if !f.entity.is_empty() && !valid_name(&f.entity) {
        return (StatusCode::BAD_REQUEST, "bad entity").into_response();
    }
    let hide = match action.as_str() {
        "hide" => true,
        "show" => false,
        _ => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    match state.db.set_hidden(&panel, &f.entity, hide) {
        Ok(()) => {
            state.cache.wake.notify_one();
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "hide failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "failed").into_response()
        }
    }
}

/// every panel in force, where it came from, and the pins as TOML.
async fn catalog_page(State(state): State<AppState>) -> Response {
    let hidden = state.db.hidden_panels().unwrap_or_default();
    let is_hidden = |id: &str| {
        hidden
            .iter()
            .filter(|(p, _)| p == id)
            .map(|(_, e)| {
                if e.is_empty() {
                    "everywhere".to_string()
                } else {
                    e.clone()
                }
            })
            .collect::<Vec<_>>()
    };
    let hidden_raw = |id: &str| {
        hidden
            .iter()
            .filter(|(p, _)| p == id)
            .map(|(_, e)| e.clone())
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut rows: Vec<serde_json::Value> = crate::catalog::Catalog::current()
        .panels
        .iter()
        .map(|p| serde_json::json!({
            "id": p.id, "title": p.title, "unit": p.unit,
            "kind": if p.kind == crate::catalog::EntityKind::Host { "host" } else { "service" },
            "source": "catalog", "scope": "all", "hidden": is_hidden(p.id), "hidden_raw": hidden_raw(p.id),
        }))
        .collect();
    let pins = state.db.pins().unwrap_or_default();
    let mut toml = String::new();
    for p in &pins {
        let id = format!("pin.{}", p.id);
        rows.push(serde_json::json!({
            "id": id, "title": p.title, "unit": p.unit, "kind": p.kind, "source": "pinned in the UI",
            "scope": if p.entity.is_empty() { "all".to_string() } else { p.entity.clone() }, "hidden": is_hidden(&id), "hidden_raw": hidden_raw(&id), "pin": p.id,
        }));
        toml.push_str(&format!(
            "[[panel]]\nid = \"{}\"\ntitle = \"{}\"\nunit = \"{}\"\nkind = \"{}\"\nexpr = '{}'\n\n",
            p.source.replace('.', "_"),
            p.title,
            p.unit,
            p.kind,
            p.expr
        ));
    }
    let mut ctx = serde_json::Map::new();
    ctx.insert("title".into(), "catalog".into());
    ctx.insert("nav".into(), "catalog".into());
    ctx.insert("rows".into(), serde_json::Value::Array(rows));
    ctx.insert("toml".into(), toml.into());
    ctx.insert(
        "override".into(),
        state
            .cfg
            .catalog
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .into(),
    );
    render(&state, "catalog.html", &mut ctx)
}
