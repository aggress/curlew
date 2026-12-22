use std::time::Duration;

use crate::config::Config;
use crate::db::Db;

/// backoff schedule for a failed outbox attempt — 30 s doubling
/// per attempt, capped at 10 min. The failed first send is the common
/// case; the cap is the backend-still-down case (ARCH §7).
pub fn retry_delay(attempts: i64) -> i64 {
    let shifts = (attempts.saturating_sub(1)).min(10) as u32;
    (30 * 2i64.pow(shifts)).min(600)
}

/// the per-day Pushover usage counter (labels `day="YYYY-MM-DD"`).
pub const PUSHOVER_DAY: &str = "curlew_pushover_day_messages";

/// Pushover delivery. Messages are narrated prose (summary + description),
/// never raw metric names. Pages use high priority + the configured
/// device. Nothing is sent inline: `queue` puts the message
/// in the SQLite outbox and `process_outbox` (called from the poller
/// pass) delivers what is due, retrying on the backoff schedule.
pub struct Pushover {
    http: reqwest::Client,
    cfg: std::sync::Arc<Config>,
    db: std::sync::Arc<Db>,
}

#[derive(Debug, thiserror::Error)]
pub enum PushError {
    #[error("http: {0}")]
    Http(reqwest::Error),
    #[error("pushover rejected: {0}")]
    Rejected(String),
}

impl Pushover {
    pub fn new(cfg: std::sync::Arc<Config>, db: std::sync::Arc<Db>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("rustls client builds without a system TLS store");
        Self { http, cfg, db }
    }

    pub fn enabled(&self) -> bool {
        !self.cfg.pushover.app_token.is_empty() && !self.cfg.pushover.users.is_empty()
    }

    /// Send one notification. Returns the Pushover message id on success.
    /// `info` goes to `info_app_token` when set, at priority −1
    /// (no sound or vibration); pages use `page_priority` and the page
    /// device; warnings priority 0.
    /// every user gets the message (the old loop stopped at the
    /// first success). Returns how many users it reached; an error only
    /// when it reached none.
    pub async fn send(
        &self,
        summary: &str,
        message: &str,
        severity: &str,
        link: Option<&str>,
    ) -> Result<usize, PushError> {
        let p = &self.cfg.pushover;
        let token = if severity == "info" && !p.info_app_token.is_empty() {
            p.info_app_token.clone()
        } else {
            p.app_token.clone()
        };
        let device = if severity == "page" {
            p.device.clone()
        } else {
            "all".into()
        };
        let priority = match severity {
            "page" => p.page_priority,
            "info" => -1,
            _ => 0,
        };

        // One deep link for the whole fan-out (ack token single-use per
        // delivery; we mint one token per recipient-free link and mark it
        // used on first ack).
        let mut form: Vec<(&str, String)> = vec![
            ("token", token),
            ("title", "Curlew".into()),
            // Pushover alone adds the UTC clock.
            (
                "message",
                crate::narrate::with_utc(&format!("{summary}\n{message}")),
            ),
            ("device", device),
            ("priority", priority.to_string()),
        ];
        if let Some(l) = link {
            form.push(("url", l.to_string()));
            form.push(("url_title", "open & acknowledge".into()));
        }
        let mut reached = 0usize;
        let mut last_err = None;
        for (i, user) in self.cfg.pushover.users.iter().enumerate() {
            let form_with_user: Vec<(String, String)> = form
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .chain(std::iter::once(("user".to_string(), user.clone())))
                .collect();
            let url = self.cfg.pushover.api_url.clone();
            let outcome = match self.http.post(&url).form(&form_with_user).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let body: serde_json::Value = resp.json().await.unwrap_or_default();
                    if status.is_success() && body.get("status").and_then(|v| v.as_i64()) == Some(1)
                    {
                        Ok(())
                    } else {
                        Err(PushError::Rejected(format!("{status}: {body}")))
                    }
                }
                Err(e) => Err(PushError::Http(e.without_url())),
            };
            match outcome {
                Ok(()) => reached += 1,
                Err(e) => {
                    // Users are named by position, never by key (secrets).
                    tracing::warn!(user = i, error = %e, "pushover delivery to one user failed");
                    last_err = Some(e);
                }
            }
        }
        if reached > 0 {
            if reached < self.cfg.pushover.users.len() {
                tracing::warn!(
                    reached,
                    of = self.cfg.pushover.users.len(),
                    "pushover partial delivery"
                );
            }
            return Ok(reached);
        }
        Err(last_err.unwrap_or(PushError::Rejected("no recipients".into())))
    }

    /// Queue one notification. A pending outbox row for the same
    /// rule instance is a delivery already in flight: the repeat path
    /// (last_notified still NULL after a failed first send) must not pile
    /// up duplicates — the backoff schedule is the only retry (L5).
    /// an `info` message inside its route's quiet window is queued
    /// with its first try at the window's end — held, never dropped.
    #[allow(clippy::too_many_arguments)]
    pub fn queue(
        &self,
        rule_id: &str,
        entity: &str,
        state: &str,
        summary: &str,
        message: &str,
        severity: &str,
        link: Option<&str>,
    ) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp();
        if self.db.pending_pushes(rule_id, entity, state)? > 0 {
            tracing::debug!(
                rule = rule_id,
                entity,
                "notification already in the outbox; not re-queued"
            );
            return Ok(());
        }
        let not_before =
            crate::notify::not_before(&self.cfg.notifications, rule_id, entity, severity, now);
        if not_before > now {
            tracing::info!(
                rule = rule_id,
                entity,
                until = not_before,
                "info notification held by the route's quiet window"
            );
        }
        self.db.queue_push(
            now, rule_id, entity, state, summary, message, severity, link, not_before,
        )?;
        Ok(())
    }

    /// Deliver every due outbox message. Called from the poller
    /// pass. Returns (delivered, failed). `last_notified` is touched only
    /// on success, and the daily usage counter is flushed to the log when
    /// the day turns.
    pub async fn process_outbox(&self, limit: usize) -> (u32, u32) {
        // drain for any active channel, not only Pushover — a
        // webhook/Slack/email-only config used to queue forever.
        if !crate::notify::any_active(&self.cfg) {
            return (0, 0);
        }
        let now = chrono::Utc::now().timestamp();
        let due = match self.db.due_pushes(now, limit) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "outbox read failed");
                return (0, 0);
            }
        };
        // messages that are due together for one
        // entity and share kind, severity class and routed channels go out
        // as ONE message. Groups keep the order of their first row.
        let mut groups: Vec<(String, Vec<crate::db::OutboxMsg>, Vec<String>)> = Vec::new();
        for m in due {
            let channels =
                crate::notify::resolve(&self.cfg.notifications, &m.rule_id, &m.entity, &m.severity);
            let kind = if m.state == "resolved" {
                "resolved"
            } else {
                "firing"
            };
            let class = if m.severity == "info" {
                "info"
            } else {
                "alert"
            };
            let mut key_channels = channels.clone();
            key_channels.sort();
            let key = format!("{}/{}/{}|{}", m.entity, kind, class, key_channels.join(","));
            match groups.iter_mut().find(|(k, _, _)| *k == key) {
                Some(g) => g.1.push(m),
                None => groups.push((key, vec![m], channels)),
            }
        }
        let mut delivered = 0u32;
        let mut failed = 0u32;
        for (_, mut rows, channels) in groups {
            // Worst row first: page > warn > info, then queue order (the
            // sort is stable).
            rows.sort_by_key(|m| match m.severity.as_str() {
                "page" => 0,
                "warn" => 1,
                _ => 2,
            });
            let worst = &rows[0];
            let n = rows.len();
            let summary = if n > 1 {
                format!("{} and {} more", worst.summary, n - 1)
            } else {
                worst.summary.clone()
            };
            let message = if n > 1 {
                rows.iter()
                    .map(|r| r.summary.clone())
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                worst.message.clone()
            };
            // A multi-row firing group carries one fresh deep link that
            // acks every rule in the group, falling back to the
            // worst row's stored link; everything else keeps the stored
            // link, so a 1-row group is exactly the old Outbound.
            let link = if n > 1 && worst.state != "resolved" {
                let ids: Vec<String> = rows.iter().map(|r| r.rule_id.clone()).collect();
                self.mint_group_ack_link(&worst.entity, &ids)
                    .or(worst.link.clone())
            } else {
                worst.link.clone()
            };
            let out = crate::notify::Outbound {
                rule_id: worst.rule_id.clone(),
                entity: worst.entity.clone(),
                state: worst.state.clone(),
                summary,
                message,
                severity: worst.severity.clone(),
                link,
                at: now,
            };
            if self.deliver_group(&out, &channels, &rows, now).await {
                delivered += n as u32;
            } else {
                failed += n as u32;
            }
        }
        (delivered, failed)
    }

    /// deliver one Outbound covering every row of
    /// a group. Channel fan-out and the webhook fallback are unchanged;
    /// the bookkeeping applies to each row it covers — every row keeps
    /// its own attempts count and retry delay. Returns true when any
    /// channel got through.
    async fn deliver_group(
        &self,
        out: &crate::notify::Outbound,
        channels: &[String],
        rows: &[crate::db::OutboxMsg],
        now: i64,
    ) -> bool {
        // deliver through every routed channel (fan-out); the row
        // is done when any channel succeeded.
        let mut delivered_via = None;
        let mut errs = Vec::new();
        for ch in channels {
            let r = match ch.as_str() {
                crate::notify::PUSHOVER if !self.enabled() => Err(
                    crate::notify::NotifyError::Rejected("pushover", "not configured".into()),
                ),
                crate::notify::PUSHOVER => match self
                    .send(
                        &out.summary,
                        &out.message,
                        &out.severity,
                        out.link.as_deref(),
                    )
                    .await
                {
                    Ok(reached) => {
                        self.count_pushover_usage(&out.severity, reached as i64, now);
                        Ok(())
                    }
                    Err(e) => Err(crate::notify::NotifyError::Rejected(
                        "pushover",
                        e.to_string(),
                    )),
                },
                crate::notify::WEBHOOK => match &self.cfg.notifications.webhook {
                    Some(w) if !w.url.is_empty() => {
                        crate::notify::send_webhook(&self.http, &w.url, out).await
                    }
                    _ => Err(crate::notify::NotifyError::Rejected(
                        "webhook",
                        "not configured".into(),
                    )),
                },
                crate::notify::SLACK => match &self.cfg.notifications.slack {
                    Some(s) if !s.webhook_url.is_empty() => {
                        crate::notify::send_slack(&self.http, &s.webhook_url, out).await
                    }
                    _ => Err(crate::notify::NotifyError::Rejected(
                        "slack",
                        "not configured".into(),
                    )),
                },
                crate::notify::EMAIL => match &self.cfg.notifications.email {
                    Some(e) if !e.to.is_empty() => crate::notify::send_email(e, out),
                    _ => Err(crate::notify::NotifyError::Mail("not configured".into())),
                },
                _ => Err(crate::notify::NotifyError::Rejected(
                    "channel",
                    "unknown".into(),
                )),
            };
            self.count_delivery(ch, r.is_ok());
            if r.is_ok() {
                delivered_via.get_or_insert(ch.clone());
            } else {
                errs.push(format!("{ch}: {r:?}"));
            }
        }
        // a webhook is also the fallback when Pushover fails
        // and was the (only) routed channel.
        if delivered_via.is_none()
            && channels
                .iter()
                .any(|c| c.as_str() == crate::notify::PUSHOVER)
            && !channels
                .iter()
                .any(|c| c.as_str() == crate::notify::WEBHOOK)
        {
            if let Some(w) = self
                .cfg
                .notifications
                .webhook
                .as_ref()
                .filter(|w| !w.url.is_empty())
            {
                let r = crate::notify::send_webhook(&self.http, &w.url, out).await;
                self.count_delivery(crate::notify::WEBHOOK, r.is_ok());
                match r {
                    Ok(()) => {
                        delivered_via =
                            Some(format!("{ch} (fallback)", ch = crate::notify::WEBHOOK))
                    }
                    Err(e) => errs.push(format!("webhook fallback: {e:?}")),
                }
            }
        }
        let ok = delivered_via.is_some();
        match delivered_via {
            Some(via) => {
                for m in rows {
                    let _ = self.db.outbox_delivered(m.id, now);
                    // Gate on state: an ack that raced with delivery must
                    // not be undone by the notification timestamp.
                    let _ = self
                        .db
                        .touch_last_notified(&m.rule_id, &m.entity, &m.state, now);
                }
                tracing::debug!(via = %via, rows = rows.len(), rule = %rows[0].rule_id, entity = %rows[0].entity, "notification delivered");
            }
            None => {
                for m in rows {
                    let attempts = m.attempts + 1;
                    let delay = retry_delay(attempts);
                    if let Err(err) = self.db.outbox_fail(m.id, attempts, now + delay) {
                        tracing::error!(error = %err, "outbox retry scheduling failed");
                    }
                }
                let e = errs.join("; ");
                tracing::warn!(rule = %rows[0].rule_id, entity = %rows[0].entity, rows = rows.len(), error = %e, "notification delivery failed; will retry");
            }
        }
        ok
    }

    /// one delivery attempt per channel, by outcome, in SQLite.
    fn count_delivery(&self, channel: &str, ok: bool) {
        let outcome = if ok { "delivered" } else { "failed" };
        let labels = format!("channel=\"{channel}\",outcome=\"{outcome}\"");
        if let Err(e) = self.db.incr("curlew_notifications_total", &labels, 1) {
            tracing::warn!(error = %e, "notification counter failed");
        }
    }

    /// Pushover quota usage — messages ×
    /// users reached, by severity and per UTC day, in SQLite so a restart
    /// or a quiet day loses nothing. The first delivery of a day logs the
    /// previous day's total.
    fn count_pushover_usage(&self, severity: &str, reached: i64, now: i64) {
        let day = |t: i64| {
            chrono::DateTime::from_timestamp(t, 0)
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_default()
        };
        let today = format!("day=\"{}\"", day(now));
        if self.db.counter(PUSHOVER_DAY, &today).unwrap_or(1) == 0 {
            let yesterday = format!("day=\"{}\"", day(now - 86_400));
            if let Ok(n) = self.db.counter(PUSHOVER_DAY, &yesterday) {
                if n > 0 {
                    tracing::info!(day = %day(now - 86_400), messages = n, "pushover daily usage");
                }
            }
        }
        let r1 = self.db.incr(PUSHOVER_DAY, &today, reached);
        let r2 = self.db.incr(
            "curlew_pushover_messages_total",
            &format!("severity=\"{severity}\""),
            reached,
        );
        if let Err(e) = r1.and(r2) {
            tracing::warn!(error = %e, "pushover usage counter failed");
        }
    }

    /// Mint a single-use, 5-minute-TTL ack token and return the deep link.
    pub fn mint_ack_link(&self, rule_id: &str, entity: &str) -> Option<String> {
        let ids = vec![rule_id.to_string()];
        self.mint_group_ack_link(entity, &ids)
    }

    /// one message can carry several firing alerts of the same
    /// entity; its single deep link acks all of them. Same link shape and
    /// 5-minute TTL as `mint_ack_link`, pointing at the first rule — the
    /// token itself carries the full list.
    pub fn mint_group_ack_link(&self, entity: &str, rule_ids: &[String]) -> Option<String> {
        if rule_ids.is_empty() {
            return None;
        }
        // S2: behind [sign_in] the link goes to the sign-in door and its
        // token rides in the fragment, which no server or log sees; the entity
        // page's script posts it.
        let (base, sep) = match &self.cfg.sign_in {
            Some(s) => (s.url.as_str(), '#'),
            None => (self.cfg.public_url.as_str(), '?'),
        };
        let base = base.trim_end_matches('/');
        if base.is_empty() {
            return None;
        }
        let token = rand::random::<[u8; 16]>();
        let hex_tok = hex::encode(token);
        let hash = sha256(&hex_tok);
        let now = chrono::Utc::now().timestamp();
        let insert = if rule_ids.len() == 1 {
            self.db
                .insert_ack_token(&hash, &rule_ids[0], entity, now, 300)
        } else {
            self.db
                .insert_group_ack_token(&hash, entity, rule_ids, now, 300)
        };
        if insert.is_err() {
            return None;
        }
        Some(format!(
            "{base}/alerts/{}/{entity}/ack{sep}token={hex_tok}",
            rule_ids[0]
        ))
    }

    /// Consume an ack token (from a deep link). Returns the target:
    /// the rule ids the token acks (one, or a group) and the entity.
    pub fn consume_ack_token(&self, hex_tok: &str) -> Option<(Vec<String>, String)> {
        let hash = sha256(hex_tok);
        let now = chrono::Utc::now().timestamp();
        self.db.use_ack_token(&hash, now).ok().flatten()
    }
}

fn sha256(s: &str) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(s.as_bytes());
    hex::encode(h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    // per-test temp dir removed on drop (even on panic). This file is
    // included by tests/mods/pushover.rs, so these tests run in every crate
    // that pulls it in — they must not leave db files or -wal/-shm siblings
    // behind in /tmp.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    struct Tmp(std::path::PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "curlew-push-{}-{}-{}",
                tag,
                std::process::id(),
                seq
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ack_token_roundtrip() {
        let dir = Tmp::new("push-test");
        let db = std::sync::Arc::new(Db::open(&dir.0.join("curlew.db")).unwrap());
        let mut cfg = Config::default();
        cfg.pushover.app_token = "t".into();
        cfg.public_url = "http://10.0.0.10:8787".into();
        let p = Pushover::new(std::sync::Arc::new(cfg), db.clone());

        let link = p.mint_ack_link("rule1", "db1").expect("link");
        assert!(link.contains("/alerts/rule1/db1/ack?token="));

        let tok = link.split("token=").nth(1).unwrap();
        let target = p.consume_ack_token(tok).expect("token consumed");
        assert_eq!(target, (vec!["rule1".to_string()], "db1".to_string()));

        // single-use: second consumption fails
        assert!(p.consume_ack_token(tok).is_none());
    }

    #[test]
    fn retry_schedule_is_30s_doubling_capped_at_10min() {
        assert_eq!(retry_delay(1), 30);
        assert_eq!(retry_delay(2), 60);
        assert_eq!(retry_delay(3), 120);
        assert_eq!(retry_delay(4), 240);
        assert_eq!(retry_delay(5), 480);
        assert_eq!(retry_delay(6), 600); // cap
        assert_eq!(retry_delay(40), 600);
    }

    #[test]
    fn no_public_url_means_no_link() {
        let dir = Tmp::new("push-test2");
        let db = std::sync::Arc::new(Db::open(&dir.0.join("curlew.db")).unwrap());
        let p = Pushover::new(std::sync::Arc::new(Config::default()), db);
        assert!(p.mint_ack_link("r", "e").is_none());
    }
}
