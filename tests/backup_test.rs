// `curlew backup --to` / `restore --from [--check]` to archiver's
// backup contract format 1, run as the binary a timer or a drill would run.
#[path = "mods/db.rs"]
mod db;
#[path = "common/tmp.rs"]
mod tmp;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// A data dir with a live database (two entities, still in the WAL), its
/// config, and an empty backup root, 2750.
fn setup(tag: &str) -> (tmp::TmpDir, db::Db) {
    let dir = tmp::TmpDir::new(tag);
    std::fs::create_dir(dir.join("data")).unwrap();
    let db = db::Db::open(&dir.join("data/curlew.db")).unwrap();
    db.upsert_entity("web1", "host", None, "", 1000).unwrap();
    db.upsert_entity("web", "service", Some("web1"), "", 1000)
        .unwrap();
    std::fs::write(
        dir.join("curlew.toml"),
        format!(
            "data_dir = {:?}\n[backends]\nmetrics = \"http://127.0.0.1:9\"\n",
            dir.join("data").display().to_string()
        ),
    )
    .unwrap();
    std::fs::create_dir(dir.join("root")).unwrap();
    std::fs::set_permissions(dir.join("root"), std::fs::Permissions::from_mode(0o2750)).unwrap();
    (dir, db)
}

fn curlew(dir: &tmp::TmpDir, args: &[&str]) -> (bool, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_curlew"))
        .arg("-c")
        .arg(dir.join("curlew.toml"))
        .args(args)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn backup(dir: &tmp::TmpDir, keep: &str) -> PathBuf {
    let root = dir.join("root");
    let (ok, out) = curlew(
        dir,
        &["backup", "--to", root.to_str().unwrap(), "--keep", keep],
    );
    assert!(ok, "{out}");
    PathBuf::from(out.trim().strip_prefix("backup ok: ").unwrap())
}

/// `restore --from <gen> --check` with no config, from an empty folder: a
/// drill has only the binary and the generation.
fn check(generation: &Path) -> (bool, String) {
    let empty = tmp::TmpDir::new("backup-cwd");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_curlew"))
        .args(["restore", "--check", "--from", generation.to_str().unwrap()])
        .current_dir(empty.path())
        .env("HOME", empty.path())
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

#[test]
fn backup_makes_a_checked_generation_to_format_1() {
    let (dir, _live) = setup("backup-gen");
    let generation = backup(&dir, "14");
    let stamp = generation
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(stamp.len(), 16, "{stamp}");
    assert!(
        stamp.ends_with('Z') && stamp.as_bytes()[8] == b'T',
        "{stamp}"
    );

    let mut names: Vec<String> = std::fs::read_dir(&generation)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["MANIFEST.txt", "SHA256SUMS", "curlew.db"]);
    assert_eq!(mode(&generation), 0o2750);
    for n in &names {
        assert_eq!(mode(&generation.join(n)), 0o640, "{n}");
    }
    assert_eq!(mode(&dir.join("root/.lock")), 0o600);

    let manifest = std::fs::read_to_string(generation.join("MANIFEST.txt")).unwrap();
    let taken_at = format!(
        "taken_at {}-{}-{}T{}:{}:{}Z",
        &stamp[0..4],
        &stamp[4..6],
        &stamp[6..8],
        &stamp[9..11],
        &stamp[11..13],
        &stamp[13..15]
    );
    for line in [
        "format backup/1",
        "project curlew",
        &format!("stamp {stamp}"),
        &taken_at,
        "rows_entities 2",
    ] {
        assert!(
            manifest.lines().any(|l| l == line),
            "{line:?} not in\n{manifest}"
        );
    }
    assert!(
        manifest.lines().any(|l| l.starts_with("version ")),
        "{manifest}"
    );
    let sums = std::fs::read_to_string(generation.join("SHA256SUMS")).unwrap();
    assert_eq!(sums.lines().count(), 2, "{sums}");

    let (ok, out) = check(&generation);
    assert!(ok, "{out}");
    assert_eq!(out, format!("restore check ok: {}\n", generation.display()));
}

#[test]
fn restore_check_refuses_a_changed_generation() {
    let (dir, _live) = setup("backup-tamper");
    let generation = backup(&dir, "14");

    let db = generation.join("curlew.db");
    let mut bytes = std::fs::read(&db).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&db, &bytes).unwrap();
    let (ok, out) = check(&generation);
    assert!(
        !ok && out.contains("curlew.db: checksum does not match"),
        "{out}"
    );
    bytes[last] ^= 1;
    std::fs::write(&db, &bytes).unwrap();
    assert!(check(&generation).0);

    std::fs::write(generation.join("extra"), "x").unwrap();
    let (ok, out) = check(&generation);
    assert!(!ok && out.contains("extra"), "{out}");
}

/// Rewrites one MANIFEST.txt line and SHA256SUMS to match, as a careless
/// hand edit would: only the checks past the sums can catch it.
fn edit_manifest(generation: &Path, from: &str, to: &str) {
    use sha2::Digest;
    let m = generation.join("MANIFEST.txt");
    let text = std::fs::read_to_string(&m).unwrap();
    assert!(text.contains(from), "{text}");
    std::fs::write(&m, text.replace(from, to)).unwrap();
    let sums: String = ["MANIFEST.txt", "curlew.db"]
        .iter()
        .map(|f| {
            let bytes = std::fs::read(generation.join(f)).unwrap();
            format!("{}  {f}\n", hex::encode(sha2::Sha256::digest(bytes)))
        })
        .collect();
    std::fs::write(generation.join("SHA256SUMS"), sums).unwrap();
}

#[test]
fn restore_check_compares_the_manifest_with_the_database() {
    let (dir, _live) = setup("backup-counts");
    let generation = backup(&dir, "14");
    edit_manifest(&generation, "rows_entities 2", "rows_entities 3");
    let (ok, out) = check(&generation);
    assert!(!ok && out.contains("row counts"), "{out}");
    edit_manifest(&generation, "rows_entities 3", "rows_entities 2");
    assert!(check(&generation).0);

    edit_manifest(&generation, "taken_at 20", "taken_at 19");
    let (ok, out) = check(&generation);
    assert!(!ok && out.contains("taken_at"), "{out}");
}

#[test]
fn backup_sweeps_its_leftovers_and_keeps_the_newest() {
    let (dir, _live) = setup("backup-prune");
    let root = dir.join("root");
    for d in [
        "20200101T000000Z",
        "20200102T000000Z",
        ".20200103T000000Z.partial",
        ".20200104T000000Z.deleting",
        ".other.partial",
        "notes",
    ] {
        std::fs::create_dir(root.join(d)).unwrap();
    }
    let generation = backup(&dir, "2");
    let mut left: Vec<String> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    let stamp = generation.file_name().unwrap().to_str().unwrap();
    assert_eq!(
        left,
        [
            ".lock",
            ".other.partial",
            "20200102T000000Z",
            stamp,
            "notes"
        ]
    );
}

#[test]
fn backup_refuses_while_another_run_holds_the_lock() {
    let (dir, _live) = setup("backup-lock");
    let lock = std::fs::File::create(dir.join("root/.lock")).unwrap();
    lock.lock().unwrap();
    let (ok, out) = curlew(
        &dir,
        &["backup", "--to", dir.join("root").to_str().unwrap()],
    );
    assert!(!ok && out.contains("another backup run holds it"), "{out}");
    let entries = std::fs::read_dir(dir.join("root")).unwrap().count();
    assert_eq!(entries, 1, "only .lock: no generation, no partial");
}

#[test]
fn restore_needs_force_to_replace_a_database() {
    let (dir, live) = setup("backup-restore");
    let generation = backup(&dir, "14");
    let g = generation.to_str().unwrap();
    let (ok, out) = curlew(&dir, &["restore", "--from", g]);
    assert!(!ok && out.contains("pass --force"), "{out}");
    assert_eq!(
        live.list_entities().unwrap().len(),
        2,
        "refused: live db untouched"
    );

    live.upsert_entity("later", "host", None, "", 2000).unwrap();
    drop(live);
    let (ok, out) = curlew(&dir, &["restore", "--from", g, "--force"]);
    assert!(ok, "{out}");
    assert!(!dir.join("data/curlew.db-wal").exists());
    let names: Vec<String> = db::Db::open(&dir.join("data/curlew.db"))
        .unwrap()
        .list_entities()
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(
        names.len(),
        2,
        "the generation's two, not 'later': {names:?}"
    );
}

#[test]
fn restore_into_an_empty_data_dir_needs_no_force() {
    let (dir, live) = setup("backup-fresh");
    let generation = backup(&dir, "14");
    drop(live);
    std::fs::remove_dir_all(dir.join("data")).unwrap();
    std::fs::create_dir(dir.join("data")).unwrap();
    let (ok, out) = curlew(&dir, &["restore", "--from", generation.to_str().unwrap()]);
    assert!(ok, "{out}");
    let db = db::Db::open(&dir.join("data/curlew.db")).unwrap();
    assert_eq!(db.list_entities().unwrap().len(), 2);
}

/// Curlew makes no triggers or views, so a generation holding one
/// is refused before anything opens it for real.
#[test]
fn restore_check_refuses_a_trigger_in_the_generation() {
    let (dir, _live) = setup("backup-trigger");
    let generation = backup(&dir, "14");
    rusqlite::Connection::open(generation.join("curlew.db"))
        .unwrap()
        .execute_batch("CREATE TRIGGER t AFTER INSERT ON entities BEGIN DELETE FROM entities; END;")
        .unwrap();
    // A no-op edit that rewrites SHA256SUMS, so only the new check can catch it.
    edit_manifest(&generation, "format backup/1", "format backup/1");
    let (ok, out) = check(&generation);
    assert!(!ok && out.contains("trigger t"), "{out}");
}

/// tokens come back as they were when the backup was taken, so
/// restore names the active ones.
#[test]
fn restore_names_the_agent_tokens_it_brings_back() {
    let (dir, live) = setup("backup-tokens");
    live.agent_token_add("shop", "abcd1234", "h", 60, "", 1000, None, "*")
        .unwrap();
    let generation = backup(&dir, "14");
    drop(live);
    let (ok, out) = curlew(
        &dir,
        &["restore", "--from", generation.to_str().unwrap(), "--force"],
    );
    assert!(ok, "{out}");
    assert!(
        out.contains("agent tokens active as of the backup: shop;"),
        "{out}"
    );
}

/// what the backup still had queued is stale, so a restore never sends it at start.
#[test]
fn restore_drops_the_notifications_the_backup_had_queued() {
    let (dir, live) = setup("backup-outbox");
    let sent = live
        .queue_push(1000, "disk", "web1", "firing", "s", "m", "page", None, 0)
        .unwrap();
    live.outbox_delivered(sent, 1001).unwrap();
    live.queue_push(1002, "cpu", "web2", "firing", "s", "m", "warn", None, 0)
        .unwrap();
    let generation = backup(&dir, "14");
    drop(live);
    let (ok, out) = curlew(
        &dir,
        &["restore", "--from", generation.to_str().unwrap(), "--force"],
    );
    assert!(ok, "{out}");
    assert!(
        out.contains("dropped 1 notification(s) the backup still had queued, never sent: cpu@web2"),
        "{out}"
    );
    let db = db::Db::open(&dir.join("data/curlew.db")).unwrap();
    assert!(db.due_pushes(i64::MAX, 10).unwrap().is_empty());
}

/// a firing alert last notified long before the restore would repeat on the first pass, so restore
/// counts its repeat from now and names it.
#[test]
fn restore_counts_firing_alerts_repeats_from_now() {
    let (dir, live) = setup("backup-firing");
    drop(live);
    rusqlite::Connection::open(dir.join("data/curlew.db"))
        .unwrap()
        .execute_batch(
            "INSERT INTO alert_states (rule_id, entity, state, since, last_notified) VALUES
             ('disk', 'web1', 'firing', 1000, 1000), ('cpu', 'web2', 'resolved', 1000, 1000);",
        )
        .unwrap();
    let generation = backup(&dir, "14");
    let before = chrono::Utc::now().timestamp();
    let (ok, out) = curlew(
        &dir,
        &["restore", "--from", generation.to_str().unwrap(), "--force"],
    );
    assert!(ok, "{out}");
    assert!(
        out.contains("1 alert(s) firing or acked in the backup, their repeats counted from now, none sent at start: disk@web1"),
        "{out}"
    );
    let c = rusqlite::Connection::open(dir.join("data/curlew.db")).unwrap();
    let at = |r: &str| -> i64 {
        c.query_row(
            "SELECT last_notified FROM alert_states WHERE rule_id = ?1",
            [r],
            |x| x.get(0),
        )
        .unwrap()
    };
    assert!(at("disk") >= before);
    assert_eq!(at("cpu"), 1000);
}
