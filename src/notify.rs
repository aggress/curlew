//! delivery channels beyond Pushover — webhook, Slack
//! (incoming webhook) and email (via a local MTA command) — plus
//! per-alert and per-entity routing. Pushover stays the primary channel;
//! a configured webhook also serves as the fallback when a Pushover
//! delivery fails.

use crate::config::{Config, NotificationsConfig, RouteConfig};
use thiserror::Error;

pub const PUSHOVER: &str = "pushover";
pub const WEBHOOK: &str = "webhook";
pub const SLACK: &str = "slack";
pub const EMAIL: &str = "email";

#[derive(Debug, Error)]
pub enum NotifyError {
    #[error("http: {0}")]
    Http(reqwest::Error),
    #[error("{0} rejected: {1}")]
    Rejected(&'static str, String),
    #[error("mail: {0}")]
    Mail(String),
}

/// A webhook or Slack URL is its own secret: the error never keeps it.
impl From<reqwest::Error> for NotifyError {
    fn from(e: reqwest::Error) -> Self {
        NotifyError::Http(e.without_url())
    }
}

/// One outgoing notification, channel-agnostic.
pub struct Outbound {
    pub rule_id: String,
    pub entity: String,
    pub state: String,
    pub summary: String,
    pub message: String,
    /// "page" | "warn" | "info".
    pub severity: String,
    pub link: Option<String>,
    pub at: i64,
}

impl Outbound {
    /// The sentence every channel must carry (DESIGN §4): a summary with
    /// a number, never a bare metric name. The message body is the
    /// narrated description.
    pub fn text(&self) -> String {
        format!("{} — {}", self.summary, self.message)
    }
}

pub fn known(name: &str) -> bool {
    matches!(name, PUSHOVER | WEBHOOK | SLACK | EMAIL)
}

/// Whether the named channel is configured at all.
pub fn configured(notif: &NotificationsConfig, name: &str) -> bool {
    match name {
        PUSHOVER => true, // credentials are checked at send time
        WEBHOOK => notif
            .webhook
            .as_ref()
            .map(|w| !w.url.is_empty())
            .unwrap_or(false),
        SLACK => notif
            .slack
            .as_ref()
            .map(|s| !s.webhook_url.is_empty())
            .unwrap_or(false),
        EMAIL => notif
            .email
            .as_ref()
            .map(|e| !e.to.is_empty())
            .unwrap_or(false),
        _ => false,
    }
}

/// The route one delivery takes: exact rule id, else exact entity name,
/// else `severity:<sev>`, else none (the default list).
pub fn route<'a>(
    notif: &'a NotificationsConfig,
    rule_id: &str,
    entity: &str,
    severity: &str,
) -> Option<&'a RouteConfig> {
    notif
        .routes
        .get(rule_id)
        .or_else(|| notif.routes.get(entity))
        .or_else(|| notif.routes.get(&format!("severity:{severity}")))
}

/// when an `info` delivery falls inside its route's quiet window,
/// the time it may first be sent (the window's end); else `now`. Pages and
/// warnings are never held (ARCH §4.2).
pub fn not_before(
    notif: &NotificationsConfig,
    rule_id: &str,
    entity: &str,
    severity: &str,
    now: i64,
) -> i64 {
    if severity != "info" {
        return now;
    }
    route(notif, rule_id, entity, severity)
        .and_then(|r| r.quiet.as_ref())
        .and_then(|q| q.end_if_inside(now))
        .unwrap_or(now)
}

/// The channels one delivery actually reaches: the route (see `route`),
/// else the default list, filtered to channels that are known and
/// configured. Order preserved, duplicates dropped.
pub fn resolve(
    notif: &NotificationsConfig,
    rule_id: &str,
    entity: &str,
    severity: &str,
) -> Vec<String> {
    let wanted = route(notif, rule_id, entity, severity)
        .map(|r| &r.channels)
        .unwrap_or(&notif.default_channels);
    let mut out = Vec::new();
    for c in wanted {
        if !known(c) || out.iter().any(|x| x == c) || !configured(notif, c) {
            continue;
        }
        out.push(c.clone());
    }
    out
}

/// Any channel active at all — the poller's queue gate (replaces the old
/// Pushover-only gate).
pub fn any_active(cfg: &Config) -> bool {
    let n = &cfg.notifications;
    (!cfg.pushover.app_token.is_empty() && !cfg.pushover.users.is_empty())
        || configured(n, WEBHOOK)
        || configured(n, SLACK)
        || configured(n, EMAIL)
}

/// POST the event as a JSON document. Success is any 2xx.
pub async fn send_webhook(
    http: &reqwest::Client,
    url: &str,
    m: &Outbound,
) -> Result<(), NotifyError> {
    let body = serde_json::json!({
        "rule_id": m.rule_id,
        "entity": m.entity,
        "state": m.state,
        "severity": m.severity,
        "title": m.summary,
        "message": m.message,
        "link": m.link,
        "ts": m.at,
    });
    let resp = http.post(url).json(&body).send().await?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    let text = resp.text().await.unwrap_or_default();
    Err(NotifyError::Rejected(
        "webhook",
        format!("{status}: {text}"),
    ))
}

/// Slack incoming webhook: one `text` block in mrkdwn. Success is a 2xx
/// whose body contains "ok".
pub async fn send_slack(
    http: &reqwest::Client,
    url: &str,
    m: &Outbound,
) -> Result<(), NotifyError> {
    let text = format!(
        "[curlew] *{}*\n{}",
        m.text(),
        m.link.clone().unwrap_or_default()
    );
    let body = serde_json::json!({ "text": text });
    let resp = http.post(url).json(&body).send().await?;
    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    if status.is_success() && (body_text.is_empty() || body_text.contains("ok")) {
        return Ok(());
    }
    Err(NotifyError::Rejected(
        "slack",
        format!("{status}: {body_text}"),
    ))
}

/// Pipe an RFC-822 message through a local MTA command (sendmail-style).
/// Runs synchronously; the MTA is responsible for queuing.
pub fn send_email(cfg: &crate::config::EmailConfig, m: &Outbound) -> Result<(), NotifyError> {
    if cfg.to.is_empty() {
        return Err(NotifyError::Mail("no recipient configured".into()));
    }
    let (prog, args) = cfg
        .command
        .split_first()
        .ok_or_else(|| NotifyError::Mail("empty command".into()))?;
    let from = if cfg.from.is_empty() {
        "curlew@localhost".into()
    } else {
        header(&cfg.from)
    };
    let subject = header(&format!("[curlew] {}", m.summary));
    let mail = format!(
        "From: {from}\nTo: {}\nSubject: {subject}\nContent-Type: text/plain; charset=utf-8\n\n{}\n\n{}\n",
        header(&cfg.to),
        m.text(),
        m.link.clone().unwrap_or_default()
    );
    use std::io::{ErrorKind, Write};
    let mut child = std::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| NotifyError::Mail(format!("spawn {prog}: {e}")))?;
    // An MTA that exits without reading breaks the pipe; its exit status, not
    // the write error, is the failure to report. The child is always reaped.
    let written = child.stdin.take().map(|mut s| s.write_all(mail.as_bytes()));
    let status = child.wait().map_err(|e| NotifyError::Mail(e.to_string()))?;
    let unread = match written {
        Some(Err(e)) if e.kind() != ErrorKind::BrokenPipe => {
            return Err(NotifyError::Mail(e.to_string()))
        }
        Some(Err(_)) => true,
        _ => false,
    };
    if unread && status.success() {
        Err(NotifyError::Mail(format!(
            "{prog} exited 0 without reading the message"
        )))
    } else if status.success() {
        Ok(())
    } else {
        Err(NotifyError::Mail(format!("{prog} exited with {status}")))
    }
}

/// a header value on one line — CR/LF (and other controls) become
/// spaces, so a summary or address can never inject a header.
pub fn header(v: &str) -> String {
    v.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}
