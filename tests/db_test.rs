// Integration tests for the SQLite store: entity upsert/list, alert-state
// optimistic concurrency, silences, and single-use ack tokens.
#[path = "mods/agents.rs"]
mod agents;
#[path = "mods/config.rs"]
mod config; // agents.rs references crate::config::Config
#[path = "mods/db.rs"]
mod db;
#[path = "common/tmp.rs"]
mod tmp;

use db::Db;

// the TmpDir outlives the Db so the db file (and its -wal/-shm
// siblings) are removed with the directory when the test ends.
fn tmp_db(tag: &str) -> (tmp::TmpDir, Db) {
    let dir = tmp::TmpDir::new(&format!("db-{}", tag));
    let p = dir.join("curlew.db");
    let db = Db::open(&p).unwrap();
    (dir, db)
}

#[test]
fn entity_upsert_new_and_touch() {
    let (_dir, db) = tmp_db("upsert");
    assert!(db
        .upsert_entity("web", "service", Some("web1"), "web frontend", 1000)
        .unwrap());
    assert!(!db.upsert_entity("web", "service", None, "", 1100).unwrap());
    assert!(db.upsert_entity("web1", "host", None, "", 1000).unwrap());

    let list = db.list_entities().unwrap();
    assert_eq!(list.len(), 2);
    // ordered by kind then name: host first
    assert_eq!(list[0].name, "web1");
    assert_eq!(list[0].kind, "host");
    let web = &list[1];
    assert_eq!(web.kind, "service");
    assert_eq!(web.host.as_deref(), Some("web1")); // kept from first upsert
    assert_eq!(web.desc, "web frontend"); // empty desc does not clobber
    assert_eq!(web.first_seen, 1000);
    assert_eq!(web.last_seen, 1100); // touched by second upsert
}

#[test]
fn entity_status_and_stale_recovery() {
    let (_dir, db) = tmp_db("status");
    db.upsert_entity("web", "service", None, "", 1000).unwrap();
    db.set_entity_status("web", "stale").unwrap();
    assert_eq!(db.list_entities().unwrap()[0].status, "stale");
    // a fresh observation wakes a stale entity back to ok
    db.upsert_entity("web", "service", None, "", 2000).unwrap();
    assert_eq!(db.list_entities().unwrap()[0].status, "ok");
}

#[test]
fn alert_state_transitions_and_optimistic_concurrency() {
    let (_dir, db) = tmp_db("concurrency");
    let (rule, ent) = ("host.temp.high", "web1");

    // A stale pass started from state "firing" and now wants to refresh the
    // value, but a UI ack flipped the row to "acked" in the meantime.
    db.set_alert_state(
        rule,
        ent,
        "firing",
        500,
        120,
        None,
        None,
        "hot",
        "d",
        Some(71.0),
    )
    .unwrap();
    db.set_alert_state(
        rule,
        ent,
        "acked",
        500,
        120,
        None,
        Some(505),
        "hot",
        "d",
        Some(71.0),
    )
    .unwrap();
    // the in-flight pass must NOT clobber the ack
    assert!(!db
        .refresh_alert_value(rule, ent, "firing", Some(73.0), None)
        .unwrap());
    // a pass that started from the right state may refresh
    assert!(db
        .refresh_alert_value(rule, ent, "acked", Some(73.0), None)
        .unwrap());
    let row = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == rule)
        .unwrap();
    assert_eq!(row.state, "acked");
    assert_eq!(row.value, Some(73.0));

    // same gating for notification stamps
    assert!(!db.touch_last_notified(rule, ent, "firing", 600).unwrap());
    assert!(db.touch_last_notified(rule, ent, "acked", 600).unwrap());
    let row = db
        .load_alert_states()
        .unwrap()
        .into_iter()
        .find(|s| s.rule_id == rule)
        .unwrap();
    assert_eq!(row.last_notified, Some(600));
}

#[test]
fn load_alert_states_only_active() {
    let (_dir, db) = tmp_db("active");
    db.set_alert_state("r1", "a", "pending", 1, 0, None, None, "", "", None)
        .unwrap();
    db.set_alert_state("r2", "b", "firing", 1, 0, None, None, "", "", None)
        .unwrap();
    db.set_alert_state("r3", "c", "acked", 1, 0, None, None, "", "", None)
        .unwrap();
    db.set_alert_state("r4", "d", "resolved", 1, 0, None, None, "", "", None)
        .unwrap();
    db.set_alert_state("r5", "e", "absent", 1, 0, None, None, "", "", None)
        .unwrap();
    let active = db.load_alert_states().unwrap();
    let ids: Vec<&str> = active.iter().map(|s| s.rule_id.as_str()).collect();
    assert_eq!(ids, vec!["r1", "r2", "r3"]);
}

#[test]
fn alert_events_order_and_prune() {
    let (_dir, db) = tmp_db("events");
    db.insert_alert_event(100, "r", "e", "firing", "s", "d", Some(1.0), None)
        .unwrap();
    db.insert_alert_event(200, "r", "e", "resolved", "s", "d", Some(0.0), None)
        .unwrap();
    db.insert_alert_event(200, "r2", "e", "firing", "s", "d", None, Some("tok"))
        .unwrap();
    let events = db.recent_events(10).unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].at, 200);
    assert_eq!(events[0].rule_id, "r2"); // tie at 200 broken by id desc
    assert!(db.prune_events(150).unwrap() == 1);
    assert_eq!(db.recent_events(10).unwrap().len(), 2);
}

#[test]
fn silences_lifecycle() {
    let (_dir, db) = tmp_db("silence");
    let now = 1_000_000;
    let id_all = db.add_silence("", "", "all", now, now + 3600, now).unwrap();
    let id_rule = db
        .add_silence("r1", "e1", "rule only", now - 7200, now + 3600, now)
        .unwrap();
    let id_past = db
        .add_silence("r1", "e1", "expired", now - 9000, now - 5000, now)
        .unwrap();
    let id_future = db
        .add_silence("r2", "e2", "not yet", now + 500, now + 900, now)
        .unwrap();

    let active = db.active_silences(now).unwrap();
    let ids: Vec<i64> = active.iter().map(|s| s.id).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&id_all));
    assert!(ids.contains(&id_rule));
    assert!(!ids.contains(&id_past));
    assert!(!ids.contains(&id_future));

    // all_silences includes recently ended ones (7-day lookback)
    let all = db.all_silences(now, 20).unwrap();
    let all_ids: Vec<i64> = all.iter().map(|s| s.id).collect();
    assert!(all_ids.contains(&id_past));
    assert_eq!(all.len(), 4);

    assert!(db.remove_silence(id_all).unwrap());
    assert!(!db.remove_silence(id_all).unwrap()); // already gone
    assert_eq!(db.active_silences(now).unwrap().len(), 1);
    let _ = id_future;
}

#[test]
fn ack_token_single_use_and_expiry() {
    let (_dir, db) = tmp_db("token");
    let now = 1_000_000;
    db.insert_ack_token("h1", "rule1", "web1", now, 300)
        .unwrap();

    // unknown token
    assert_eq!(db.use_ack_token("nope", now + 1).unwrap(), None);

    // first consume succeeds and returns the target (single rule as a list)
    assert_eq!(
        db.use_ack_token("h1", now + 1).unwrap(),
        Some((vec!["rule1".to_string()], "web1".to_string()))
    );
    // second consume of the same token fails (single-use)
    assert_eq!(db.use_ack_token("h1", now + 2).unwrap(), None);

    // expired token is not consumable
    db.insert_ack_token("h2", "rule2", "web", now - 1000, 300)
        .unwrap();
    assert_eq!(db.use_ack_token("h2", now).unwrap(), None);
}

// a database created before the rule_ids column migrates on open,
// and a single-rule token still round-trips as a one-element list.
#[test]
fn old_ack_tokens_table_migrates_and_single_token_roundtrips() {
    // a file with the older schema (ack_tokens without rule_ids)
    let dir = tmp::TmpDir::new("db-migrate");
    let p = dir.join("curlew.db");
    {
        let conn = rusqlite::Connection::open(&p).unwrap();
        conn.execute_batch(
            "CREATE TABLE ack_tokens (
                 token_hash  TEXT PRIMARY KEY,
                 rule_id     TEXT NOT NULL,
                 entity      TEXT NOT NULL,
                 created_at  INTEGER NOT NULL,
                 expires_at  INTEGER NOT NULL,
                 used_at     INTEGER
             );",
        )
        .unwrap();
    }
    let db = Db::open(&p).unwrap();
    let now = 2_000_000;
    db.insert_ack_token("gh1", "rule9", "web1", now, 300)
        .unwrap();
    assert_eq!(
        db.use_ack_token("gh1", now + 1).unwrap(),
        Some((vec!["rule9".to_string()], "web1".to_string()))
    );
    // single-use still holds after the migration
    assert_eq!(db.use_ack_token("gh1", now + 2).unwrap(), None);
}

// A pin made from a suggestion follows the suggestion when it changes (31 Oct: disk free -> used).
#[test]
fn refresh_pins_brings_a_suggestion_pin_up_to_date_once() {
    let dir = tmp::TmpDir::new("pinsrefresh");
    let db = db::Db::open(&dir.join("p.db")).unwrap();
    let old = db
        .add_pin("host", "", "fs.free", "disk free", "%", "old", 1)
        .unwrap();
    let other = db.add_pin("host", "", "load1", "load", "", "x", 2).unwrap();
    assert_eq!(
        db.refresh_pins("fs.free", "disk used", "%", "new").unwrap(),
        1
    );
    assert_eq!(
        db.refresh_pins("fs.free", "disk used", "%", "new").unwrap(),
        0,
        "already current"
    );
    let pins = db.pins().unwrap();
    let get = |id| pins.iter().find(|p| p.id == id).unwrap();
    assert_eq!(
        (get(old).title.as_str(), get(old).expr.as_str()),
        ("disk used", "new")
    );
    assert_eq!(
        get(other).expr,
        "x",
        "another suggestion's pin is untouched"
    );
}

// pins keep their order, remove is soft (Undo restores), move
// swaps within a kind; hides are per kind or per entity.
#[test]
fn pins_order_remove_restore_move_and_hide() {
    let dir = tmp::TmpDir::new("pins");
    let p = dir.join("pins.db");
    let db = db::Db::open(&p).unwrap();
    let a = db.add_pin("host", "", "load1", "load", "", "x", 1).unwrap();
    let b = db
        .add_pin("host", "web1", "net.rx", "network in", "MB/s", "y", 2)
        .unwrap();
    let ids = |db: &db::Db| db.pins().unwrap().iter().map(|p| p.id).collect::<Vec<_>>();
    assert_eq!(ids(&db), vec![a, b]);
    assert!(db.move_pin(b, true).unwrap());
    assert_eq!(ids(&db), vec![b, a]);
    assert!(!db.move_pin(b, true).unwrap(), "already first");
    assert!(db.set_pin_deleted(a, true, 3).unwrap());
    assert_eq!(ids(&db), vec![b]);
    assert!(db.set_pin_deleted(a, false, 4).unwrap(), "Undo restores");
    assert_eq!(ids(&db).len(), 2);
    db.set_hidden("host.disk", "web1", true).unwrap();
    db.set_hidden("host.disk", "", true).unwrap();
    assert_eq!(db.hidden_panels().unwrap().len(), 2);
    db.set_hidden("host.disk", "web1", false).unwrap();
    assert_eq!(
        db.hidden_panels().unwrap(),
        vec![("host.disk".to_string(), "".to_string())]
    );
}

// versioned migrations tracked in PRAGMA user_version.

const LATEST: i64 = 9; // last step in db::MIGRATIONS

fn schema_version(p: &std::path::Path) -> i64 {
    let conn = rusqlite::Connection::open(p).unwrap();
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

fn fresh_db_path(tag: &str) -> (tmp::TmpDir, std::path::PathBuf) {
    let dir = tmp::TmpDir::new(&format!("db-{tag}"));
    let p = dir.join("curlew.db");
    (dir, p)
}

#[test]
fn fresh_database_lands_on_latest_schema_version() {
    let (_dir, p) = fresh_db_path("migrate-fresh");
    let _db = Db::open(&p).unwrap();
    assert_eq!(schema_version(&p), LATEST);
}

// `curlew schema-version` prints db::schema_step(); pin that it is
// the version `migrate` leaves in PRAGMA user_version.
#[test]
fn schema_step_is_what_migrate_leaves() {
    let (_dir, p) = fresh_db_path("schema-step");
    let _db = Db::open(&p).unwrap();
    assert_eq!(db::schema_step(), schema_version(&p));
    assert_eq!(db::schema_step(), LATEST);
}

#[test]
fn legacy_database_at_version_0_with_old_columns_migrates() {
    // A file in the older shape: the base tables, ack_tokens without
    // rule_ids, user_version still 0 (as every field database sits).
    let (_dir, p) = fresh_db_path("migrate-legacy");
    {
        let conn = rusqlite::Connection::open(&p).unwrap();
        conn.execute_batch(
            "CREATE TABLE ack_tokens (
                 token_hash  TEXT PRIMARY KEY,
                 rule_id     TEXT NOT NULL,
                 entity      TEXT NOT NULL,
                 created_at  INTEGER NOT NULL,
                 expires_at  INTEGER NOT NULL,
                 used_at     INTEGER
             );",
        )
        .unwrap();
    }
    assert_eq!(schema_version(&p), 0);
    let _db = Db::open(&p).unwrap();
    assert_eq!(schema_version(&p), LATEST);
    let conn = rusqlite::Connection::open(&p).unwrap();
    let has_rule_ids: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('ack_tokens') WHERE name = 'rule_ids'")
        .unwrap()
        .exists([])
        .unwrap();
    assert!(has_rule_ids, "rule_ids column migrated in");
}

#[test]
fn reopening_is_a_no_op() {
    let (_dir, p) = fresh_db_path("migrate-reopen");
    {
        let db = Db::open(&p).unwrap();
        assert_eq!(schema_version(&p), LATEST);
        drop(db);
    }
    let _db = Db::open(&p).unwrap(); // no error, still latest
    assert_eq!(schema_version(&p), LATEST);
}

#[test]
fn legacy_database_at_version_3_gains_agent_tables() {
    // a pre-step-4 file (v3, agent tables dropped) re-runs only step 4.
    let (_dir, p) = fresh_db_path("migrate-v3");
    {
        let _db = Db::open(&p).unwrap(); // fresh lands on 4
    }
    let conn = rusqlite::Connection::open(&p).unwrap();
    conn.execute_batch("DROP TABLE agent_calls; DROP TABLE agent_tokens; PRAGMA user_version = 3;")
        .unwrap();
    drop(conn);
    assert_eq!(schema_version(&p), 3);

    let _db = Db::open(&p).unwrap();
    assert_eq!(schema_version(&p), LATEST);
    let conn = rusqlite::Connection::open(&p).unwrap();
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('agent_tokens','agent_calls')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 2, "both step-4 tables recreated");
    let idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'agent_tokens_active_name'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idx, 1, "partial unique index recreated");
}

#[test]
fn legacy_database_at_version_4_gains_host_state() {
    // a pre-step-5 file (v4, host_state dropped) re-runs only step 5;
    // the host state then roundtrips, including clearing the optional fields.
    let (_dir, p) = fresh_db_path("migrate-v4");
    {
        let _db = Db::open(&p).unwrap(); // fresh lands on 5
    }
    let conn = rusqlite::Connection::open(&p).unwrap();
    conn.execute_batch("DROP TABLE host_state; PRAGMA user_version = 4;")
        .unwrap();
    drop(conn);
    assert_eq!(schema_version(&p), 4);

    let db = Db::open(&p).unwrap();
    assert_eq!(schema_version(&p), LATEST);
    assert_eq!(db.get_host_state("web1").unwrap(), None);
    db.set_host_state(
        "web1",
        Some(1_700_000_000),
        Some("6.8.0-31"),
        false,
        1_700_000_001,
    )
    .unwrap();
    let (b, k, r, u) = db.get_host_state("web1").unwrap().unwrap();
    assert_eq!(
        (b, k, r, u),
        (
            Some(1_700_000_000),
            Some("6.8.0-31".into()),
            false,
            1_700_000_001
        )
    );
    db.set_host_state("web1", None, None, true, 1_700_000_002)
        .unwrap();
    let (b, k, r, u) = db.get_host_state("web1").unwrap().unwrap();
    assert_eq!((b, k, r, u), (None, None, true, 1_700_000_002));
}

#[test]
fn newer_database_refuses_to_open() {
    let (_dir, p) = fresh_db_path("migrate-newer");
    {
        let conn = rusqlite::Connection::open(&p).unwrap();
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    let msg = match Db::open(&p) {
        Ok(_) => panic!("open should refuse a newer database"),
        Err(e) => e.to_string(),
    };
    assert!(
        msg.contains("99"),
        "error should name the foreign version: {msg}"
    );
    assert!(
        msg.contains("upgrade curlew"),
        "error should say what to do: {msg}"
    );
}

// agent tokens (D15, AGENTIF §4.1–4.2). No test may observe the hash
// except via db.agent_token_lookup, which takes it as a filter.

#[test]
fn agent_token_mint_format_and_expiry_parse() {
    let (token, prefix, hash) = agents::new_token();
    assert!(token.starts_with("cwa_"));
    let hex_part = &token[4..];
    assert_eq!(hex_part.len(), 64);
    assert!(
        hex_part
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f')),
        "lowercase hex only: {hex_part}"
    );
    assert_eq!(prefix, &token[4..12]);
    assert_eq!(agents::hash(&token), hash);

    assert_eq!(agents::parse_duration_or_never("never").unwrap(), None);
    assert_eq!(
        agents::parse_duration_or_never("90d").unwrap(),
        Some(7776000)
    );
    assert_eq!(agents::parse_duration_or_never("12h").unwrap(), Some(43200));
    assert_eq!(agents::parse_duration_or_never("30m").unwrap(), Some(1800));
    assert!(agents::parse_duration_or_never("junk").is_err());
}

#[test]
fn agent_token_add_and_list() {
    let (_dir, db) = tmp_db("agent-list");
    let (_, prefix, hash) = agents::new_token();
    let id = db
        .agent_token_add("shop", &prefix, &hash, 60, "note", 1000, None, "*")
        .unwrap();

    let rows = db.agent_token_list(1000).unwrap();
    assert_eq!(rows.len(), 1);
    let t = &rows[0];
    assert_eq!(t.id, id);
    assert_eq!(t.name, "shop");
    assert_eq!(t.prefix, prefix);
    assert_eq!(t.scope, "read");
    assert_eq!(t.budget_per_min, 60);
    assert_eq!(t.note, "note");
    assert_eq!(t.created_at, 1000);
    assert_eq!(t.expires_at, None);
    assert_eq!(t.last_used_at, None);
    assert_eq!(t.revoked_at, None);
    assert_eq!(t.status, "active");
    assert_eq!(t.calls_24h, 0);

    let found = db
        .agent_token_lookup(&hash, 1000)
        .unwrap()
        .expect("active token found");
    assert_eq!(found.id, id);
}

#[test]
fn agent_token_duplicate_active_name_fails() {
    let (_dir, db) = tmp_db("agent-dup");
    let (_, p1, h1) = agents::new_token();
    let (_, p2, h2) = agents::new_token();
    db.agent_token_add("shop", &p1, &h1, 60, "", 1000, None, "*")
        .unwrap();
    let msg = db
        .agent_token_add("shop", &p2, &h2, 60, "", 1000, None, "*")
        .unwrap_err()
        .to_string();
    assert!(msg.contains("shop"), "error should name it: {msg}");
    assert!(
        msg.contains("already active"),
        "error should say why: {msg}"
    );
}

#[test]
fn agent_token_revoke_by_name_frees_the_name() {
    let (_dir, db) = tmp_db("agent-revoke-name");
    let (_, p1, h1) = agents::new_token();
    let (_, p2, h2) = agents::new_token();
    let id = db
        .agent_token_add("shop", &p1, &h1, 60, "", 1000, None, "*")
        .unwrap();

    let revoked = db.agent_token_revoke("shop", 2000).unwrap();
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].id, id);
    assert_eq!(revoked[0].status, "revoked");
    assert_eq!(revoked[0].revoked_at, Some(2000));

    assert!(db.agent_token_lookup(&h1, 2000).unwrap().is_none());
    assert_eq!(db.agent_token_list(2000).unwrap()[0].status, "revoked");

    // the same name is free for a new token
    let id2 = db
        .agent_token_add("shop", &p2, &h2, 60, "", 2001, None, "*")
        .unwrap();
    assert_ne!(id2, id);
    assert_eq!(db.agent_token_list(2001).unwrap()[0].status, "active");
}

#[test]
fn agent_token_revoke_by_prefix_and_no_match() {
    let (_dir, db) = tmp_db("agent-revoke-prefix");
    let (_, p1, h1) = agents::new_token();
    let (_, p2, _h2) = agents::new_token();
    let id = db
        .agent_token_add("shop", &p1, &h1, 60, "", 1000, None, "*")
        .unwrap();
    db.agent_token_add("build1", &p2, "another-hash", 60, "", 1001, None, "*")
        .unwrap();

    // a non-matching string revokes nothing
    assert!(db.agent_token_revoke("zzzzzzzz", 1500).unwrap().is_empty());

    let revoked = db.agent_token_revoke(&p1, 2000).unwrap();
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].id, id);
    assert_eq!(revoked[0].name, "shop");
    assert!(db.agent_token_lookup(&h1, 2000).unwrap().is_none());
    // the other token is untouched
    let rows = db.agent_token_list(2000).unwrap();
    assert!(rows
        .iter()
        .any(|t| t.name == "build1" && t.status == "active"));
}

#[test]
fn agent_token_expiry_lookup_and_status() {
    let (_dir, db) = tmp_db("agent-expiry");
    let (_, p, h) = agents::new_token();
    let id = db
        .agent_token_add("shop", &p, &h, 60, "", 1000, Some(5000), "*")
        .unwrap();

    assert!(
        db.agent_token_lookup(&h, 4000).unwrap().is_some(),
        "before expiry"
    );
    assert_eq!(db.agent_token_list(4000).unwrap()[0].status, "active");

    assert!(
        db.agent_token_lookup(&h, 6000).unwrap().is_none(),
        "at/after expiry"
    );
    assert_eq!(db.agent_token_list(6000).unwrap()[0].status, "expired");

    // A live token that has an expiry date still blocks its name…
    let (_, p2, h2) = agents::new_token();
    let msg = db
        .agent_token_add("shop", &p2, &h2, 60, "", 4500, None, "*")
        .unwrap_err()
        .to_string();
    assert!(msg.contains("already active"), "clear error: {msg}");
    // …but once expired, add retires it (revoked_at = now) and reuses the name.
    let id2 = db
        .agent_token_add("shop", &p2, &h2, 60, "", 6003, None, "*")
        .unwrap();
    let rows = db.agent_token_list(6004).unwrap();
    let old = rows.iter().find(|r| r.id == id).unwrap();
    assert_eq!(
        old.status, "revoked",
        "the expired token is retired, not deleted"
    );
    assert_eq!(rows.iter().find(|r| r.id == id2).unwrap().status, "active");
    assert_ne!(id2, id);
}

#[test]
fn agent_token_touch_throttled_to_once_a_minute() {
    let (_dir, db) = tmp_db("agent-touch");
    let (_, p, h) = agents::new_token();
    let id = db
        .agent_token_add("shop", &p, &h, 60, "", 1000, None, "*")
        .unwrap();

    db.agent_token_touch(id, 1000).unwrap();
    assert_eq!(
        db.agent_token_list(1000).unwrap()[0].last_used_at,
        Some(1000)
    );
    db.agent_token_touch(id, 1030).unwrap(); // within 60 s: no-op
    assert_eq!(
        db.agent_token_list(1030).unwrap()[0].last_used_at,
        Some(1000)
    );
    db.agent_token_touch(id, 1061).unwrap();
    assert_eq!(
        db.agent_token_list(1061).unwrap()[0].last_used_at,
        Some(1061)
    );
}

#[test]
fn agent_call_args_truncated_at_2048_bytes_on_char_boundary() {
    let (dir, db) = tmp_db("agent-calls");
    let (_, p, h) = agents::new_token();
    let id = db
        .agent_token_add("shop", &p, &h, 60, "", 1000, None, "*")
        .unwrap();

    let ascii = "a".repeat(3000);
    db.agent_call_insert(1001, id, "fleet_status", &ascii, 4, 12, "ok")
        .unwrap();
    // 1100 × “€” = 3300 bytes; 2048 is not a char boundary (2046 is)
    let euro = "€".repeat(1100);
    db.agent_call_insert(1002, id, "logs", &euro, 4, 12, "ok")
        .unwrap();

    let conn = rusqlite::Connection::open(dir.join("curlew.db")).unwrap();
    let len_ascii: i64 = conn
        .query_row(
            "SELECT length(args) FROM agent_calls WHERE at = 1001",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(len_ascii, 2048);
    let args_euro: String = conn
        .query_row("SELECT args FROM agent_calls WHERE at = 1002", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(args_euro.len(), 2046, "backed off to a char boundary");

    // calls_24h counts the audit rows within 24 h
    assert_eq!(db.agent_token_list(2000).unwrap()[0].calls_24h, 2);
}

#[test]
fn prune_agent_calls_and_count_window() {
    let (_dir, db) = tmp_db("agent-prune");
    let (_, p, h) = agents::new_token();
    let id = db
        .agent_token_add("shop", &p, &h, 60, "", 1000, None, "*")
        .unwrap();
    db.agent_call_insert(100, id, "t", "a", 1, 1, "ok").unwrap();
    db.agent_call_insert(200, id, "t", "b", 1, 1, "ok").unwrap();
    assert_eq!(db.prune_agent_calls(150).unwrap(), 1);
    // now = 5000: the 24 h window (>= -81400) still covers at = 200
    assert_eq!(
        db.agent_token_list(5000).unwrap()[0].calls_24h,
        1,
        "only the 24 h row"
    );
}

#[test]
fn legacy_database_at_version_5_gains_report_tables() {
    // step 6 adds report_runs and report_state; a run is recorded
    // once per id and never updated.
    let (_dir, p) = fresh_db_path("migrate-v5");
    {
        let _db = Db::open(&p).unwrap();
    }
    let conn = rusqlite::Connection::open(&p).unwrap();
    conn.execute_batch("DROP TABLE report_runs; DROP TABLE report_state; PRAGMA user_version = 5;")
        .unwrap();
    drop(conn);
    let db = Db::open(&p).unwrap();
    assert_eq!(schema_version(&p), LATEST);
    assert!(db
        .insert_report_run(
            "mi",
            "a-1",
            "2026-09-29",
            true,
            100,
            Some(90),
            Some("partial"),
            "{}"
        )
        .unwrap());
    assert!(
        !db.insert_report_run("mi", "a-1", "2026-09-29", true, 200, None, Some("ok"), "{}")
            .unwrap(),
        "same id: not re-recorded"
    );
    assert!(db
        .insert_report_run("mi", "a-2", "2026-09-30", false, 300, None, None, "{}")
        .unwrap());
    let runs = db.report_runs_since("mi", 0, 10).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].0, "a-2", "newest first");
    assert_eq!(
        runs[1].4.as_deref(),
        Some("partial"),
        "the first sighting is kept"
    );
    assert_eq!(db.get_report_state("mi").unwrap(), None);
    db.set_report_state(
        "mi",
        50,
        "status/1",
        Some("0.30.0 abc"),
        true,
        Some("{\"v\":\"mi/1\"}"),
        60,
    )
    .unwrap();
    db.set_report_state("mi", 55, "status/1", Some("0.31.0 def"), false, None, 65)
        .unwrap();
    let st = db.get_report_state("mi").unwrap().unwrap();
    assert_eq!(
        st,
        (
            55,
            "status/1".into(),
            Some("0.31.0 def".into()),
            false,
            None,
            65
        )
    );
}

/// resolves are read by time window, so 600
/// transitions from one flapping host do not hide another host's resolve.
#[test]
fn resolved_events_since_is_a_window_not_a_row_count() {
    let (_dir, db) = tmp_db("resolved-window");
    let now = 1_800_000_000;
    db.insert_alert_event(
        now - 20 * 3600,
        "disk",
        "quiet",
        "resolved",
        "s",
        "d",
        None,
        None,
    )
    .unwrap();
    for i in 0..300 {
        let t = now - 10 * 3600 + i * 60;
        db.insert_alert_event(t, "cpu", "flappy", "firing", "s", "d", None, None)
            .unwrap();
        db.insert_alert_event(t + 30, "cpu", "flappy", "resolved", "s", "d", None, None)
            .unwrap();
    }
    // Outside the window and not resolved: excluded.
    db.insert_alert_event(
        now - 30 * 3600,
        "disk",
        "quiet",
        "resolved",
        "s",
        "d",
        None,
        None,
    )
    .unwrap();
    let r = db.resolved_events_between(now - 86_400, now).unwrap();
    assert_eq!(r.len(), 301);
    assert!(r.iter().all(|e| e.state == "resolved"));
    assert_eq!(r.iter().filter(|e| e.entity == "quiet").count(), 1);
}

#[test]
fn service_events_insert_once_between_bounds_and_prune() {
    let (_dir, db) = tmp_db("svc-events");
    assert!(db.insert_service_event("mi", "run", 100, "ok", "").unwrap());
    assert!(
        !db.insert_service_event("mi", "run", 100, "ok", "").unwrap(),
        "dedup on (entity, class, at)"
    );
    assert!(db.insert_service_event("mi", "run", 200, "ok", "").unwrap());
    assert!(db
        .insert_service_event("mi", "deploy", 200, "", "v2")
        .unwrap());
    assert!(db.service_event_exists("mi", "run", 200).unwrap());
    assert!(!db.service_event_exists("mi", "run", 300).unwrap());

    let evs = db.service_events_between(100, 200).unwrap();
    assert_eq!(
        evs.iter().map(|e| e.2).collect::<Vec<_>>(),
        vec![100, 200, 200],
        "bounds inclusive, oldest first"
    );
    assert_eq!(db.service_events_between(101, 199).unwrap().len(), 0);
    assert_eq!(db.service_events_since(150).unwrap().len(), 2);

    assert_eq!(db.prune_service_events(200).unwrap(), 1);
    assert_eq!(db.service_events_since(0).unwrap().len(), 2);
}

#[test]
fn counters_sum_per_labels_and_prune_by_prefix_and_day() {
    let (_dir, db) = tmp_db("counters");
    let day = "curlew_pushover_day_messages";
    db.incr(day, "day=\"2026-08-31\"", 2).unwrap();
    db.incr(day, "day=\"2026-08-31\"", 3).unwrap();
    db.incr(day, "day=\"2026-09-01\"", 1).unwrap();
    db.incr("curlew_passes_total", "outcome=\"ok\"", 7).unwrap();

    assert_eq!(db.counter(day, "day=\"2026-08-31\"").unwrap(), 5);
    assert_eq!(db.counter("nope", "").unwrap(), 0);
    assert_eq!(db.counters().unwrap().len(), 3);

    // Only the prefix, and only rows sorting before the cutoff.
    assert_eq!(db.prune_counters(day, "day=\"2026-09-01\"").unwrap(), 1);
    assert_eq!(db.counters().unwrap().len(), 2);
    assert_eq!(
        db.counter("curlew_passes_total", "outcome=\"ok\"").unwrap(),
        7
    );
}

#[test]
fn outbox_due_fail_deliver_and_prune() {
    let (_dir, db) = tmp_db("outbox");
    let now = 1_000_000;
    let a = db
        .queue_push(now, "r1", "e1", "firing", "s", "m", "page", None, 0)
        .unwrap();
    let b = db
        .queue_push(
            now,
            "r2",
            "e2",
            "firing",
            "s",
            "m",
            "warn",
            Some("/x"),
            now + 600,
        )
        .unwrap();
    let c = db
        .queue_push(now, "r3", "e3", "firing", "s", "m", "warn", None, 0)
        .unwrap();

    assert_eq!(db.outbox_depth().unwrap(), 3);
    let due = db.due_pushes(now, 10).unwrap();
    assert_eq!(
        due.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![a, c],
        "b's not_before is in the future; limit 10 shows both due rows oldest first"
    );
    assert_eq!(due[0].severity, "page");
    assert_eq!(due[0].attempts, 0);
    assert_eq!(
        db.due_pushes(now, 1).unwrap().len(),
        1,
        "limit caps the batch"
    );

    assert_eq!(db.pending_pushes("r1", "e1", "firing").unwrap(), 1);
    // A failed attempt pushes the retry out; it is not due again until then.
    db.outbox_fail(a, 1, now + 30).unwrap();
    assert!(db
        .due_pushes(now + 10, 10)
        .unwrap()
        .iter()
        .all(|m| m.id != a));
    assert_eq!(db.due_pushes(now + 30, 10).unwrap()[0].attempts, 1);

    // Delivered: out of due lists and the backlog, but kept for audit.
    db.outbox_delivered(a, now + 31).unwrap();
    assert_eq!(db.pending_pushes("r1", "e1", "firing").unwrap(), 0);
    assert_eq!(db.outbox_depth().unwrap(), 2);

    // prune_outbox drops only delivered rows older than the cutoff.
    assert_eq!(db.prune_outbox(now + 40).unwrap(), 1);
    assert_eq!(
        db.due_pushes(now + 1_000, 10)
            .unwrap()
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![b, c],
        "the pruned row is gone; both live rows are due"
    );
}

#[test]
fn group_ack_token_ack_every_listed_rule_once() {
    let (_dir, db) = tmp_db("group-token");
    let now = 1_000_000;
    db.insert_group_ack_token("g1", "web1", &["r1".into(), "r2".into()], now, 300)
        .unwrap();
    assert_eq!(
        db.use_ack_token("g1", now + 1).unwrap(),
        Some((vec!["r1".to_string(), "r2".to_string()], "web1".to_string()))
    );
    assert_eq!(db.use_ack_token("g1", now + 2).unwrap(), None, "single-use");
}

// web1 -> mon1 carries the host's alerts, history, silences and pins,
// and its services' owner; nothing stays under the old name.
#[test]
fn rename_entity_moves_everything_and_refuses_clashes() {
    let (_dir, db) = tmp_db("rename");
    db.upsert_entity("web1", "host", None, "", 1000).unwrap();
    db.upsert_entity("web", "service", Some("web1"), "", 1000)
        .unwrap();
    db.set_alert_state(
        "host.temp.high",
        "web1",
        "acked",
        1000,
        120,
        None,
        None,
        "hot",
        "",
        Some(70.0),
    )
    .unwrap();
    db.insert_alert_event(
        1000,
        "host.temp.high",
        "web1",
        "firing",
        "hot",
        "",
        Some(70.0),
        None,
    )
    .unwrap();
    db.add_silence("", "web1", "move", 1000, 9_000_000_000, 1000)
        .unwrap();
    db.add_pin("host", "web1", "node_load1", "load", "", "node_load1", 1000)
        .unwrap();

    assert!(db.rename_entity("nope", "x").is_err());
    assert!(db.rename_entity("web1", "web").is_err());
    assert!(db.rename_entity("web1", "mon1").unwrap() >= 6);

    let ents = db.list_entities().unwrap();
    assert!(ents
        .iter()
        .all(|e| e.name != "web1" && e.host.as_deref() != Some("web1")));
    assert_eq!(db.get_entity("mon1").unwrap().unwrap().kind, "host");
    assert_eq!(
        db.get_entity("web").unwrap().unwrap().host.as_deref(),
        Some("mon1")
    );
    let st = db.load_alert_states().unwrap();
    assert!(st.iter().any(|s| s.entity == "mon1" && s.state == "acked"));
    assert!(st.iter().all(|s| s.entity != "web1"));
    assert_eq!(db.entity_events_since("mon1", 0).unwrap().len(), 1);
    assert!(db.entity_events_since("web1", 0).unwrap().is_empty());
    assert_eq!(db.active_silences(2000).unwrap()[0].entity, "mon1");
    assert_eq!(db.pins().unwrap()[0].entity, "mon1");
}

// a ghost host goes with everything keyed on it; a live entity or one with alert history stays.
#[test]
fn forget_entity_drops_a_stale_ghost_and_refuses_the_rest() {
    let (_dir, db) = tmp_db("forget");
    db.upsert_entity("web1", "host", None, "", 1000).unwrap();
    db.upsert_entity("web", "service", Some("web1"), "", 1000)
        .unwrap();
    db.touch_service_host("web", "web1", 1000).unwrap();
    db.add_pin("host", "web1", "node_load1", "load", "", "node_load1", 1000)
        .unwrap();
    db.upsert_entity("build1", "host", None, "", 1000).unwrap();
    db.insert_alert_event(
        1000,
        "host.temp.high",
        "build1",
        "firing",
        "hot",
        "",
        Some(70.0),
        None,
    )
    .unwrap();

    assert!(db.forget_entity("nope").is_err());
    assert!(db.forget_entity("web1").is_err(), "not stale yet");
    db.set_entity_status("web1", "stale").unwrap();
    db.set_entity_status("build1", "stale").unwrap();
    assert!(db.forget_entity("build1").is_err(), "has history");
    assert!(db.forget_entity("web1").unwrap() >= 4);

    let ents = db.list_entities().unwrap();
    assert!(!ents.iter().any(|e| e.name == "web1"));
    assert!(ents.iter().any(|e| e.name == "build1"));
    assert_eq!(ents.iter().find(|e| e.name == "web").unwrap().host, None);
    assert!(!db.pins().unwrap().iter().any(|p| p.entity == "web1"));
}

// step 9 gives every token from before it the whole fleet ("*"); a token added after reads what it's given.
#[test]
fn legacy_tokens_keep_the_fleet_and_new_ones_read_what_they_are_given() {
    let (_dir, p) = fresh_db_path("token-entities");
    drop(Db::open(&p).unwrap());
    let conn = rusqlite::Connection::open(&p).unwrap();
    conn.execute_batch(
        "ALTER TABLE agent_tokens DROP COLUMN entities; PRAGMA user_version = 8;
         INSERT INTO agent_tokens (name, prefix, hash, created_at) VALUES ('shop', 'abcd1234', 'h', 1000);",
    )
    .unwrap();
    drop(conn);
    let db = Db::open(&p).unwrap();
    assert_eq!(schema_version(&p), LATEST);
    db.agent_token_add("deployer", "ef012345", "h2", 60, "", 1001, None, "")
        .unwrap();
    let rows = db.agent_token_list(2000).unwrap();
    let mi = rows.iter().find(|t| t.name == "shop").unwrap();
    let gs = rows.iter().find(|t| t.name == "deployer").unwrap();
    assert!(mi.reads_all() && mi.reads("anything"));
    assert!(!gs.reads("deployer") && !gs.reads_all() && !gs.reads(""));
}
