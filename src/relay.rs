//! `curlew relay`, one pass, run on the
//! agents' host by a timer as the `curlew-relay` user. It fetches the alert events after
//! its cursor and tells each owning project in a fixed template, never the
//! alert's own words (M1); then it saves the cursor and its textfile metrics.

use crate::config::UNITS_RULE_PREFIX;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

pub struct Args {
    pub url: String,
    pub resolve: SocketAddr,
    pub interface: String,
    pub state_dir: PathBuf,
    pub allow: PathBuf,
    pub textfile: PathBuf,
    pub messenger: PathBuf,
    pub link: String,
    pub header_file: Option<PathBuf>,
    pub now: Option<i64>,
}

/// Messages an owner may get in an hour; past it, events are counted and
/// reported in the next message (S2).
const PER_HOUR: usize = 6;
/// Lines in one message before "N more".
const LINES: usize = 10;
/// How long "retry later" is retried before an owner's alerts are only
/// counted: a project that never reads gets 75 for ever.
const RETRY_FOR: i64 = 3600;
/// A "retry later" this long after the previous one starts a new run of them
/// (the owner was off the allowlist, or had nothing to send).
const RETRY_GAP: i64 = 300;

#[derive(Default, Serialize, Deserialize)]
struct State {
    cursor: i64,
    last_at: i64,
    /// The highest event id each owner has been sent, so a retry after a
    /// failed send doesn't repeat the owners that got theirs.
    upto: BTreeMap<String, i64>,
    sent: BTreeMap<String, Vec<i64>>,
    withheld: BTreeMap<String, usize>,
    /// Each owner's run of "retry later" answers.
    #[serde(default)]
    retrying: BTreeMap<String, Retry>,
}

#[derive(Serialize, Deserialize)]
struct Retry {
    since: i64,
    last: i64,
}

/// How the messenger refused: exit 75 is "retry later"; any other
/// failure may have reached the broker, so it is dropped, not resent.
enum Refusal {
    Later(String),
    Final(String),
}

/// `^[A-Za-z0-9._:-]{1,64}$`, else `<invalid>`.
fn checked(s: &str) -> &str {
    let ok = (1..=64).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c));
    if ok {
        s
    } else {
        "<invalid>"
    }
}

fn number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        let s = format!("{v:.3}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// One templated line, or None for an event no owner hears (state,
/// severity, a non-numeric value or a non-integer time).
fn line(e: &serde_json::Value, link: &str) -> Option<String> {
    let verb = match e["state"].as_str()? {
        "firing" => "fired",
        "resolved" => "resolved",
        _ => return None,
    };
    let sev = match e["severity"].as_str()? {
        s @ ("page" | "warn") => s,
        _ => return None,
    };
    let value = match &e["value"] {
        serde_json::Value::Null => "-".to_string(),
        v => number(v.as_f64()?),
    };
    let at = e["at"].as_i64()?;
    let rule = checked(e["rule_id"].as_str()?);
    let entity = checked(e["entity"].as_str()?);
    let page = if entity == "<invalid>" {
        format!("{link}/alerts")
    } else {
        format!("{link}/entity/{entity}?at={at}")
    };
    // the captured journal as two counts; its lines stay in explain_alert.
    let journal = match (
        e["journal"]["lines"].as_u64(),
        e["journal"]["redacted"].as_u64(),
    ) {
        (Some(n), Some(r)) => format!(" Journal: {n} lines ({r} redacted)."),
        _ => String::new(),
    };
    Some(format!(
        "Curlew alert {verb}: rule={rule} entity={entity} value={value} severity={sev}.{journal} \
         Detail: explain_alert(rule={rule}, entity={entity}) {page}"
    ))
}

/// The value of the file's one `Authorization: …` line. An error names the
/// file, never what is in it.
fn auth_header(f: &Path) -> anyhow::Result<reqwest::header::HeaderValue> {
    let text = std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
    let value = match text.strip_suffix('\n').unwrap_or(&text).split_once(':') {
        Some((name, v)) if name.eq_ignore_ascii_case("authorization") && !v.contains('\n') => {
            v.trim()
        }
        _ => bail!("{} is not one `Authorization: Bearer …` line", f.display()),
    };
    let mut v = reqwest::header::HeaderValue::from_str(value)
        .map_err(|_| anyhow::anyhow!("{} holds an unusable header value", f.display()))?;
    v.set_sensitive(true);
    Ok(v)
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    after: i64,
    from: Option<i64>,
) -> anyhow::Result<serde_json::Value> {
    let mut u = format!("{url}/api/alert-events?after={after}");
    if let Some(f) = from {
        u.push_str(&format!("&from={f}"));
    }
    let mut r = client.get(&u).send().await?;
    if !r.status().is_success() {
        bail!("curlew answered {}", r.status());
    }
    let mut body = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > 1 << 20 {
            bail!("curlew's answer is over 1 MiB");
        }
    }
    Ok(serde_json::from_slice(&body)?)
}

fn send(messenger: &Path, owner: &str, text: &str) -> Result<(), Refusal> {
    let mut child = std::process::Command::new(messenger)
        .args(["msg", "send", "--", owner, "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| Refusal::Later(format!("starting {}: {e}", messenger.display())))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A write error shows as the messenger's own exit below.
        let _ = stdin.write_all(text.as_bytes());
    }
    // Drained on its own thread so a chatty messenger can't fill the pipe; the
    // first 4 KiB are kept.
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(mut err) = child.stderr.take() {
        std::thread::spawn(move || {
            let (mut kept, mut buf) = (Vec::new(), [0u8; 4096]);
            while let Ok(n @ 1..) = std::io::Read::read(&mut err, &mut buf) {
                let room = 4096 - kept.len();
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
            let _ = tx.send(kept);
        });
    }
    // the messenger unanswered for 30 s: killed, and tried again (it may block on a
    // broker that never replies).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Refusal::Later(format!(
                    "msg send to {owner}: no answer in 30 s"
                )));
            }
            Err(e) => return Err(Refusal::Final(format!("waiting for the messenger: {e}"))),
        }
    };
    // A grandchild holding stderr open mustn't hold the relay.
    let stderr = rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap_or_default();
    let why = || {
        format!(
            "msg send to {owner} failed ({status}): {}",
            String::from_utf8_lossy(&stderr).trim()
        )
    };
    match status.code() {
        Some(0) => Ok(()),
        Some(75) => Err(Refusal::Later(why())),
        _ => Err(Refusal::Final(why())),
    }
}

fn write_atomic(path: &Path, text: &str) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))?;
    Ok(())
}

pub async fn run(a: &Args) -> anyhow::Result<()> {
    let now = a.now.unwrap_or_else(|| chrono::Utc::now().timestamp());
    let state_path = a.state_dir.join("state.json");
    let (mut st, fresh): (State, bool) = match std::fs::read_to_string(&state_path) {
        Ok(s) => (serde_json::from_str(&s).context("state.json")?, false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (State::default(), true),
        Err(e) => return Err(e).context("reading state.json"),
    };
    let allow: BTreeSet<String> = std::fs::read_to_string(&a.allow)
        .with_context(|| format!("reading {}", a.allow.display()))?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect();
    // An owner taken off the list leaves nothing behind for its return.
    st.retrying.retain(|o, _| allow.contains(o));
    st.withheld.retain(|o, _| allow.contains(o));

    let host = reqwest::Url::parse(&a.url)?
        .host_str()
        .context("--url has no host")?
        .to_string();
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(f) = &a.header_file {
        headers.insert(reqwest::header::AUTHORIZATION, auth_header(f)?);
    }
    let client = reqwest::Client::builder()
        .default_headers(headers)
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve(&host, a.resolve)
        .interface(&a.interface)
        .build()?;

    let mut page = fetch(&client, &a.url, st.cursor, None).await?;
    let max_id = page["max_id"].as_i64().context("no max_id")?;
    if st.cursor > max_id {
        // N2: Curlew's database went back (a restore). Resume by the time of
        // the last event delivered; a few may repeat, none are skipped.
        tracing::warn!(
            cursor = st.cursor,
            max_id,
            "curlew's events went back; resuming from the last delivered time"
        );
        st.cursor = 0;
        st.upto.clear();
        page = fetch(&client, &a.url, 0, Some(st.last_at)).await?;
    }
    let events = if fresh {
        // A new install starts from now, not from Curlew's whole history.
        st.cursor = max_id;
        st.last_at = now;
        Vec::new()
    } else {
        page["events"].as_array().cloned().unwrap_or_default()
    };

    let mut lines: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();
    for e in &events {
        let (Some(id), Some(owner)) = (e["id"].as_i64(), e["owner"].as_str()) else {
            continue;
        };
        // A units alert whose project isn't on the list still reaches curlew (16 Dec).
        let units = e["rule_id"]
            .as_str()
            .is_some_and(|r| r.starts_with(UNITS_RULE_PREFIX));
        let owner = if units && !allow.contains(owner) {
            "curlew"
        } else {
            owner
        };
        if !allow.contains(owner) || id <= st.upto.get(owner).copied().unwrap_or(0) {
            continue;
        }
        if let Some(l) = line(e, &a.link) {
            lines.entry(owner.to_string()).or_default().push((id, l));
        }
    }
    let owners: BTreeSet<String> = lines
        .keys()
        .chain(
            st.withheld
                .iter()
                .filter(|(o, n)| **n > 0 && allow.contains(*o))
                .map(|(o, _)| o),
        )
        .cloned()
        .collect();
    let (mut failed, mut dropped) = (Vec::new(), Vec::new());
    for owner in owners {
        let new = lines.remove(&owner).unwrap_or_default();
        let top = new.last().map(|(id, _)| *id);
        let sent = st.sent.entry(owner.clone()).or_default();
        sent.retain(|t| now - t < 3600);
        let withheld = st.withheld.entry(owner.clone()).or_default();
        if sent.len() >= PER_HOUR {
            *withheld += new.len();
        } else {
            let mut text = Vec::new();
            if *withheld > 0 {
                text.push(format!(
                    "{withheld} more Curlew alerts were held back; see {}/alerts",
                    a.link
                ));
            }
            text.extend(new.iter().take(LINES).map(|(_, l)| l.clone()));
            if new.len() > LINES {
                text.push(format!("{} more; see {}/alerts", new.len() - LINES, a.link));
            }
            match send(&a.messenger, &owner, &text.join("\n")) {
                Ok(()) => {
                    sent.push(now);
                    *withheld = 0;
                    st.retrying.remove(&owner);
                }
                Err(Refusal::Final(e)) => {
                    st.retrying.remove(&owner);
                    dropped.push(e);
                }
                Err(Refusal::Later(e)) => {
                    let r = st.retrying.entry(owner.clone()).or_insert(Retry {
                        since: now,
                        last: now,
                    });
                    if now - r.last > RETRY_GAP {
                        r.since = now;
                    }
                    r.last = now;
                    if now - r.since < RETRY_FOR {
                        failed.push(e);
                        write_atomic(&state_path, &serde_json::to_string(&st)?)?;
                        continue;
                    }
                    // An hour of "retry later": count them, as over the cap,
                    // until a send to it works or is refused for good.
                    tracing::error!("{e}; after an hour of retries its alerts are only counted");
                    *withheld += new.len();
                }
            }
        }
        if let Some(id) = top {
            st.upto.insert(owner, id);
        }
        // Saved after each owner, so a run killed partway (systemd's
        // timeout) sends no one twice and keeps the hourly counts.
        write_atomic(&state_path, &serde_json::to_string(&st)?)?;
    }
    if failed.is_empty() {
        if let Some(last) = events.last() {
            st.cursor = last["id"].as_i64().unwrap_or(st.cursor);
            st.last_at = last["at"].as_i64().unwrap_or(st.last_at);
        } else if st.cursor == 0 {
            // Nothing since `last_at` after a restore: the rest is old.
            st.cursor = max_id;
        }
    }
    write_atomic(&state_path, &serde_json::to_string(&st)?)?;
    // S1: after "retry later" the cursor stays and the next run retries only
    // the owners not yet sent; a final refusal is dropped, loudly.
    if !failed.is_empty() || !dropped.is_empty() {
        bail!(
            "{}",
            failed
                .iter()
                .map(|e| format!("will retry: {e}"))
                .chain(dropped.iter().map(|e| format!("dropped: {e}")))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    write_atomic(
        &a.textfile,
        &format!(
            "# HELP curlew_relay_last_success_seconds When curlew-relay last delivered every event it fetched.\n\
             # TYPE curlew_relay_last_success_seconds gauge\n\
             curlew_relay_last_success_seconds {now}\n\
             # HELP curlew_relay_backlog Alert events on Curlew the relay hasn't reached yet.\n\
             # TYPE curlew_relay_backlog gauge\n\
             curlew_relay_backlog {}\n\
             # HELP curlew_relay_withheld Alerts counted, not listed, for an owner: over the cap or not reading.\n\
             # TYPE curlew_relay_withheld gauge\n{}",
            (max_id - st.cursor).max(0),
            st.withheld
                .iter()
                .map(|(o, n)| format!("curlew_relay_withheld{{owner=\"{o}\"}} {n}\n"))
                .collect::<String>()
        ),
    )
}
