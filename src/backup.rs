//! `backup --to <root>` and `restore --from <gen> [--check]`, in backup
//! format 1, a layout an off-site copier can pick up. A generation is `<stamp>/` holding
//! `MANIFEST.txt`, `SHA256SUMS` and `curlew.db`; nothing secret is in the
//! database (Pushover tokens are root credential files in /etc/curlew/secrets).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, ensure, Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};

const DB: &str = "curlew.db";
const MANIFEST: &str = "MANIFEST.txt";
const SUMS: &str = "SHA256SUMS";
const STAMP: &str = "%Y%m%dT%H%M%SZ";

fn is_stamp(s: &str) -> bool {
    chrono::NaiveDateTime::parse_from_str(s, STAMP).is_ok_and(|t| t.format(STAMP).to_string() == s)
}

/// Adds one checked generation to `root` and keeps the newest `keep`.
pub fn backup(db: &Path, root: &Path, keep: usize) -> Result<PathBuf> {
    ensure!(keep >= 1, "--keep must be at least 1");
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".lock"))
        .with_context(|| format!("open {}", root.join(".lock").display()))?;
    lock.set_permissions(fs::Permissions::from_mode(0o600))?;
    lock.try_lock().map_err(|e| {
        anyhow!(
            "{}: another backup run holds it ({e})",
            root.join(".lock").display()
        )
    })?;

    for e in fs::read_dir(root)? {
        let name = e?.file_name();
        let Some(name) = name.to_str() else { continue };
        let inner = name.strip_prefix('.').and_then(|n| {
            n.strip_suffix(".partial")
                .or_else(|| n.strip_suffix(".deleting"))
        });
        if inner.is_some_and(is_stamp) {
            fs::remove_dir_all(root.join(name))?;
        }
    }

    let now = chrono::Utc::now();
    let stamp = now.format(STAMP).to_string();
    let partial = root.join(format!(".{stamp}.partial"));
    let dest = root.join(&stamp);
    let built = build(db, &partial, &stamp, &now).and_then(|()| {
        // No-replace holds under .lock: only a backup run writes in root, and
        // std has no renameat2(RENAME_NOREPLACE).
        ensure!(!dest.exists(), "{} already exists", dest.display());
        Ok(fs::rename(&partial, &dest)?)
    });
    if built.is_err() {
        let _ = fs::remove_dir_all(&partial);
    }
    built?;
    File::open(root)?.sync_all()?;
    prune(root, keep)?;
    Ok(dest)
}

fn build(db: &Path, dir: &Path, stamp: &str, now: &chrono::DateTime<chrono::Utc>) -> Result<()> {
    fs::DirBuilder::new()
        .mode(0o2750)
        .create(dir)
        .with_context(|| format!("mkdir {}", dir.display()))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o2750))?;
    let out = dir.join(DB);
    Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open {}", db.display()))?
        .execute(
            "VACUUM INTO ?1",
            [out.to_str().context("backup path is not UTF-8")?],
        )?;
    let mut manifest = format!(
        "format backup/1\nproject curlew\nstamp {stamp}\ntaken_at {}\nversion {}\n",
        now.format("%Y-%m-%dT%H:%M:%SZ"),
        env!("CARGO_PKG_VERSION")
    );
    for (table, n) in check_db(&out)? {
        manifest += &format!("rows_{table} {n}\n");
    }
    fs::write(dir.join(MANIFEST), manifest)?;
    let sums = [MANIFEST, DB]
        .iter()
        .map(|f| Ok(format!("{}  {f}\n", sha256(&dir.join(f))?)))
        .collect::<Result<String>>()?;
    fs::write(dir.join(SUMS), sums)?;
    for f in [DB, MANIFEST, SUMS] {
        let p = dir.join(f);
        fs::set_permissions(&p, fs::Permissions::from_mode(0o640))?;
        File::open(&p)?.sync_all()?;
    }
    File::open(dir)?.sync_all()?;
    verify(dir, stamp)
}

fn prune(root: &Path, keep: usize) -> Result<()> {
    let mut gens: Vec<String> = fs::read_dir(root)?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| is_stamp(n))
        .collect();
    gens.sort();
    for g in &gens[..gens.len().saturating_sub(keep)] {
        let doomed = root.join(format!(".{g}.deleting"));
        fs::rename(root.join(g), &doomed)?;
        fs::remove_dir_all(&doomed)?;
    }
    Ok(())
}

/// `restore --from <gen> --check`: needs only read access to the generation.
pub fn check(generation: &Path) -> Result<()> {
    let stamp = generation
        .file_name()
        .and_then(|n| n.to_str())
        .context("the generation path has no folder name")?;
    verify(generation, stamp)
}

/// Checks the generation, then puts its database at `<data_dir>/curlew.db`.
pub fn restore(generation: &Path, data_dir: &Path, force: bool) -> Result<PathBuf> {
    check(generation)?;
    let dest = data_dir.join(DB);
    ensure!(
        force || !dest.exists(),
        "{} exists; stop curlew and pass --force to replace it",
        dest.display()
    );
    let tmp = data_dir.join(".curlew.db.restore");
    fs::copy(generation.join(DB), &tmp)?;
    File::open(&tmp)?.sync_all()?;
    for side in ["curlew.db-wal", "curlew.db-shm"] {
        match fs::remove_file(data_dir.join(side)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    fs::rename(&tmp, &dest)?;
    File::open(data_dir)?.sync_all()?;
    Ok(dest)
}

/// The listing, `SHA256SUMS`, `MANIFEST.txt`, then the database in scratch
/// against the manifest's counts.
fn verify(generation: &Path, stamp: &str) -> Result<()> {
    let mut names = Vec::new();
    for e in fs::read_dir(generation)? {
        let e = e?;
        let name = e
            .file_name()
            .into_string()
            .map_err(|n| anyhow!("{n:?}: name is not UTF-8"))?;
        ensure!(e.file_type()?.is_file(), "{name}: not a regular file");
        names.push(name);
    }
    names.sort();
    ensure!(
        names == [MANIFEST, SUMS, DB],
        "the generation holds {names:?}, not {MANIFEST}, {SUMS} and {DB}"
    );

    let sums = fs::read_to_string(generation.join(SUMS))?;
    let mut listed = Vec::new();
    for line in sums.lines() {
        let (hex, name) = line
            .split_once("  ")
            .context("SHA256SUMS: a line is not `<sum>  <name>`")?;
        listed.push((name.strip_prefix("./").unwrap_or(name), hex));
    }
    listed.sort();
    ensure!(
        listed.iter().map(|(n, _)| *n).eq([MANIFEST, DB]),
        "SHA256SUMS lists {:?}, not {MANIFEST} and {DB}",
        listed.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    for (name, hex) in listed {
        ensure!(
            sha256(&generation.join(name))? == hex,
            "{name}: checksum does not match SHA256SUMS"
        );
    }

    let text = fs::read_to_string(generation.join(MANIFEST))?;
    let mut manifest = BTreeMap::new();
    for line in text.lines() {
        let (k, v) = line
            .split_once(' ')
            .context("MANIFEST.txt: a line is not `key value`")?;
        ensure!(manifest.insert(k, v).is_none(), "MANIFEST.txt repeats {k}");
    }
    let taken_at = chrono::NaiveDateTime::parse_from_str(stamp, STAMP)
        .with_context(|| format!("{stamp:?} is not a generation stamp"))?
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    ensure!(
        manifest.contains_key("version"),
        "MANIFEST.txt has no version"
    );
    for (k, want) in [
        ("format", "backup/1"),
        ("project", "curlew"),
        ("stamp", stamp),
        ("taken_at", &taken_at),
    ] {
        ensure!(
            manifest.get(k) == Some(&want),
            "MANIFEST.txt {k} is {:?}, not {want}",
            manifest.get(k)
        );
    }
    let want: BTreeMap<String, String> = manifest
        .iter()
        .filter_map(|(k, v)| Some((k.strip_prefix("rows_")?.to_string(), v.to_string())))
        .collect();
    let got: BTreeMap<String, String> = check_db(&generation.join(DB))?
        .into_iter()
        .map(|(t, n)| (t, n.to_string()))
        .collect();
    ensure!(
        want == got,
        "row counts {got:?} differ from MANIFEST.txt's {want:?}"
    );
    Ok(())
}

/// Copies the database into scratch, checks its integrity and counts each
/// table's rows.
fn check_db(db: &Path) -> Result<BTreeMap<String, i64>> {
    let scratch = std::env::temp_dir().join(format!(
        "curlew-check-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    fs::DirBuilder::new().mode(0o700).create(&scratch)?;
    let counted = (|| {
        let copy = scratch.join(DB);
        fs::copy(db, &copy)?;
        let c = Connection::open(&copy)?;
        c.execute_batch("PRAGMA trusted_schema=OFF;")?;
        let ok: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        ensure!(ok == "ok", "{}: integrity_check says {ok}", db.display());
        // Curlew makes no triggers, views or virtual tables: one in a generation runs on open.
        let code: Option<String> = c
            .query_row(
                "SELECT type || ' ' || name FROM sqlite_master WHERE type IN ('trigger', 'view') OR sql LIKE 'CREATE VIRTUAL%'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(
            code.is_none(),
            "{}: holds a {}, which Curlew never makes",
            db.display(),
            code.unwrap_or_default()
        );
        let mut stmt = c.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'",
        )?;
        let tables: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        ensure!(!tables.is_empty(), "{}: no tables", db.display());
        tables
            .into_iter()
            .map(|t| {
                ensure!(
                    t.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_'),
                    "table {t:?} can't be a MANIFEST.txt key"
                );
                let n = c.query_row(&format!("SELECT count(*) FROM \"{t}\""), [], |r| r.get(0))?;
                Ok((t, n))
            })
            .collect()
    })();
    let _ = fs::remove_dir_all(&scratch);
    counted
}

fn sha256(p: &Path) -> Result<String> {
    let mut h = Sha256::new();
    std::io::copy(&mut File::open(p)?, &mut h)?;
    Ok(hex::encode(h.finalize()))
}
