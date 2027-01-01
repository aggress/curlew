use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Result};

/// SQLite state store. WAL mode: the poller/alert writer and the UI reader
/// share the connection pool. All state that must survive restarts lives here.
pub struct Db {
    /// rusqlite's Connection is !Sync (interior RefCell), so the whole
    /// store is guarded by one mutex. Operations are short and non-async;
    /// the poller and the UI share this safely.
    conn: Mutex<Connection>,
}

// per-connection pragmas (journal_mode, foreign_keys) are applied in
// Db::open before the migration loop — journal_mode cannot change inside a
// transaction, and the migration steps each run in their own.
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- Discovered entities (services and hosts) with identity-contract labels.
CREATE TABLE IF NOT EXISTS entities (
    name        TEXT PRIMARY KEY,
    kind        TEXT NOT NULL CHECK (kind IN ('service','host')),
    host        TEXT,                -- owning host for services, if known
    desc        TEXT NOT NULL DEFAULT '',
    first_seen  INTEGER NOT NULL,    -- unix seconds
    last_seen   INTEGER NOT NULL,    -- unix seconds (newest data observed)
    status      TEXT NOT NULL DEFAULT 'ok' CHECK (status IN ('ok','degraded','down','stale'))
);

-- One row per threshold/SLO rule instance, keyed by (rule_id, entity).
CREATE TABLE IF NOT EXISTS alert_states (
    rule_id     TEXT NOT NULL,
    entity      TEXT NOT NULL,
    state       TEXT NOT NULL CHECK (state IN ('absent','pending','firing','acked','resolved')),
    since       INTEGER NOT NULL,    -- unix seconds in current state (data clock)
    for_secs    INTEGER NOT NULL DEFAULT 0,
    pending_since INTEGER,           -- data-clock seconds when condition became true
    last_notified INTEGER,
    summary     TEXT NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    value       REAL,
    PRIMARY KEY (rule_id, entity)
);

-- Append-only alert event log (retention-pruned).
CREATE TABLE IF NOT EXISTS alert_events (
    id          INTEGER PRIMARY KEY,
    at          INTEGER NOT NULL,    -- wall-clock unix seconds
    rule_id     TEXT NOT NULL,
    entity      TEXT NOT NULL,
    state       TEXT NOT NULL,
    summary     TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    value       REAL,
    ack_token   TEXT
);
CREATE INDEX IF NOT EXISTS idx_events_at ON alert_events(at);

-- Silences: rule_id '' means all rules; entity '' means all entities.
CREATE TABLE IF NOT EXISTS silences (
    id          INTEGER PRIMARY KEY,
    rule_id     TEXT NOT NULL DEFAULT '',
    entity      TEXT NOT NULL DEFAULT '',
    comment     TEXT NOT NULL DEFAULT '',
    starts      INTEGER NOT NULL,
    ends        INTEGER NOT NULL,
    created_at  INTEGER NOT NULL
);

-- Single-use, short-TTL tokens for Pushover deep-link acknowledge.
CREATE TABLE IF NOT EXISTS ack_tokens (
    token_hash  TEXT PRIMARY KEY,
    rule_id     TEXT NOT NULL,
    entity      TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL,
    used_at     INTEGER
);

-- the Pushover outbox. A message lands here on notification, is
-- delivered by the poller pass, and on failure waits out its backoff
-- (30 s doubling, 10 min cap) before the next attempt. Undelivered rows
-- survive a restart (ARCH §7: "Queue in SQLite, retry with backoff").
CREATE TABLE IF NOT EXISTS push_outbox (
    id          INTEGER PRIMARY KEY,
    created_at  INTEGER NOT NULL,
    next_try_at INTEGER NOT NULL,    -- wall clock; due when now >= this
    attempts    INTEGER NOT NULL DEFAULT 0,
    rule_id     TEXT NOT NULL,       -- dedupe + last_notified on delivery
    entity      TEXT NOT NULL,
    state       TEXT NOT NULL,
    summary     TEXT NOT NULL,
    message     TEXT NOT NULL,
    page        INTEGER NOT NULL,
    link        TEXT,
    delivered_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_outbox_due ON push_outbox(next_try_at);

-- metrics pinned from the UI. A pin is a catalog panel for a
-- kind (entity '' = every entity of that kind) or for one entity. Removal is
-- soft (deleted_at) so the UI's Undo can restore it.
CREATE TABLE IF NOT EXISTS pinned_panels (
    id         INTEGER PRIMARY KEY,
    kind       TEXT NOT NULL,          -- host | service
    entity     TEXT NOT NULL DEFAULT '',
    source     TEXT NOT NULL,          -- metric name or suggestion key
    title      TEXT NOT NULL,
    unit       TEXT NOT NULL,
    expr       TEXT NOT NULL,
    position   INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    deleted_at INTEGER
);
-- panels hidden from a kind (entity '') or one entity.
CREATE TABLE IF NOT EXISTS hidden_panels (
    panel_id TEXT NOT NULL,
    entity   TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (panel_id, entity)
);

-- events read from timestamp-valued series. The key is
-- the event itself, so a restart or a re-read never duplicates one.
CREATE TABLE IF NOT EXISTS service_events (
    entity TEXT NOT NULL,
    class  TEXT NOT NULL,           -- run | crash | deploy
    at     INTEGER NOT NULL,        -- the series' value: when it happened
    status TEXT NOT NULL DEFAULT '',-- run: ok | failed
    note   TEXT NOT NULL DEFAULT '',-- failed stage, deploy version
    PRIMARY KEY (entity, class, at)
);

-- self-metric counters, in SQLite so they survive restarts and stay
-- monotonic (a Prometheus counter that resets on every restart hides the
-- very failures it counts). `labels` is the rendered label set, e.g.
-- `channel="pushover",outcome="delivered"`.
CREATE TABLE IF NOT EXISTS counters (
    name   TEXT NOT NULL,
    labels TEXT NOT NULL DEFAULT '',
    value  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (name, labels)
);
"#;

/// One queued Pushover delivery.
#[derive(Debug, Clone)]
pub struct OutboxMsg {
    pub id: i64,
    pub attempts: i64,
    pub rule_id: String,
    pub entity: String,
    pub state: String,
    pub summary: String,
    pub message: String,
    /// "page" | "warn" | "info" (older rows: derived from `page`).
    pub severity: String,
    pub link: Option<String>,
}

/// versioned migrations, tracked in `PRAGMA user_version`.
/// A new schema change is a new step at the END of this list, in its own
/// transaction; steps are never edited once shipped. Every step stays
/// idempotent (pragma_table_info guards) because databases in the field
/// sit at user_version 0 while already carrying some later columns.
const MIGRATIONS: &[(i64, &str, fn(&Connection) -> Result<()>)] = &[
    (1, "base schema", migrate_base_schema),
    (2, "outbox severity", migrate_outbox_severity),
    (3, "ack_tokens rule_ids", migrate_ack_tokens_rule_ids),
    (4, "agent tokens", migrate_agent_tokens),
    (5, "host state", migrate_host_state),
    (6, "status reports", migrate_reports),
    (7, "alert events by instance", migrate_events_by_instance),
    (8, "service hosts", migrate_service_hosts),
    (9, "token entities", migrate_token_entities),
];

/// Step 9 (12 Dec): the entities a token may read, space-separated; "*" is every one. A new
/// token reads none unless given; every token from before keeps the fleet ("*").
fn migrate_token_entities(conn: &Connection) -> Result<()> {
    let has: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('agent_tokens') WHERE name = 'entities'")?
        .exists([])?;
    if !has {
        conn.execute_batch(
            "ALTER TABLE agent_tokens ADD COLUMN entities TEXT NOT NULL DEFAULT '';
             UPDATE agent_tokens SET entities = '*';",
        )?;
    }
    Ok(())
}

/// Step 8: every host a service has series on, not only its owner,
/// so each host page lists it.
fn migrate_service_hosts(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS service_hosts (
            service    TEXT NOT NULL,
            host       TEXT NOT NULL,
            last_seen  INTEGER NOT NULL,
            PRIMARY KEY (service, host)
        );",
    )
}

/// Step 7: the per-instance lookups — the firing moment of
/// a resolved page, an instance's state at a past cursor — without a full
/// scan of 90 days of transitions.
fn migrate_events_by_instance(conn: &Connection) -> Result<()> {
    conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_events_instance ON alert_events(rule_id, entity, state, at);")
}

/// Step 1: the base schema. All CREATE ... IF NOT EXISTS, so re-running
/// it on an existing database is a no-op.
fn migrate_base_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)
}

/// Step 2: outbox rows carry their severity (info has its own
/// Pushover app and priority). Additive, idempotent migration.
fn migrate_outbox_severity(conn: &Connection) -> Result<()> {
    let has_sev: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('push_outbox') WHERE name = 'severity'")?
        .exists([])?;
    if !has_sev {
        conn.execute_batch("ALTER TABLE push_outbox ADD COLUMN severity TEXT;")?;
    }
    Ok(())
}

/// Step 3: one token may ack several rules of the same
/// entity; rule_ids holds the JSON list (NULL = single rule, in rule_id).
/// Additive, idempotent migration, same shape as severity.
fn migrate_ack_tokens_rule_ids(conn: &Connection) -> Result<()> {
    let has_rule_ids: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('ack_tokens') WHERE name = 'rule_ids'")?
        .exists([])?;
    if !has_rule_ids {
        conn.execute_batch("ALTER TABLE ack_tokens ADD COLUMN rule_ids TEXT;")?;
    }
    Ok(())
}

/// Step 4 (AGENTIF §4.2): agent tokens and the per-call audit log.
/// All CREATE ... IF NOT EXISTS, so re-running on a field database is a
/// no-op. The store keeps only sha256(token) plus an 8-hex display prefix.
fn migrate_agent_tokens(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_tokens (
            id            INTEGER PRIMARY KEY,
            name          TEXT NOT NULL,
            prefix        TEXT NOT NULL,
            hash          TEXT NOT NULL UNIQUE,
            scope         TEXT NOT NULL DEFAULT 'read',
            budget_per_min INTEGER NOT NULL DEFAULT 60,
            note          TEXT NOT NULL DEFAULT '',
            created_at    INTEGER NOT NULL,
            expires_at    INTEGER,
            last_used_at  INTEGER,
            revoked_at    INTEGER
        );
        CREATE UNIQUE INDEX IF NOT EXISTS agent_tokens_active_name
            ON agent_tokens(name) WHERE revoked_at IS NULL;
        CREATE TABLE IF NOT EXISTS agent_calls (
            id          INTEGER PRIMARY KEY,
            at          INTEGER NOT NULL,
            token_id    INTEGER NOT NULL,
            tool        TEXT NOT NULL,
            args        TEXT NOT NULL,
            queries     INTEGER NOT NULL,
            ms          INTEGER NOT NULL,
            status      TEXT NOT NULL
        );",
    )
}

/// Step 5: built-in host change events (reboot,
/// kernel change, reboot required) remember the last observed state per
/// host, so a change is detected against the previous pass, not re-fired.
/// CREATE ... IF NOT EXISTS, so re-running on a field database is a no-op.
fn migrate_host_state(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS host_state (
            host            TEXT PRIMARY KEY,
            boot_time       INTEGER,
            kernel          TEXT,
            reboot_required INTEGER NOT NULL DEFAULT 0,
            updated_at      INTEGER NOT NULL
        );",
    )
}

/// Step 6 (contracts/status-report-1.md): runs recorded from status
/// reports (one row per run id, never updated), and the newest report's
/// state per service (build, facts, version) for change detection.
fn migrate_reports(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS report_runs (
            service          TEXT NOT NULL,
            run_id           TEXT NOT NULL,
            label            TEXT NOT NULL DEFAULT '',
            scheduled        INTEGER NOT NULL DEFAULT 0,
            seen_at          INTEGER NOT NULL,
            snapshot_at      INTEGER,
            verdict          TEXT,
            run_json         TEXT NOT NULL,
            PRIMARY KEY (service, run_id)
        );
        CREATE INDEX IF NOT EXISTS report_runs_seen ON report_runs (service, seen_at);
        CREATE TABLE IF NOT EXISTS report_state (
            service       TEXT PRIMARY KEY,
            generated_at  INTEGER NOT NULL,
            contract      TEXT NOT NULL,
            build         TEXT,
            reachable     INTEGER NOT NULL DEFAULT 1,
            facts_json    TEXT,
            updated_at    INTEGER NOT NULL
        );",
    )
}

/// Apply every migration step newer than `PRAGMA user_version`, each in
/// its own transaction with the version bump inside the same
/// transaction. A database at a version NEWER than the last step is an
/// error — open it with a newer curlew, never a silent open.
/// the last schema step this binary knows; `migrate` leaves a
/// database at exactly this `PRAGMA user_version`.
pub fn schema_step() -> i64 {
    MIGRATIONS.last().map(|(v, _, _)| *v).unwrap_or(0)
}

fn migrate(conn: &mut Connection) -> anyhow::Result<()> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let latest = schema_step();
    if current > latest {
        anyhow::bail!(
            "database is at schema {current}, this curlew knows up to {latest}; upgrade curlew"
        );
    }
    for (version, name, step) in MIGRATIONS {
        if *version <= current {
            continue;
        }
        let tx = conn.transaction()?;
        step(&tx)?;
        // PRAGMA takes no bound parameters; the version is our own i64.
        tx.execute_batch(&format!("PRAGMA user_version = {version};"))?;
        tx.commit()?;
        tracing::info!("db: applied migration {version} ({name})");
    }
    Ok(())
}

impl Db {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // trusted_schema=OFF: a restored file's schema can't call side-effecting functions.
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;",
        )?;
        migrate(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// folds the WAL into curlew.db at shutdown and keeps the lock, so
    /// nothing writes after it; the caller exits while holding the guard.
    pub fn checkpoint(&self) -> anyhow::Result<std::sync::MutexGuard<'_, Connection>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let busy: i64 = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        anyhow::ensure!(busy == 0, "WAL checkpoint at shutdown: database busy");
        Ok(c)
    }

    /// give an entity a new name everywhere Curlew keeps one (its
    /// alerts, history, silences, pins, events, host facts), in one
    /// transaction. Run with curlew stopped. Refuses an unknown `old` or a
    /// `new` that is already an entity. Returns the rows changed.
    pub fn rename_entity(&self, old: &str, new: &str) -> anyhow::Result<usize> {
        let mut c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = c.transaction()?;
        let count = |name: &str| -> rusqlite::Result<i64> {
            tx.query_row(
                "SELECT count(*) FROM entities WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
        };
        anyhow::ensure!(count(old)? == 1, "no entity named {old}");
        anyhow::ensure!(count(new)? == 0, "{new} is already an entity");
        let mut n = 0;
        for (table, col) in [
            ("entities", "name"),
            ("entities", "host"),
            ("alert_states", "entity"),
            ("alert_events", "entity"),
            ("silences", "entity"),
            ("ack_tokens", "entity"),
            ("push_outbox", "entity"),
            ("pinned_panels", "entity"),
            ("hidden_panels", "entity"),
            ("service_events", "entity"),
            ("service_hosts", "service"),
            ("service_hosts", "host"),
            ("host_state", "host"),
            ("report_runs", "service"),
            ("report_state", "service"),
        ] {
            n += tx.execute(
                &format!("UPDATE {table} SET {col} = ?2 WHERE {col} = ?1"),
                [old, new],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// drop an entity that discovery no longer sees (stale) and that has no alert history, with everything
    /// keyed on it; a service that named it as its host keeps no host until discovery places it again.
    pub fn forget_entity(&self, name: &str) -> anyhow::Result<usize> {
        let mut c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = c.transaction()?;
        let status: Option<String> = tx
            .query_row("SELECT status FROM entities WHERE name = ?1", [name], |r| {
                r.get(0)
            })
            .optional()?;
        let status = status.ok_or_else(|| anyhow::anyhow!("no entity named {name}"))?;
        anyhow::ensure!(
            status == "stale",
            "{name} is {status}, not stale: discovery still sees it"
        );
        let events: i64 = tx.query_row(
            "SELECT count(*) FROM alert_events WHERE entity = ?1",
            [name],
            |r| r.get(0),
        )?;
        anyhow::ensure!(
            events == 0,
            "{name} has {events} alert event(s): its history is kept"
        );
        let mut n = tx.execute("UPDATE entities SET host = NULL WHERE host = ?1", [name])?;
        for (table, col) in [
            ("entities", "name"),
            ("alert_states", "entity"),
            ("silences", "entity"),
            ("ack_tokens", "entity"),
            ("push_outbox", "entity"),
            ("pinned_panels", "entity"),
            ("hidden_panels", "entity"),
            ("service_events", "entity"),
            ("service_hosts", "service"),
            ("service_hosts", "host"),
            ("host_state", "host"),
            ("report_runs", "service"),
            ("report_state", "service"),
        ] {
            n += tx.execute(&format!("DELETE FROM {table} WHERE {col} = ?1"), [name])?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Upsert an entity observation. Returns true if the entity is new.
    pub fn upsert_entity(
        &self,
        name: &str,
        kind: &str,
        host: Option<&str>,
        desc: &str,
        now: i64,
    ) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let exists = c
            .query_row("SELECT 1 FROM entities WHERE name = ?1", [name], |_| Ok(()))
            .is_ok();
        c.execute(
            "INSERT INTO entities (name, kind, host, desc, first_seen, last_seen, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, 'ok')
             ON CONFLICT(name) DO UPDATE SET
               last_seen = excluded.last_seen,
               kind = excluded.kind,
               host = COALESCE(excluded.host, entities.host),
               desc = CASE WHEN excluded.desc != '' THEN excluded.desc ELSE entities.desc END,
               status = CASE WHEN entities.status = 'stale' THEN 'ok' ELSE entities.status END",
            params![name, kind, host, desc, now],
        )?;
        Ok(!exists)
    }

    /// `service` has series on `host` as of `now`.
    pub fn touch_service_host(&self, service: &str, host: &str, now: i64) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO service_hosts (service, host, last_seen) VALUES (?1, ?2, ?3)
             ON CONFLICT(service, host) DO UPDATE SET last_seen = excluded.last_seen",
            params![service, host, now],
        )?;
        Ok(())
    }

    /// the hosts `service` has series on within `grace` of its newest sighting, newest first.
    pub fn hosts_of(&self, service: &str, grace: i64) -> Result<Vec<String>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT sh.host FROM service_hosts sh JOIN entities e ON e.name = sh.service
             WHERE sh.service = ?1 AND sh.last_seen >= e.last_seen - ?2 ORDER BY sh.last_seen DESC, sh.host",
        )?;
        let rows = stmt.query_map(params![service, grace], |r| r.get(0))?;
        rows.collect()
    }

    /// services with series on `host` within `grace` of their own
    /// newest sighting: a data gap keeps them listed, a move drops the old host.
    pub fn services_on(&self, host: &str, grace: i64) -> Result<Vec<String>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT sh.service FROM service_hosts sh JOIN entities e ON e.name = sh.service
             WHERE sh.host = ?1 AND sh.last_seen >= e.last_seen - ?2 ORDER BY sh.service",
        )?;
        let rows = stmt.query_map(params![host, grace], |r| r.get(0))?;
        rows.collect()
    }

    pub fn set_entity_status(&self, name: &str, status: &str) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "UPDATE entities SET status = ?2 WHERE name = ?1",
            params![name, status],
        )?;
        Ok(())
    }

    pub fn get_entity(&self, name: &str) -> Result<Option<Entity>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT name, kind, host, desc, first_seen, last_seen, status FROM entities WHERE name = ?1", )?;
        let rows = stmt.query_map([name], |r| {
            Ok(Entity {
                name: r.get(0)?,
                kind: r.get(1)?,
                host: r.get(2)?,
                desc: r.get(3)?,
                first_seen: r.get(4)?,
                last_seen: r.get(5)?,
                status: r.get(6)?,
            })
        })?;
        let next = rows.into_iter().next().transpose()?;
        Ok(next)
    }

    pub fn list_entities(&self) -> Result<Vec<Entity>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c
            .prepare("SELECT name, kind, host, desc, first_seen, last_seen, status FROM entities ORDER BY kind, name")?;
        let rows = stmt.query_map([], |r| {
            Ok(Entity {
                name: r.get(0)?,
                kind: r.get(1)?,
                host: r.get(2)?,
                desc: r.get(3)?,
                first_seen: r.get(4)?,
                last_seen: r.get(5)?,
                status: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    /// resolve every active alert state (pending, firing, acked)
    /// whose rule id is not in `known`, recording a "resolved" transition
    /// ("rule removed from the config"). Returns the (rule, entity) closed.
    pub fn close_orphan_states(
        &self,
        known: &std::collections::HashSet<&str>,
        now: i64,
    ) -> Result<Vec<(String, String)>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT rule_id, entity, summary, state FROM alert_states WHERE state IN ('pending','firing','acked')",
        )?;
        let rows: Vec<(String, String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_>>()?;
        let mut closed = Vec::new();
        for (rule, entity, summary, state) in
            rows.into_iter().filter(|r| !known.contains(r.0.as_str()))
        {
            c.execute(
                "UPDATE alert_states SET state = 'resolved', since = ?3, pending_since = NULL WHERE rule_id = ?1 AND entity = ?2",
                params![rule, entity, now],
            )?;
            // A pending alert never fired: it is closed, not "resolved".
            if state == "pending" {
                closed.push((rule, entity));
                continue;
            }
            c.execute(
                "INSERT INTO alert_events (at, rule_id, entity, state, summary, description, value) VALUES (?1, ?2, ?3, 'resolved', ?4, 'rule removed from the config', NULL)",
                params![now, rule, entity, summary],
            )?;
            closed.push((rule, entity));
        }
        Ok(closed)
    }

    pub fn set_alert_state(
        &self,
        rule_id: &str,
        entity: &str,
        state: &str,
        since: i64,
        for_secs: i64,
        pending_since: Option<i64>,
        last_notified: Option<i64>,
        summary: &str,
        description: &str,
        value: Option<f64>,
    ) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO alert_states (rule_id, entity, state, since, for_secs, pending_since, last_notified, summary, description, value)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
             ON CONFLICT(rule_id, entity) DO UPDATE SET
               state = excluded.state, since = excluded.since, for_secs = excluded.for_secs,
               pending_since = excluded.pending_since, last_notified = excluded.last_notified,
               summary = excluded.summary, description = excluded.description, value = excluded.value",
            params![rule_id, entity, state, since, for_secs, pending_since, last_notified, summary, description, value],
        )?;
        Ok(())
    }

    /// Whether the alert has a state row at all (resolved ones included).
    pub fn alert_known(&self, rule_id: &str, entity: &str) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.query_row(
            "SELECT 1 FROM alert_states WHERE rule_id = ?1 AND entity = ?2",
            [rule_id, entity],
            |_| Ok(()),
        )
        .optional()
        .map(|r| r.is_some())
    }

    /// when an alert was last acknowledged (the "Acknowledged at" line).
    pub fn acked_at(&self, rule_id: &str, entity: &str) -> Result<Option<i64>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.query_row(
            "SELECT MAX(at) FROM alert_events WHERE rule_id = ?1 AND entity = ?2 AND state = 'acked'",
            [rule_id, entity],
            |r| r.get(0),
        )
    }

    pub fn load_alert_states(&self) -> Result<Vec<AlertState>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT rule_id, entity, state, since, for_secs, pending_since, last_notified, summary, description, value
             FROM alert_states WHERE state IN ('pending','firing','acked')",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(AlertState {
                rule_id: r.get(0)?,
                entity: r.get(1)?,
                state: r.get(2)?,
                since: r.get(3)?,
                for_secs: r.get(4)?,
                pending_since: r.get(5)?,
                last_notified: r.get(6)?,
                summary: r.get(7)?,
                description: r.get(8)?,
                value: r.get(9)?,
            })
        })?;
        rows.collect()
    }

    pub fn insert_alert_event(
        &self,
        at: i64,
        rule_id: &str,
        entity: &str,
        state: &str,
        summary: &str,
        description: &str,
        value: Option<f64>,
        ack_token: Option<&str>,
    ) -> Result<i64> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO alert_events (at, rule_id, entity, state, summary, description, value, ack_token)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![at, rule_id, entity, state, summary, description, value, ack_token],
        )?;
        Ok(c.last_insert_rowid())
    }

    /// Recent events for the feed, newest first.
    /// In-place value refresh that only applies if the state is still the
    /// state the evaluation pass started from. This keeps a 10-second-old
    /// pass from clobbering an ack (or silence transition) that happened
    /// while the pass was in flight.
    pub fn refresh_alert_value(
        &self,
        rule_id: &str,
        entity: &str,
        expected_state: &str,
        value: Option<f64>,
        summary: Option<&str>,
    ) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        Ok(c.execute(
            "UPDATE alert_states SET value = ?3, summary = COALESCE(?5, summary) WHERE rule_id = ?1 AND entity = ?2 AND state = ?4",
            params![rule_id, entity, value, expected_state, summary],
        )? > 0)
    }

    /* ---------------- pins and hidden panels ---------------- */

    #[allow(clippy::too_many_arguments)]
    pub fn add_pin(
        &self,
        kind: &str,
        entity: &str,
        source: &str,
        title: &str,
        unit: &str,
        expr: &str,
        now: i64,
    ) -> Result<i64> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let pos: i64 = c.query_row(
            "SELECT COALESCE(MAX(position), 0) + 1 FROM pinned_panels",
            [],
            |r| r.get(0),
        )?;
        c.execute(
            "INSERT INTO pinned_panels (kind, entity, source, title, unit, expr, position, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![kind, entity, source, title, unit, expr, pos, now],
        )?;
        Ok(c.last_insert_rowid())
    }

    /// Pins made from a suggestion take its current title, unit and query
    /// (the stored copy was the suggestion at pin time). Returns the rows changed.
    pub fn refresh_pins(&self, source: &str, title: &str, unit: &str, expr: &str) -> Result<usize> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "UPDATE pinned_panels SET title = ?2, unit = ?3, expr = ?4 WHERE source = ?1 AND NOT (title = ?2 AND unit = ?3 AND expr = ?4)",
            params![source, title, unit, expr],
        )
    }

    /// Live pins, in display order.
    pub fn pins(&self) -> Result<Vec<Pin>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT id, kind, entity, source, title, unit, expr, position FROM pinned_panels WHERE deleted_at IS NULL ORDER BY position, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Pin {
                id: r.get(0)?,
                kind: r.get(1)?,
                entity: r.get(2)?,
                source: r.get(3)?,
                title: r.get(4)?,
                unit: r.get(5)?,
                expr: r.get(6)?,
                position: r.get(7)?,
            })
        })?;
        rows.collect()
    }

    /// Soft-delete (true) or restore (false) a pin; true when a row changed.
    pub fn set_pin_deleted(&self, id: i64, deleted: bool, now: i64) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let n = if deleted {
            c.execute(
                "UPDATE pinned_panels SET deleted_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
                params![id, now],
            )?
        } else {
            c.execute("UPDATE pinned_panels SET deleted_at = NULL WHERE id = ?1 AND deleted_at IS NOT NULL", params![id])?
        };
        Ok(n == 1)
    }

    /// Swap a pin with its neighbour among the pins sharing its kind.
    pub fn move_pin(&self, id: i64, up: bool) -> Result<bool> {
        let mut c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = c.transaction()?;
        let found: Option<(String, i64)> = tx
            .query_row(
                "SELECT kind, position FROM pinned_panels WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let Some((kind, pos)) = found else {
            return Ok(false);
        };
        let sql = if up {
            "SELECT id, position FROM pinned_panels WHERE kind = ?1 AND deleted_at IS NULL AND position < ?2 ORDER BY position DESC LIMIT 1"
        } else {
            "SELECT id, position FROM pinned_panels WHERE kind = ?1 AND deleted_at IS NULL AND position > ?2 ORDER BY position ASC LIMIT 1"
        };
        let other: Option<(i64, i64)> = tx
            .query_row(sql, params![kind, pos], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok();
        let Some((oid, opos)) = other else {
            return Ok(false);
        };
        tx.execute(
            "UPDATE pinned_panels SET position = ?2 WHERE id = ?1",
            params![id, opos],
        )?;
        tx.execute(
            "UPDATE pinned_panels SET position = ?2 WHERE id = ?1",
            params![oid, pos],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn set_hidden(&self, panel_id: &str, entity: &str, hidden: bool) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        if hidden {
            c.execute(
                "INSERT OR IGNORE INTO hidden_panels (panel_id, entity) VALUES (?1, ?2)",
                params![panel_id, entity],
            )?;
        } else {
            c.execute(
                "DELETE FROM hidden_panels WHERE panel_id = ?1 AND entity = ?2",
                params![panel_id, entity],
            )?;
        }
        Ok(())
    }

    /// (panel_id, entity) pairs; entity "" = hidden for the whole kind.
    pub fn hidden_panels(&self) -> Result<Vec<(String, String)>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare("SELECT panel_id, entity FROM hidden_panels ORDER BY panel_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /* ---------------- service events ---------------- */

    pub fn service_event_exists(&self, entity: &str, class: &str, at: i64) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt =
            c.prepare("SELECT 1 FROM service_events WHERE entity = ?1 AND class = ?2 AND at = ?3")?;
        let found = stmt.exists(params![entity, class, at])?;
        Ok(found)
    }

    /// Insert once; true when this call added it.
    pub fn insert_service_event(
        &self,
        entity: &str,
        class: &str,
        at: i64,
        status: &str,
        note: &str,
    ) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let n = c.execute(
            "INSERT OR IGNORE INTO service_events (entity, class, at, status, note) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![entity, class, at, status, note],
        )?;
        Ok(n == 1)
    }

    /// (entity, class, at, status, note) since `since`, oldest first.
    pub fn service_events_since(
        &self,
        since: i64,
    ) -> Result<Vec<(String, String, i64, String, String)>> {
        self.service_events_between(since, i64::MAX)
    }

    /// whether the host's newest reboot or reboot-required event is
    /// a reboot-required one that has not cleared.
    pub fn reboot_required_open(&self, host: &str) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let newest: Option<(String, String)> = c
            .query_row(
                "SELECT class, status FROM service_events WHERE entity = ?1 AND class IN ('reboot', 'reboot_required') ORDER BY at DESC, rowid DESC LIMIT 1",
                [host],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(matches!(newest, Some((c, s)) if c == "reboot_required" && s != "cleared"))
    }

    /// review: service events in `[from, to]`, bounded in SQL.
    pub fn service_events_between(
        &self,
        from: i64,
        to: i64,
    ) -> Result<Vec<(String, String, i64, String, String)>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT entity, class, at, status, note FROM service_events WHERE at >= ?1 AND at <= ?2 ORDER BY at ASC",
        )?;
        let rows = stmt.query_map([from, to], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        rows.collect()
    }

    pub fn prune_service_events(&self, before: i64) -> Result<usize> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute("DELETE FROM service_events WHERE at < ?1", [before])
    }

    /* ---------------- host state ---------------- */

    /// (boot_time, kernel, reboot_required, updated_at) for a host; None
    /// when it was never seen. A failed host query never clears these.
    pub fn get_host_state(
        &self,
        host: &str,
    ) -> Result<Option<(Option<i64>, Option<String>, bool, i64)>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT boot_time, kernel, reboot_required, updated_at FROM host_state WHERE host = ?1",
        )?;
        let mut rows = stmt.query_map([host], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0, r.get(3)?))
        })?;
        match rows.next() {
            Some(row) => row.map(Some),
            None => Ok(None),
        }
    }

    /// Upsert a host's last observed state.
    pub fn set_host_state(
        &self,
        host: &str,
        boot_time: Option<i64>,
        kernel: Option<&str>,
        reboot_required: bool,
        updated_at: i64,
    ) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO host_state (host, boot_time, kernel, reboot_required, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(host) DO UPDATE SET
                 boot_time = excluded.boot_time,
                 kernel = excluded.kernel,
                 reboot_required = excluded.reboot_required,
                 updated_at = excluded.updated_at",
            params![host, boot_time, kernel, reboot_required as i64, updated_at],
        )?;
        Ok(())
    }

    /* ---------------- status reports ---------------- */

    /// Record a run the first time its id is seen; false when it was
    /// already recorded (runs are recorded on id change, never updated).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_report_run(
        &self,
        service: &str,
        run_id: &str,
        label: &str,
        scheduled: bool,
        seen_at: i64,
        snapshot_at: Option<i64>,
        verdict: Option<&str>,
        run_json: &str,
    ) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let n = c.execute(
            "INSERT OR IGNORE INTO report_runs (service, run_id, label, scheduled, seen_at, snapshot_at, verdict, run_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![service, run_id, label, scheduled as i64, seen_at, snapshot_at, verdict, run_json],
        )?;
        Ok(n == 1)
    }

    /// A service's recorded runs seen since `since`, newest first:
    /// (run_id, label, scheduled, seen_at, verdict, run_json).
    pub fn report_runs_since(
        &self,
        service: &str,
        since: i64,
        limit: usize,
    ) -> Result<Vec<(String, String, bool, i64, Option<String>, String)>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT run_id, label, scheduled, seen_at, verdict, run_json FROM report_runs
             WHERE service = ?1 AND seen_at >= ?2 ORDER BY seen_at DESC, run_id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![service, since, limit as i64], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get::<_, i64>(2)? != 0,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        rows.collect()
    }

    /// when Curlew recorded its first run from this service's
    /// status report (the earliest `seen_at`), if any.
    pub fn first_report_run_seen(&self, service: &str) -> Result<Option<i64>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.query_row(
            "SELECT MIN(seen_at) FROM report_runs WHERE service = ?1",
            [service],
            |r| r.get(0),
        )
    }

    /// The newest report's state for a service:
    /// (generated_at, contract, build, reachable, facts_json, updated_at).
    #[allow(clippy::type_complexity)]
    pub fn get_report_state(
        &self,
        service: &str,
    ) -> Result<Option<(i64, String, Option<String>, bool, Option<String>, i64)>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT generated_at, contract, build, reachable, facts_json, updated_at FROM report_state WHERE service = ?1",
        )?;
        let mut rows = stmt.query_map([service], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        match rows.next() {
            Some(row) => row.map(Some),
            None => Ok(None),
        }
    }

    /// Upsert the newest report's state for a service.
    pub fn set_report_state(
        &self,
        service: &str,
        generated_at: i64,
        contract: &str,
        build: Option<&str>,
        reachable: bool,
        facts_json: Option<&str>,
        updated_at: i64,
    ) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO report_state (service, generated_at, contract, build, reachable, facts_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(service) DO UPDATE SET
                 generated_at = excluded.generated_at,
                 contract = excluded.contract,
                 build = excluded.build,
                 reachable = excluded.reachable,
                 facts_json = excluded.facts_json,
                 updated_at = excluded.updated_at",
            params![service, generated_at, contract, build, reachable as i64, facts_json, updated_at],
        )?;
        Ok(())
    }

    /* ---------------- self-metric counters ---------------- */

    /// Add `by` to a counter (created at 0).
    pub fn incr(&self, name: &str, labels: &str, by: i64) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO counters (name, labels, value) VALUES (?1, ?2, ?3)\n             ON CONFLICT(name, labels) DO UPDATE SET value = value + excluded.value",
            params![name, labels, by],
        )?;
        Ok(())
    }

    /// Every counter, ordered by name then labels.
    pub fn counters(&self) -> Result<Vec<(String, String, i64)>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt =
            c.prepare("SELECT name, labels, value FROM counters ORDER BY name, labels")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect()
    }

    /// One counter's value (0 when absent).
    pub fn counter(&self, name: &str, labels: &str) -> Result<i64> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let v: Option<i64> = c
            .query_row(
                "SELECT value FROM counters WHERE name = ?1 AND labels = ?2",
                params![name, labels],
                |r| r.get(0),
            )
            .ok();
        Ok(v.unwrap_or(0))
    }

    /// Drop counters whose name starts with `prefix` and whose labels sort
    /// before `before` (the per-day Pushover usage rows: `day="YYYY-MM-DD"`).
    pub fn prune_counters(&self, prefix: &str, before: &str) -> Result<usize> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "DELETE FROM counters WHERE name LIKE ?1 || '%' AND labels < ?2",
            params![prefix, before],
        )
    }

    /// Undelivered outbox rows (the delivery backlog).
    pub fn outbox_depth(&self) -> Result<i64> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.query_row(
            "SELECT COUNT(*) FROM push_outbox WHERE delivered_at IS NULL",
            [],
            |r| r.get(0),
        )
    }

    /* ---------------- Pushover outbox ---------------- */

    /// Queue one notification. `attempts` starts at 0; the first try is
    /// due immediately.
    pub fn queue_push(
        &self,
        now: i64,
        rule_id: &str,
        entity: &str,
        state: &str,
        summary: &str,
        message: &str,
        severity: &str,
        link: Option<&str>,
        not_before: i64,
    ) -> Result<i64> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO push_outbox (created_at, next_try_at, attempts, rule_id, entity, state, summary, message, page, link, severity)\n             VALUES (?1, ?9, 0, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?10)",
            params![now, rule_id, entity, state, summary, message, (severity == "page") as i64, link, not_before.max(now), severity],
        )?;
        Ok(c.last_insert_rowid())
    }

    /// Delete every undelivered message; returns each as `rule@entity`, oldest first.
    /// A restored outbox is the backup's, so what it still holds is stale.
    pub fn drop_undelivered_pushes(&self) -> Result<Vec<String>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let names = c
            .prepare("SELECT rule_id || '@' || entity FROM push_outbox WHERE delivered_at IS NULL ORDER BY id")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        c.execute("DELETE FROM push_outbox WHERE delivered_at IS NULL", [])?;
        Ok(names)
    }

    /// Firing and acked alerts as `rule@entity`, with `last_notified` set to `now`: a restored
    /// alert last notified long ago would otherwise repeat on the first pass.
    pub fn restart_repeats(&self, now: i64) -> Result<Vec<String>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let names = c
            .prepare("SELECT rule_id || '@' || entity FROM alert_states WHERE state IN ('firing', 'acked') ORDER BY rule_id, entity")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        c.execute(
            "UPDATE alert_states SET last_notified = ?1 WHERE state IN ('firing', 'acked')",
            params![now],
        )?;
        Ok(names)
    }

    /// Undelivered messages that are due, oldest first, capped.
    pub fn due_pushes(&self, now: i64, limit: usize) -> Result<Vec<OutboxMsg>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT id, attempts, rule_id, entity, state, summary, message, page, link, severity\n             FROM push_outbox WHERE delivered_at IS NULL AND next_try_at <= ?1\n             ORDER BY id LIMIT ?2", )?;
        let rows = stmt.query_map(params![now, limit as i64], |r| {
            Ok(OutboxMsg {
                id: r.get(0)?,
                attempts: r.get(1)?,
                rule_id: r.get(2)?,
                entity: r.get(3)?,
                state: r.get(4)?,
                summary: r.get(5)?,
                message: r.get(6)?,
                severity: r.get::<_, Option<String>>(9)?.unwrap_or_else(|| {
                    if r.get::<_, i64>(7).unwrap_or(0) != 0 {
                        "page".into()
                    } else {
                        "warn".into()
                    }
                }),
                link: r.get(8)?,
            })
        })?;
        rows.collect::<std::result::Result<_, _>>()
    }

    /// Record a failed attempt: bump the counter and push the retry out
    /// on the 30 s doubling schedule (10 min cap).
    pub fn outbox_fail(&self, id: i64, attempts: i64, next_try_at: i64) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "UPDATE push_outbox SET attempts = ?2, next_try_at = ?3 WHERE id = ?1",
            params![id, attempts, next_try_at],
        )?;
        Ok(())
    }

    /// Mark delivered; the row is kept (audit) and excluded from due lists.
    pub fn outbox_delivered(&self, id: i64, at: i64) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "UPDATE push_outbox SET delivered_at = ?2 WHERE id = ?1",
            params![id, at],
        )?;
        Ok(())
    }

    /// Pending (undelivered, unsent) outbox rows for one rule instance.
    /// The repeat path uses this so a failed first page is not duplicated
    /// every pass — the backoff schedule is the only retry (L5).
    pub fn pending_pushes(&self, rule_id: &str, entity: &str, state: &str) -> Result<usize> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM push_outbox WHERE rule_id = ?1 AND entity = ?2 AND state = ?3 AND delivered_at IS NULL",
            params![rule_id, entity, state],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Drop delivered rows older than `cutoff` (outbox retention).
    pub fn prune_outbox(&self, cutoff: i64) -> Result<usize> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let n = c.execute(
            "DELETE FROM push_outbox WHERE delivered_at IS NOT NULL AND delivered_at < ?1",
            params![cutoff],
        )?;
        Ok(n)
    }

    /// Stamp last_notified only if the alert is still in the given state.
    pub fn touch_last_notified(
        &self,
        rule_id: &str,
        entity: &str,
        expected_state: &str,
        ts: i64,
    ) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        Ok(c.execute(
            "UPDATE alert_states SET last_notified = ?3 WHERE rule_id = ?1 AND entity = ?2 AND state = ?4",
            params![rule_id, entity, ts, expected_state],
        )? > 0)
    }

    /// one entity's alert events since `since`, oldest first — the
    /// scrub track's firing intervals are built from them.
    pub fn entity_events_since(&self, entity: &str, since: i64) -> Result<Vec<AlertEvent>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT at, rule_id, entity, state, summary, description, value FROM alert_events\n             WHERE entity = ?1 AND at >= ?2 ORDER BY at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![entity, since], |r| {
            Ok(AlertEvent {
                at: r.get(0)?,
                rule_id: r.get(1)?,
                entity: r.get(2)?,
                state: r.get(3)?,
                summary: r.get(4)?,
                description: r.get(5)?,
                value: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    /// review: each alert instance's state at `at` — its newest
    /// transition in `[from, at]` — with the summary, description and value
    /// of its newest firing (an ack's description is how it was acked, not
    /// the rule's). (rule, entity, state, firing_at, summary, description, value)
    #[allow(clippy::type_complexity)]
    pub fn states_at(
        &self,
        from: i64,
        at: i64,
    ) -> Result<
        Vec<(
            String,
            String,
            String,
            Option<i64>,
            String,
            String,
            Option<f64>,
        )>,
    > {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT l.rule_id, l.entity, l.state, f.at, COALESCE(f.summary, l.summary), COALESCE(f.description, l.description), COALESCE(f.value, l.value)
             FROM alert_events l
             LEFT JOIN alert_events f ON f.id = (
                 SELECT id FROM alert_events WHERE rule_id = l.rule_id AND entity = l.entity AND state = 'firing' AND at <= ?2
                 ORDER BY at DESC, id DESC LIMIT 1)
             WHERE l.id IN (SELECT MAX(id) FROM alert_events WHERE at >= ?1 AND at <= ?2 GROUP BY rule_id, entity)",
        )?;
        let rows = stmt.query_map(params![from, at], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?;
        rows.collect()
    }

    /// when this alert instance last entered `state` at or before
    /// `before` (the firing moment a resolved page row links to).
    pub fn last_transition_at(
        &self,
        rule_id: &str,
        entity: &str,
        state: &str,
        before: i64,
    ) -> Result<Option<i64>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.query_row(
            "SELECT MAX(at) FROM alert_events WHERE rule_id = ?1 AND entity = ?2 AND state = ?3 AND at <= ?4",
            params![rule_id, entity, state, before],
            |r| r.get(0),
        )
    }

    /// resolve transitions since `since`, newest first — a time
    /// window, not a row count.
    /// review: resolves in `[from, to]`, bounded in SQL (a past
    /// cursor must not read every row up to now).
    pub fn resolved_events_between(&self, from: i64, to: i64) -> Result<Vec<AlertEvent>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT at, rule_id, entity, state, summary, description, value FROM alert_events
             WHERE state = 'resolved' AND at >= ?1 AND at <= ?2 ORDER BY at DESC, id DESC",
        )?;
        let rows = stmt.query_map([from, to], |r| {
            Ok(AlertEvent {
                at: r.get(0)?,
                rule_id: r.get(1)?,
                entity: r.get(2)?,
                state: r.get(3)?,
                summary: r.get(4)?,
                description: r.get(5)?,
                value: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    pub fn recent_events(&self, limit: usize) -> Result<Vec<AlertEvent>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c
            .prepare("SELECT at, rule_id, entity, state, summary, description, value FROM alert_events ORDER BY at DESC, id DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(AlertEvent {
                at: r.get(0)?,
                rule_id: r.get(1)?,
                entity: r.get(2)?,
                state: r.get(3)?,
                summary: r.get(4)?,
                description: r.get(5)?,
                value: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    /// events in [from, to), oldest first, optionally one entity's or
    /// one rule's — the Grafana side-by-side comparison reads the history
    /// through this window. The filters run before the limit, which keeps the
    /// newest.
    pub fn events_between(
        &self,
        from: i64,
        to: i64,
        entity: Option<&str>,
        rule: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AlertEvent>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT at, rule_id, entity, state, summary, description, value FROM (\n             SELECT * FROM alert_events\n             WHERE at >= ?1 AND at < ?2 AND (?3 IS NULL OR entity = ?3) AND (?4 IS NULL OR rule_id = ?4)\n             ORDER BY at DESC, id DESC LIMIT ?5) ORDER BY at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![from, to, entity, rule, limit as i64], |r| {
            Ok(AlertEvent {
                at: r.get(0)?,
                rule_id: r.get(1)?,
                entity: r.get(2)?,
                state: r.get(3)?,
                summary: r.get(4)?,
                description: r.get(5)?,
                value: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    /// events with an id above `after` and at or after `from`, oldest
    /// first, with their ids, and the highest id there is (0 when none): the
    /// relay's cursor, and its way back after a restore (N2). A "resolved"
    /// that follows "pending" never fired, so it reads "cleared" (S2: owners
    /// hear no pending changes).
    pub fn events_after(
        &self,
        after: i64,
        from: i64,
        limit: usize,
    ) -> Result<(Vec<(i64, AlertEvent)>, i64)> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let max_id: i64 =
            c.query_row("SELECT COALESCE(MAX(id), 0) FROM alert_events", [], |r| {
                r.get(0)
            })?;
        let mut stmt = c.prepare(
            "SELECT id, at, rule_id, entity,
                    CASE WHEN state = 'resolved' AND (SELECT p.state FROM alert_events p
                        WHERE p.rule_id = e.rule_id AND p.entity = e.entity AND p.id < e.id
                        ORDER BY p.id DESC LIMIT 1) = 'pending' THEN 'cleared' ELSE state END,
                    summary, description, value
             FROM alert_events e WHERE id > ?1 AND at >= ?2 ORDER BY id ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![after, from, limit as i64], |r| {
            Ok((
                r.get(0)?,
                AlertEvent {
                    at: r.get(1)?,
                    rule_id: r.get(2)?,
                    entity: r.get(3)?,
                    state: r.get(4)?,
                    summary: r.get(5)?,
                    description: r.get(6)?,
                    value: r.get(7)?,
                },
            ))
        })?;
        Ok((rows.collect::<Result<_>>()?, max_id))
    }

    pub fn prune_events(&self, older_than: i64) -> Result<usize> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let n = c.execute("DELETE FROM alert_events WHERE at < ?1", [older_than])?;
        Ok(n)
    }

    // ---- silences ----

    pub fn add_silence(
        &self,
        rule_id: &str,
        entity: &str,
        comment: &str,
        starts: i64,
        ends: i64,
        now: i64,
    ) -> Result<i64> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO silences (rule_id, entity, comment, starts, ends, created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![rule_id, entity, comment, starts, ends, now],
        )?;
        Ok(c.last_insert_rowid())
    }

    pub fn active_silences(&self, now: i64) -> Result<Vec<Silence>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT id, rule_id, entity, comment, starts, ends FROM silences WHERE starts <= ?1 AND ends > ?1 ORDER BY starts DESC",
        )?;
        let rows = stmt.query_map([now], |r| {
            Ok(Silence {
                id: r.get(0)?,
                rule_id: r.get(1)?,
                entity: r.get(2)?,
                comment: r.get(3)?,
                starts: r.get(4)?,
                ends: r.get(5)?,
            })
        })?;
        rows.collect()
    }

    /// Active silences plus recently ended ones, newest first (for the UI).
    pub fn all_silences(&self, now: i64, limit: usize) -> Result<Vec<Silence>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = c.prepare(
            "SELECT id, rule_id, entity, comment, starts, ends FROM silences WHERE ends >= ?1 - 7*86400 ORDER BY starts DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit as i64], |r| {
            Ok(Silence {
                id: r.get(0)?,
                rule_id: r.get(1)?,
                entity: r.get(2)?,
                comment: r.get(3)?,
                starts: r.get(4)?,
                ends: r.get(5)?,
            })
        })?;
        rows.collect()
    }

    pub fn remove_silence(&self, id: i64) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        Ok(c.execute("DELETE FROM silences WHERE id = ?1", [id])? > 0)
    }

    #[allow(dead_code)] // single-pair probe; poller batches via active_silences
    pub fn is_silenced(&self, rule_id: &str, entity: &str, now: i64) -> Result<bool> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let n: i64 = c.query_row(
            "SELECT COUNT(*) FROM silences WHERE starts <= ?3 AND ends > ?3
             AND (rule_id = '' OR rule_id = ?1) AND (entity = '' OR entity = ?2)",
            params![rule_id, entity, now],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    // ---- ack tokens ----

    pub fn insert_ack_token(
        &self,
        token_hash: &str,
        rule_id: &str,
        entity: &str,
        now: i64,
        ttl_secs: i64,
    ) -> Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO ack_tokens (token_hash, rule_id, entity, created_at, expires_at) VALUES (?1,?2,?3,?4,?5)",
            params![token_hash, rule_id, entity, now, now + ttl_secs],
        )?;
        Ok(())
    }

    /// one token acks every listed rule of the entity. Stores
    /// rule_id = rule_ids[0] and rule_ids = the JSON array.
    pub fn insert_group_ack_token(
        &self,
        token_hash: &str,
        entity: &str,
        rule_ids: &[String],
        now: i64,
        ttl_secs: i64,
    ) -> Result<()> {
        let rule_ids_json = serde_json::to_string(rule_ids)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "INSERT INTO ack_tokens (token_hash, rule_id, entity, created_at, expires_at, rule_ids)\n             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![token_hash, rule_ids[0], entity, now, now + ttl_secs, rule_ids_json],
        )?;
        Ok(())
    }

    /// Atomically consume a token. Returns the (rule_ids, entity) it maps to:
    /// the full list when the token carries one, otherwise `vec![rule_id]`.
    pub fn use_ack_token(
        &self,
        token_hash: &str,
        now: i64,
    ) -> Result<Option<(Vec<String>, String)>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let row: Option<(String, String, Option<String>, i64, Option<i64>)> = c
            .query_row(
                "SELECT rule_id, entity, rule_ids, expires_at, used_at FROM ack_tokens WHERE token_hash = ?1",
                [token_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .ok();
        let Some((rule_id, entity, rule_ids, expires_at, used_at)) = row else {
            return Ok(None);
        };
        if used_at.is_some() || expires_at <= now {
            return Ok(None);
        }
        c.execute(
            "UPDATE ack_tokens SET used_at = ?2 WHERE token_hash = ?1 AND used_at IS NULL",
            params![token_hash, now],
        )?;
        let rule_ids = rule_ids
            .and_then(|j| serde_json::from_str::<Vec<String>>(&j).ok())
            .filter(|v: &Vec<String>| !v.is_empty())
            .unwrap_or_else(|| vec![rule_id.clone()]);
        Ok(Some((rule_ids, entity)))
    }

    // agent tokens (D15, AGENTIF §4.1–4.2). The store keeps only the
    // sha256 hex and the 8-hex prefix; no function below ever returns the
    // hash. `now` is passed in so status is computed from a single clock.

    /// Refuse to create a second active token with the same name (revoked or
    /// expired names are free again).
    pub fn agent_token_add(
        &self,
        name: &str,
        prefix: &str,
        hash: &str,
        budget_per_min: i64,
        note: &str,
        now: i64,
        expires_at: Option<i64>,
        entities: &str,
    ) -> anyhow::Result<i64> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        // The partial unique index (AGENTIF §4.2) reserves a name for any
        // unrevoked token. An expired one is retired here (revoked_at = now),
        // so its name can be reused; only a live (or still-gracing) token
        // with revoked_at IS NULL blocks the add.
        c.execute(
            "UPDATE agent_tokens SET revoked_at = ?2
             WHERE name = ?1 AND revoked_at IS NULL AND expires_at IS NOT NULL AND expires_at <= ?2",
            params![name, now],
        )?;
        let live: bool = c
            .prepare("SELECT 1 FROM agent_tokens WHERE name = ?1 AND revoked_at IS NULL")?
            .exists(params![name])?;
        if live {
            anyhow::bail!("a token named {name} is already active; revoke it first or use rotate");
        }
        let id = c
            .execute(
                "INSERT INTO agent_tokens (name, prefix, hash, budget_per_min, note, created_at, expires_at, entities)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![name, prefix, hash, budget_per_min, note, now, expires_at, entities],
            )
            .map(|_| c.last_insert_rowid())?;
        Ok(id)
    }

    /// Every token (active, retired, expired and revoked) with a computed
    /// status and its 24 h call count. Never the hash.
    pub fn agent_token_list(&self, now: i64) -> anyhow::Result<Vec<AgentTokenRow>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut st = c.prepare(&format!(
            "{AGENT_TOKEN_COLS} ORDER BY revoked_at IS NULL DESC, created_at DESC"
        ))?;
        let rows = st.query_map(params![now], |r| agent_token_from_row(r, now))?;
        rows.collect::<Result<Vec<_>>>()
            .map_err(anyhow::Error::from)
    }

    /// Revoke the not-yet-revoked token(s) whose name or prefix matches
    /// exactly. Returns what was revoked; empty = nothing matched.
    pub fn agent_token_revoke(
        &self,
        name_or_prefix: &str,
        now: i64,
    ) -> anyhow::Result<Vec<AgentTokenRow>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let n = c.execute(
            // A retiring token (revoked_at still in the future, from a
            // rotate with grace) is cut off now too: revoke means now.
            "UPDATE agent_tokens SET revoked_at = ?2
             WHERE (revoked_at IS NULL OR revoked_at > ?2) AND (name = ?1 OR prefix = ?1)",
            params![name_or_prefix, now],
        )?;
        let mut out = Vec::new();
        if n > 0 {
            let mut st = c.prepare(AGENT_TOKEN_COLS)?;
            let rows = st.query_map(params![now], |r| agent_token_from_row(r, now))?;
            out = rows
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .filter(|t| {
                    t.revoked_at == Some(now)
                        && (t.name == name_or_prefix || t.prefix == name_or_prefix)
                })
                .collect();
        }
        Ok(out)
    }

    /// Rotate: the old token retires into a grace period — its revoked_at is
    /// set to `now + grace_secs` (grace 0 = revoked at once), so it stays
    /// valid while the new one is active — and a new token is added for the
    /// same name. ONE transaction: the name is live only before or after.
    /// Errors if `name` has no live token (one with revoked_at IS NULL;
    /// a still-gracing row is already retired). Returns the new row id and
    /// the old row as it stands after the update.
    pub fn agent_token_rotate(
        &self,
        name: &str,
        now: i64,
        grace_secs: i64,
        prefix: &str,
        hash: &str,
        budget_per_min: i64,
        note: &str,
        expires_at: Option<i64>,
        entities: &str,
    ) -> anyhow::Result<(i64, AgentTokenRow)> {
        let mut c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = c.transaction()?;
        // The live row is the unretired one (revoked_at IS NULL) — the
        // partial unique index guarantees at most one. A still-gracing
        // row (revoked_at in the future) is already retired, not the target.
        let old_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM agent_tokens WHERE name = ?1 AND revoked_at IS NULL",
                params![name],
                |r| r.get(0),
            )
            .ok();
        let Some(old_id) = old_id else {
            anyhow::bail!("no active token named {name} to rotate; use add");
        };
        tx.execute(
            "UPDATE agent_tokens SET revoked_at = ?2 WHERE id = ?1",
            params![old_id, now + grace_secs],
        )?;
        let id = tx
            .execute(
                "INSERT INTO agent_tokens (name, prefix, hash, budget_per_min, note, created_at, expires_at, entities)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![name, prefix, hash, budget_per_min, note, now, expires_at, entities],
            )
            .map(|_| tx.last_insert_rowid())?;
        tx.commit()?;
        // AGENT_TOKEN_COLS uses ?1 for the 24 h window; the WHERE clause
        // therefore has to be ?2.
        let mut st = c.prepare(&format!("{AGENT_TOKEN_COLS} WHERE id = ?2"))?;
        let old = st
            .query_row(params![now, old_id], |r| agent_token_from_row(r, now))
            .map_err(anyhow::Error::from)?;
        Ok((id, old))
    }

    /// The active, unexpired token with this hash, if any: valid while
    /// revoked_at is NULL or still in the future (rotate grace) and the
    /// expiry (if any) is in the future.
    #[allow(dead_code)] // the MCP auth path uses it
    pub fn agent_token_lookup(
        &self,
        hash: &str,
        now: i64,
    ) -> anyhow::Result<Option<AgentTokenRow>> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut st = c.prepare(&format!(
            "{AGENT_TOKEN_COLS} WHERE hash = ?1
             AND (revoked_at IS NULL OR revoked_at > ?2)
             AND (expires_at IS NULL OR expires_at > ?2)"
        ))?;
        let mut rows = st.query_map(params![hash, now], |r| agent_token_from_row(r, now))?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    /// Record a use, at most once a minute (last_used_at NULL or older than
    /// 60 s; AGENTIF §4.2).
    #[allow(dead_code)] // uses it
    pub fn agent_token_touch(&self, id: i64, now: i64) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        c.execute(
            "UPDATE agent_tokens SET last_used_at = ?2
             WHERE id = ?1 AND (last_used_at IS NULL OR last_used_at <= ?2 - 60)",
            params![id, now],
        )?;
        Ok(())
    }

    /// One audit row (AGENTIF §5.3). `args` is truncated to 2048 bytes on a
    /// char boundary before storage.
    #[allow(dead_code)] // uses it
    pub fn agent_call_insert(
        &self,
        at: i64,
        token_id: i64,
        tool: &str,
        args: &str,
        queries: i64,
        ms: i64,
        status: &str,
    ) -> anyhow::Result<()> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let args = truncate_args(args);
        c.execute(
            "INSERT INTO agent_calls (at, token_id, tool, args, queries, ms, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![at, token_id, tool, args, queries, ms, status],
        )?;
        Ok(())
    }

    /// Prune audit rows older than `before` (30-day retention, AGENTIF §5.3).
    #[allow(dead_code)] // uses it
    pub fn prune_agent_calls(&self, before: i64) -> anyhow::Result<usize> {
        let c = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        Ok(c.execute("DELETE FROM agent_calls WHERE at < ?1", params![before])?)
    }
}

/// Shared SELECT for the token functions: the ten stored columns (the hash
/// is deliberately absent) plus the 24 h call count. Callers append their
/// own WHERE / ORDER BY.
const AGENT_TOKEN_COLS: &str = "SELECT id, name, prefix, scope, budget_per_min, note, created_at, expires_at, last_used_at, revoked_at,
       (SELECT COUNT(*) FROM agent_calls ac WHERE ac.token_id = agent_tokens.id AND ac.at >= ?1 - 86400), entities
       FROM agent_tokens";

#[allow(dead_code)] // uses it
fn agent_token_from_row(r: &rusqlite::Row, now: i64) -> Result<AgentTokenRow> {
    let expires_at: Option<i64> = r.get(7)?;
    let revoked_at: Option<i64> = r.get(9)?;
    let status = if revoked_at > Some(now) {
        // rotate grace: revoked_at in the future — still valid
        "retiring".to_string()
    } else if revoked_at.is_some() {
        "revoked".to_string()
    } else if let Some(exp) = expires_at {
        if exp <= now {
            "expired".to_string()
        } else {
            "active".to_string()
        }
    } else {
        "active".to_string()
    };
    Ok(AgentTokenRow {
        id: r.get(0)?,
        name: r.get(1)?,
        prefix: r.get(2)?,
        scope: r.get(3)?,
        budget_per_min: r.get(4)?,
        note: r.get(5)?,
        created_at: r.get(6)?,
        expires_at,
        last_used_at: r.get(8)?,
        revoked_at,
        status,
        calls_24h: r.get(10)?,
        entities: r.get(11)?,
    })
}

/// Truncate to at most 2048 bytes, backing off to a char boundary.
#[allow(dead_code)] // uses it
fn truncate_args(s: &str) -> &str {
    if s.len() <= 2048 {
        return s;
    }
    let mut end = 2048;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Entity {
    pub name: String,
    pub kind: String,
    pub host: Option<String>,
    pub desc: String,
    pub first_seen: i64,
    pub last_seen: i64,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct AlertState {
    pub rule_id: String,
    pub entity: String,
    pub state: String,
    pub since: i64,
    pub for_secs: i64,
    pub pending_since: Option<i64>,
    pub last_notified: Option<i64>,
    pub summary: String,
    pub description: String,
    pub value: Option<f64>,
}

/// a metric pinned from the UI.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Pin {
    pub id: i64,
    pub kind: String,
    /// "" = every entity of `kind`.
    pub entity: String,
    pub source: String,
    pub title: String,
    pub unit: String,
    pub expr: String,
    pub position: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AlertEvent {
    pub at: i64,
    pub rule_id: String,
    pub entity: String,
    pub state: String,
    pub summary: String,
    pub description: String,
    pub value: Option<f64>,
}

/// a token row as the CLI/UI should see it. Never carries the hash.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentTokenRow {
    pub id: i64,
    pub name: String,
    /// First 8 hex chars after `cwa_`, for listing and matching.
    pub prefix: String,
    pub scope: String,
    pub budget_per_min: i64,
    pub note: String,
    pub created_at: i64,
    /// NULL = never expires.
    pub expires_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
    /// "active" | "expired" | "revoked" | "retiring", computed from `now`
    /// ("retiring" = rotate grace: revoked_at still in the future).
    pub status: String,
    pub calls_24h: i64,
    /// The entities it may read, space-separated; "*" = every one, "" = every host's status row only.
    pub entities: String,
}

impl AgentTokenRow {
    pub fn reads(&self, entity: &str) -> bool {
        self.entities
            .split_whitespace()
            .any(|e| e == "*" || e == entity)
    }

    pub fn reads_all(&self) -> bool {
        self.entities.split_whitespace().any(|e| e == "*")
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Silence {
    pub id: i64,
    pub rule_id: String,
    pub entity: String,
    pub comment: String,
    pub starts: i64,
    pub ends: i64,
}
