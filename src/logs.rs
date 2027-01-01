//! VictoriaLogs client and log templating (DESIGN §5 layer grammar:
//! patterns first — template + count + level + first/last — then raw lines).

use serde::Serialize;

/// One log line, already in the shape the UI renders.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LogLine {
    /// Unix milliseconds.
    pub t: i64,
    /// "error" | "warn" | "info" | "debug" (lowercased from severity_text;
    /// "info" when absent).
    pub level: String,
    pub msg: String,
}

/// Turn a message into its pattern (DESIGN §5 layer grammar), so messages
/// that differ only in ids or numbers share a template:
///
/// - a whitespace-separated token of the form `key=value` (key matching
///   `[A-Za-z_][A-Za-z0-9_.]*`, non-empty value containing at least one
///   ASCII digit) becomes `key=#` — a 3-digit and a 4-digit elapsed_ms, or
///   two different external_ids, are the same pattern. A quoted value
///   (starts with `"`) runs to the closing quote even across spaces,
///   as tracing writes `idem="export_snapshot:000…ae7"`. A value with no
///   digit keeps the token unchanged (`source=demo_feed`);
/// - every other token: each run of ASCII digits becomes one `#`
///   ("121 scored" → "# scored").
pub fn template(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let bytes = msg.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Keep separators exactly.
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            out.push(bytes[i] as char);
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        // Read one token: non-space chars, plus a quoted value (which may
        // contain spaces) attached to it.
        let start = i;
        while i < bytes.len() && bytes[i] != b'"' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1; // closing quote
            }
        }
        let token = &msg[start..i];
        // `key=value` with a digit in the value → `key=#`; everything else
        // keeps the digit-run rule.
        let key = token.split_once('=').and_then(|(k, v)| {
            (valid_key(k) && !v.is_empty() && v.bytes().any(|c| c.is_ascii_digit())).then_some(k)
        });
        match key {
            Some(k) => {
                out.push_str(k);
                out.push_str("=#");
            }
            None => hash_digits(&mut out, token),
        }
    }
    out
}

/// `[A-Za-z_][A-Za-z0-9_.]*`
fn valid_key(key: &str) -> bool {
    let b = key.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'.')
}

/// One `#` per run of ASCII digits, as the design demo does with /\d+/g.
fn hash_digits(out: &mut String, s: &str) {
    let mut in_num = false;
    for c in s.chars() {
        if c.is_ascii_digit() {
            if !in_num {
                out.push('#');
            }
            in_num = true;
        } else {
            out.push(c);
            in_num = false;
        }
    }
}

/// Severity rank for sorting; unknown levels sink below debug.
/// OTLP severity_text → one of error | warn | info | debug. The collector
/// sets it from the tracing level or the journal PRIORITY, so FATAL,
/// CRITICAL, WARNING and TRACE all occur; anything unknown reads as info.
fn normalise_level(s: &str) -> String {
    match s.to_ascii_lowercase().as_str() {
        "fatal" | "critical" | "crit" | "alert" | "emerg" | "error" | "err" => "error",
        "warn" | "warning" => "warn",
        "debug" | "trace" => "debug",
        _ => "info",
    }
    .to_string()
}

pub fn rank(level: &str) -> u8 {
    match level {
        "error" => 4,
        "warn" => 3,
        "info" => 2,
        "debug" => 1,
        _ => 0,
    }
}

/// Worst level seen across a run: error > warn > info > debug.
pub fn worst(a: &str, b: &str) -> String {
    if rank(b) > rank(a) {
        b.to_string()
    } else {
        a.to_string()
    }
}

/// One template group: how often it occurred and when.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pattern {
    pub template: String,
    pub n: usize,
    /// The worst level seen in this group.
    pub level: String,
    pub first: i64,
    pub last: i64,
    /// true when the template did not occur in the equal window
    /// ending at the latest deploy of the entity (DESIGN §5: "new since
    /// deploy" flags). Set by [`mark_new`]; false until then.
    pub new_since_deploy: bool,
    /// "known (ISSUE 42)" when the service's module lists this
    /// template as known, with its reason; never new since deploy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known: Option<KnownTag>,
    /// a known pattern whose count is at least 3× the same window
    /// one day earlier (or 3+ when it was absent then).
    pub jumped: bool,
}

/// how a known pattern is shown.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KnownTag {
    /// "known (ISSUE 42)", or "known" without a ticket.
    pub label: String,
    pub reason: String,
}

/// tag the patterns a module declares known, and flag those whose
/// count jumped against the same window a day earlier (`day_before`, when
/// it could be fetched). A known pattern is never "new since deploy".
pub fn mark_known(
    patterns: &mut [Pattern],
    known: &[crate::config::KnownLog],
    day_before: Option<&[LogLine]>,
) {
    for p in patterns.iter_mut() {
        let Some(k) = known.iter().find(|k| {
            let m = k.r#match.trim();
            p.template.starts_with(m) || p.template.starts_with(&template(m))
        }) else {
            continue;
        };
        p.known = Some(KnownTag {
            label: match &k.ticket {
                Some(t) if !t.is_empty() => format!("known ({t})"),
                _ => "known".into(),
            },
            reason: k.reason.clone(),
        });
        p.new_since_deploy = false;
        if let Some(prev) = day_before {
            let before = prev
                .iter()
                .filter(|l| template(&l.msg) == p.template)
                .count();
            p.jumped = p.n >= 3 * before.max(1);
        }
    }
}

/// Group lines by template and sort by level severity, then count, both
/// descending (ties keep first-seen order).
pub fn patterns(lines: &[LogLine]) -> Vec<Pattern> {
    let mut out: Vec<Pattern> = Vec::new();
    for l in lines {
        let tpl = template(&l.msg);
        match out.iter_mut().find(|p| p.template == tpl) {
            Some(p) => {
                p.n += 1;
                p.level = worst(&p.level, &l.level);
                p.first = p.first.min(l.t);
                p.last = p.last.max(l.t);
            }
            None => out.push(Pattern {
                template: tpl,
                n: 1,
                level: l.level.clone(),
                first: l.t,
                last: l.t,
                new_since_deploy: false,
                known: None,
                jumped: false,
            }),
        }
    }
    out.sort_by(|a, b| {
        rank(&b.level)
            .cmp(&rank(&a.level))
            .then(b.n.cmp(&a.n))
            .then_with(|| a.template.cmp(&b.template))
    });
    out
}

/// flag every pattern whose template does not occur in the
/// before-deploy window (`before`); an empty window makes everything new.
pub fn mark_new(patterns: &mut [Pattern], before: &[LogLine]) {
    let seen: std::collections::HashSet<String> = before.iter().map(|l| template(&l.msg)).collect();
    for p in patterns.iter_mut() {
        p.new_since_deploy = !seen.contains(&p.template);
    }
}

/// RFC3339 at millisecond precision for a LogsQL `_time:` range bound.
fn bound(ts_ms: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(ts_ms)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// One logs store: its client (a unix socket's, or plain HTTP) and the base
/// URL the read paths go under.
pub struct Store {
    pub http: reqwest::Client,
    pub base: String,
    /// the store as configured (`unix:<path>` or its URL), for messages
    pub url: String,
}

/// the default store (`[backends] logs`) and the stores that hold
/// named hosts' lines. A read goes to its entity's host's store; no fan-out.
pub struct Stores {
    default: Option<Store>,
    by_host: Vec<(Vec<String>, Store)>,
}

impl Stores {
    pub fn new(b: &crate::config::BackendsConfig, timeout: std::time::Duration) -> Self {
        let store = |url: &str| {
            let builder = reqwest::Client::builder().timeout(timeout);
            let (builder, base) = match url.strip_prefix("unix:") {
                Some(path) => (builder.unix_socket(path), "http://localhost".to_string()),
                None => (builder, url.to_string()),
            };
            Store {
                http: builder
                    .build()
                    .expect("reqwest client builds without a system TLS store"),
                base,
                url: url.to_string(),
            }
        };
        Self {
            default: b.logs.as_deref().map(store),
            by_host: b
                .logs_store
                .iter()
                .map(|s| (s.hosts.clone(), store(&s.url)))
                .collect(),
        }
    }

    /// Any store at all: the Logs tab and the tools show.
    pub fn any(&self) -> bool {
        self.default.is_some() || !self.by_host.is_empty()
    }

    /// Every store: the default first, then each host store.
    pub fn all(&self) -> impl Iterator<Item = &Store> {
        self.default
            .iter()
            .chain(self.by_host.iter().map(|(_, s)| s))
    }

    /// The first of `hosts` with a store of its own, else the default.
    pub fn for_hosts<'a>(&self, mut hosts: impl Iterator<Item = &'a String>) -> Option<&Store> {
        hosts
            .find_map(|h| self.by_host.iter().find(|(hs, _)| hs.contains(h)))
            .map(|(_, s)| s)
            .or(self.default.as_ref())
    }

    pub fn for_host(&self, host: Option<&str>) -> Option<&Store> {
        host.and_then(|h| {
            self.by_host
                .iter()
                .find(|(hosts, _)| hosts.iter().any(|x| x == h))
                .map(|(_, s)| s)
        })
        .or(self.default.as_ref())
    }
}

/// `service.name:="shop"`-style predicate; `{:?}` quotes the value so
/// an embedded quote cannot break the LogsQL.
pub fn predicate(field: &str, value: &str) -> String {
    format!("{field}:={value:?}")
}

/// Fetch one entity's lines over [from, to) (unix ms), newest first.
/// Unparsable NDJSON lines are skipped and counted in a `tracing::debug`.
pub async fn fetch(
    client: &reqwest::Client,
    base: &str,
    field: &str,
    value: &str,
    from: i64,
    to: i64,
    limit: usize,
) -> Result<Vec<LogLine>, String> {
    let recs = query(client, base, &predicate(field, value), from, to, limit).await?;
    let mut skipped = 0usize;
    let lines: Vec<LogLine> = recs
        .iter()
        .filter_map(|r| {
            let l = line_of(r);
            skipped += l.is_none() as usize;
            l
        })
        .collect();
    if skipped > 0 {
        tracing::debug!(skipped, total = lines.len(), "skipped unparsable log lines");
    }
    Ok(lines)
}

pub fn line_of(obj: &serde_json::Value) -> Option<LogLine> {
    let msg = obj.get("_msg")?.as_str()?.to_string();
    let t = obj
        .get("_time")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0);
    let level = obj
        .get("severity_text")
        .and_then(|v| v.as_str())
        .map(normalise_level)
        .unwrap_or_else(|| "info".into());
    Some(LogLine { t, level, msg })
}

/// The raw records (JSON objects) matching `pred` over [from, to) (unix ms),
/// newest first.
pub async fn query(
    client: &reqwest::Client,
    base: &str,
    pred: &str,
    from: i64,
    to: i64,
    limit: usize,
) -> Result<Vec<serde_json::Value>, String> {
    let (from_s, to_s) = match (bound(from), bound(to)) {
        (Some(f), Some(t)) => (f, t),
        _ => return Err("time bounds out of range".into()),
    };
    let query = format!("{pred} _time:[{from_s}, {to_s}) | sort by (_time desc)");
    let url = format!("{}/select/logsql/query", base.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .query(&[("query", query.as_str()), ("limit", &limit.to_string())])
        .send()
        .await
        .map_err(|e| format!("logs request failed: {e}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("logs body read failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("logs backend returned {status}"));
    }
    Ok(body
        .lines()
        .filter_map(|raw| serde_json::from_str::<serde_json::Value>(raw.trim()).ok())
        .filter(|v| v.is_object())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(t: i64, level: &str, msg: &str) -> LogLine {
        LogLine {
            t,
            level: level.into(),
            msg: msg.into(),
        }
    }

    #[test]
    fn template_digit_runs_become_one_hash() {
        assert_eq!(
            template("export slow elapsed_ms=4210"),
            "export slow elapsed_ms=#"
        );
        assert_eq!(
            template("export slow elapsed_ms=812"),
            "export slow elapsed_ms=#"
        );
        assert_eq!(template("121 scored"), "# scored");
        assert_eq!(template("no digits here"), "no digits here");
        assert_eq!(template("a1b22c333"), "a#b#c#");
    }

    #[test]
    fn template_key_value_tokens_become_key_hash() {
        assert_eq!(
            template("external_id=0000000000-00-000001#DEMO doc_id=101"),
            "external_id=# doc_id=#"
        );
        assert_eq!(template("source=demo_feed"), "source=demo_feed");
        assert_eq!(
            template("121 scored, 1593 not yet due"),
            "# scored, # not yet due"
        );
        assert_eq!(
            template(r#"idem="export_snapshot:00000000000000000123456789abcdef" x=1"#),
            "idem=# x=#"
        );
        assert_eq!(
            template("recorded=2000-01-01 01:02:03 UTC"),
            "recorded=# #:#:# UTC"
        );
        assert_eq!(template("no digits here"), "no digits here");
        // No '=' in the token, so the plain digit rule applies.
        assert_eq!(template("42"), "#");
        // A value with no digit falls back to the digit rule, so a digit in
        // the key is hashed; a bad first key char falls back too.
        assert_eq!(template("x1=abc 1k=3"), "x#=abc #k=#");
        // A quoted value with no digit is unchanged.
        assert_eq!(
            template(r#"error="no SEC CIK for ticker P_OLD""#),
            r#"error="no SEC CIK for ticker P_OLD""#
        );
        // An unquoted key=value containing a quoted run keeps the quote chars.
        assert_eq!(template("k=a\"1\" b"), "k=# b");
    }

    #[test]
    fn template_document_updates_share_one_pattern() {
        let a = "sample.updated_at differs from the import time — retained original (…) source=demo_feed external_id=0000000000-00-000001#DEMO doc_id=101 recorded=2000-01-01 01:02:03 UTC listed=2000-01-01 04:05:06 UTC";
        let b = "sample.updated_at differs from the import time — retained original (…) source=demo_feed external_id=0000000000-00-000002#TEST doc_id=102 recorded=2000-01-02 01:02:03 UTC listed=2000-01-02 04:05:06 UTC";
        assert_eq!(template(a), template(b));
        assert_eq!(
            template(a),
            "sample.updated_at differs from the import time — retained original (…) source=demo_feed external_id=# doc_id=# recorded=# #:#:# UTC listed=# #:#:# UTC"
        );
    }

    #[test]
    fn mark_known_tags_matches_and_flags_jumps() {
        // matched by message start (or its template); a known
        // pattern is never new; jumped at 3x the day-earlier count.
        let known = vec![
            crate::config::KnownLog {
                r#match: "sample.updated_at differs".into(),
                reason: "Example import times".into(),
                ticket: Some("ISSUE 42".into()),
            },
            crate::config::KnownLog {
                r#match: "retry 3 of".into(),
                reason: "flaky feed".into(),
                ticket: None,
            },
        ];
        let now: Vec<LogLine> = (0..6)
            .map(|i| line(i, "warn", &format!("sample.updated_at differs id={i}")))
            .chain((0..2).map(|i| line(i, "warn", "retry 3 of 5")))
            .chain(std::iter::once(line(9, "warn", "brand new warning")))
            .collect();
        let mut p = patterns(&now);
        for x in p.iter_mut() {
            x.new_since_deploy = true;
        }
        let yesterday = vec![
            line(0, "warn", "sample.updated_at differs id=1"),
            line(1, "warn", "sample.updated_at differs id=2"),
            line(2, "warn", "retry 3 of 5"),
        ];
        mark_known(&mut p, &known, Some(&yesterday));
        let get = |t: &str| {
            p.iter()
                .find(|x| x.template.starts_with(t))
                .unwrap()
                .clone()
        };
        let doc = get("sample");
        assert_eq!(doc.known.as_ref().unwrap().label, "known (ISSUE 42)");
        assert!(!doc.new_since_deploy, "known is never new");
        assert!(doc.jumped, "6 now vs 2 yesterday: 3x");
        let retry = get("retry");
        assert_eq!(
            retry.known.as_ref().unwrap().label,
            "known",
            "digits match through the template"
        );
        assert!(!retry.jumped, "2 now vs 1 yesterday");
        let fresh = get("brand");
        assert!(fresh.known.is_none() && fresh.new_since_deploy);
        // Without the day-earlier window nothing is flagged as jumped.
        let mut p2 = patterns(&now);
        mark_known(&mut p2, &known, None);
        assert!(p2.iter().all(|x| !x.jumped));
    }

    #[test]
    fn worst_takes_more_severe() {
        assert_eq!(worst("info", "warn"), "warn");
        assert_eq!(worst("error", "warn"), "error");
        assert_eq!(worst("warn", "info"), "warn");
    }

    #[test]
    fn patterns_group_counts_worst_level_and_order() {
        let lines = vec![
            line(3000, "info", "scrape ok"),
            line(1000, "info", "scrape ok"),
            line(2000, "error", "scrape ok"),
            line(5000, "error", "db timeout after 12ms"),
            line(4000, "error", "db timeout after 45ms"),
            line(6000, "info", "started"),
            line(7000, "debug", "tick 1"),
            line(8000, "debug", "tick 2"),
        ];
        let p = patterns(&lines);
        assert_eq!(p.len(), 4);
        // Two error templates first, by count desc, then info, then debug.
        assert_eq!(p[0].template, "scrape ok");
        assert_eq!(p[0].n, 3);
        assert_eq!(p[0].level, "error");
        assert_eq!(p[0].first, 1000);
        assert_eq!(p[0].last, 3000);
        assert_eq!(p[1].template, "db timeout after #ms");
        assert_eq!(p[1].n, 2);
        assert_eq!(p[1].level, "error");
        assert_eq!(p[2].template, "started");
        assert_eq!(p[2].n, 1);
        assert_eq!(p[2].level, "info");
        assert_eq!(p[3].template, "tick #");
        assert_eq!(p[3].n, 2);
        assert_eq!(p[3].level, "debug");
    }

    #[test]
    fn patterns_empty() {
        assert!(patterns(&[]).is_empty());
    }

    #[test]
    fn mark_new_flags_templates_absent_from_before_window() {
        let lines = vec![line(5000, "info", "a 1"), line(6000, "info", "b 2")];
        let before = vec![line(1000, "info", "a 7"), line(2000, "info", "other")];
        let mut p = patterns(&lines);
        assert!(
            p.iter().all(|p| !p.new_since_deploy),
            "patterns() defaults the flag to false"
        );
        mark_new(&mut p, &before);
        assert_eq!(p.iter().filter(|p| p.new_since_deploy).count(), 1);
        assert!(
            !p.iter()
                .find(|p| p.template == "a #")
                .unwrap()
                .new_since_deploy,
            "a # occurred before the deploy (different number, same template)"
        );
        assert!(
            p.iter()
                .find(|p| p.template == "b #")
                .unwrap()
                .new_since_deploy,
            "b # only appears after the deploy"
        );
        let mut p2 = patterns(&lines);
        mark_new(&mut p2, &[]);
        assert!(
            p2.iter().all(|p| p.new_since_deploy),
            "no lines before the deploy"
        );
    }

    #[test]
    fn predicate_quotes_value() {
        assert_eq!(predicate("service.name", "shop"), "service.name:=\"shop\"");
        assert_eq!(
            predicate("host.name", "we\"ird"),
            "host.name:=\"we\\\"ird\""
        );
        assert_eq!(
            predicate("host.name", "web1:9100"),
            "host.name:=\"web1:9100\""
        );
    }

    #[test]
    fn severity_texts_normalise_to_four_levels() {
        for (i, o) in [
            ("FATAL", "error"),
            ("ERROR", "error"),
            ("WARNING", "warn"),
            ("WARN", "warn"),
            ("INFO", "info"),
            ("Unspecified", "info"),
            ("TRACE", "debug"),
            ("DEBUG", "debug"),
        ] {
            assert_eq!(normalise_level(i), o, "{i}");
        }
    }

    #[test]
    fn normalise_level_maps_journal_priority_aliases_and_unknowns() {
        for i in ["CRITICAL", "CRIT", "ALERT", "EMERG", "ERR", "eRrOr"] {
            assert_eq!(normalise_level(i), "error", "{i}");
        }
        for i in ["NOISE", "Notice", "err or"] {
            assert_eq!(normalise_level(i), "info", "{i}");
        }
    }

    #[test]
    fn rank_of_unknown_level_sinks_below_debug() {
        assert_eq!(rank("noise"), 0);
        assert!(rank("noise") < rank("debug"));
        assert_eq!(worst("debug", "noise"), "debug");
        assert_eq!(worst("noise", "error"), "error");
        assert_eq!(worst("noise", "bogus"), "noise", "tie keeps the first");
    }

    #[tokio::test]
    async fn bound_out_of_range_is_none() {
        assert_eq!(
            bound(1_700_000_000_000),
            Some("2023-11-14T22:13:20.000Z".into())
        );
        assert!(bound(i64::MIN).is_none());
        assert!(bound(i64::MAX).is_none());
        let client = reqwest::Client::new();
        let err = fetch(
            &client,
            "http://127.0.0.1:1",
            "service.name",
            "x",
            0,
            i64::MAX,
            10,
        )
        .await
        .unwrap_err();
        assert!(err.contains("out of range"), "{err}");
    }

    #[tokio::test]
    async fn fetch_rejects_non_2xx_and_sends_bounds_and_limit() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/select/logsql/query"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let err = fetch(
            &client,
            &format!("{}/", server.uri()),
            "service.name",
            "shop",
            1_700_000_000_000,
            1_700_000_100_000,
            25,
        )
        .await
        .unwrap_err();
        assert!(err.contains("500"), "{err}");
        let req = &server.received_requests().await.unwrap()[0];
        let param = |k: &str| {
            req.url
                .query_pairs()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.into_owned())
                .unwrap()
        };
        assert_eq!(param("limit"), "25");
        let query = param("query");
        assert!(query.contains("service.name:=\"shop\""), "{query}");
        assert!(
            query.contains("_time:[2023-11-14T22:13:20.000Z, 2023-11-14T22:15:00.000Z)"),
            "{query}"
        );
    }

    #[tokio::test]
    async fn fetch_skips_unparsable_lines_and_maps_the_rest() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/select/logsql/query"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    "not json at all\n\
                     {\"_msg\":5,\"_time\":\"2023-11-14T22:13:00.000Z\"}\n\
                     {\"_msg\":\"db timeout after 12ms\",\"_time\":\"2023-11-14T22:14:00.123Z\",\"severity_text\":\"WARNING\"}\n\
                     {\"_msg\":\"no time or level\"}\n",
                ),
            )
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let lines = fetch(
            &client,
            &server.uri(),
            "service.name",
            "x",
            1_700_000_000_000,
            1_700_000_100_000,
            10,
        )
        .await
        .unwrap();
        assert_eq!(lines.len(), 2, "garbage and non-string _msg lines skipped");
        assert_eq!(lines[0].t, 1_700_000_040_123);
        assert_eq!(lines[0].level, "warn");
        assert_eq!(lines[0].msg, "db timeout after 12ms");
        assert_eq!(lines[1].t, 0, "unparsable _time reads as 0");
        assert_eq!(lines[1].level, "info", "missing severity reads as info");
        assert_eq!(lines[1].msg, "no time or level");
    }
}
