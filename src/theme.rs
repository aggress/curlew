//! An optional theme kit from `[ui] theme_dir`, served under /theme/: its stylesheet, its before-paint script and
//! its script (by default kit.css, kit-theme.js and kit.js; `[ui] theme_names` gives a kit's own names), and the
//! fonts/ and birds/ files the stylesheet names. A folder with a SHA256SUMS is read as exactly the files it lists,
//! each checked; a plain folder without one is read as the three files plus fonts/*.woff2 and birds/*.svg. A
//! theme_dir behind a link (one a deploy switches) must have a SHA256SUMS. A kit is taken whole or not at all.
//! Each request looks at where theme_dir points, and a new target is read whole, from the target itself, so two
//! kits never mix; a bad one keeps the kit already served, and is tried again a minute later.

use crate::config::{is_inside, ThemeNames};
use anyhow::{anyhow, bail};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A kit's limits: files, bytes per file, bytes in all.
const MAX_FILES: usize = 200;
const MAX_FILE: u64 = 1 << 20;
const MAX_KIT: u64 = 8 << 20;
/// How soon a target that failed is read again (a chmod after a deploy needs no restart).
const RETRY: Duration = Duration::from_secs(60);

/// A SHA256SUMS path: inside the folder, of A-Z a-z 0-9 . _ - / only, no part starting with . or -.
fn listed_ok(p: &str) -> bool {
    is_inside(p)
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
        && p.split('/')
            .all(|part| !part.is_empty() && !part.starts_with(['.', '-']))
}

pub struct Kit {
    /// Every file, by its path in the kit's folder.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Each file's sha256, first 16 hex: its ETag.
    pub sums: BTreeMap<String, String>,
    names: ThemeNames,
    /// The first 16 hex of a sha256 over every file served: the kit URLs' `?v=`.
    pub version: String,
}

impl Kit {
    /// `need_sums`: refuse a folder without a SHA256SUMS.
    pub fn load(dir: &Path, names: &ThemeNames, need_sums: bool) -> anyhow::Result<Kit> {
        let err = |what: &str, e: &dyn std::fmt::Display| {
            anyhow!("[ui] theme_dir {}: {what}: {e}", dir.display())
        };
        let read = |name: &str| -> anyhow::Result<Vec<u8>> {
            let p = dir.join(name);
            let len = std::fs::metadata(&p).map_err(|e| err(name, &e))?.len();
            if len > MAX_FILE {
                bail!(err(name, &format!("{len} bytes, over {MAX_FILE}")));
            }
            std::fs::read(&p).map_err(|e| err(name, &e))
        };
        let mut files = BTreeMap::new();
        match std::fs::read_to_string(dir.join("SHA256SUMS")) {
            Ok(sums) => {
                let lines: Vec<&str> = sums.lines().filter(|l| !l.trim().is_empty()).collect();
                if sums.len() as u64 > MAX_FILE || lines.len() > MAX_FILES {
                    bail!(err(
                        "SHA256SUMS",
                        &format!("{} lines: over {MAX_FILES}", lines.len())
                    ));
                }
                let mut total = 0;
                for line in lines {
                    let (sum, name) = line
                        .split_once("  ")
                        .filter(|(s, n)| s.len() == 64 && listed_ok(n))
                        .ok_or_else(|| {
                            err(
                                "SHA256SUMS",
                                &format!("not a sum and a path inside: {line:?}"),
                            )
                        })?;
                    let bytes = read(name)?;
                    total += bytes.len() as u64;
                    if total > MAX_KIT {
                        bail!(err("SHA256SUMS", &format!("over {MAX_KIT} bytes in all")));
                    }
                    if hex::encode(Sha256::digest(&bytes)) != sum.to_ascii_lowercase() {
                        bail!(err(name, &"does not match its SHA256SUMS line"));
                    }
                    files.insert(name.to_string(), bytes);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && need_sums => {
                return Err(err(
                    "SHA256SUMS",
                    &"none, and a kit behind a link must list its files",
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                for name in [&names.css, &names.before_paint, &names.js] {
                    files.insert(name.clone(), read(name)?);
                }
                for (sub, ext) in [("fonts", ".woff2"), ("birds", ".svg")] {
                    let Ok(entries) = std::fs::read_dir(dir.join(sub)) else {
                        continue;
                    };
                    for e in entries {
                        let name = format!("{sub}/{}", e?.file_name().to_string_lossy());
                        if name.ends_with(ext) {
                            files.insert(name.clone(), read(&name)?);
                        }
                    }
                }
            }
            Err(e) => return Err(err("SHA256SUMS", &e)),
        }
        for name in [&names.css, &names.before_paint, &names.js] {
            if !files.contains_key(name) {
                bail!(err(name, &"not in SHA256SUMS"));
            }
        }
        let total: u64 = files.values().map(|b| b.len() as u64).sum();
        if files.len() > MAX_FILES || total > MAX_KIT {
            bail!(err(
                "SHA256SUMS",
                &format!(
                    "{} files, {total} bytes: over {MAX_FILES} files or {MAX_KIT} bytes",
                    files.len()
                )
            ));
        }
        let mut h = Sha256::new();
        let mut sums = BTreeMap::new();
        for (name, bytes) in &files {
            let d = Sha256::digest(bytes);
            h.update(name.as_bytes());
            h.update(d);
            sums.insert(name.clone(), hex::encode(&d[..8]));
        }
        Ok(Kit {
            files,
            sums,
            names: names.clone(),
            version: hex::encode(&h.finalize()[..8]),
        })
    }

    pub fn css(&self) -> &[u8] {
        &self.files[&self.names.css]
    }
    pub fn before_paint(&self) -> &[u8] {
        &self.files[&self.names.before_paint]
    }
    pub fn js(&self) -> &[u8] {
        &self.files[&self.names.js]
    }
}

/// theme_dir's kit as served now. Reading a new target holds the lock: at most once per switch or per minute,
/// about 25 files from a local disk, so other requests wait milliseconds.
pub struct KitSource {
    dir: PathBuf,
    names: ThemeNames,
    live: Mutex<Live>,
}

struct Live {
    kit: Arc<Kit>,
    /// The target last read or tried, and when it failed.
    target: Option<PathBuf>,
    failed: Option<Instant>,
}

impl KitSource {
    /// theme_dir's kit, or, when it can't be read and `fallback` is set, the fallback's (in Curlew's own names).
    /// A set fallback is always read, so a wrong path refuses the start instead of the day it is needed.
    pub fn start(
        dir: &Path,
        names: &ThemeNames,
        fallback: Option<&Path>,
    ) -> anyhow::Result<KitSource> {
        let fallback = fallback
            .map(|f| Kit::load(f, &ThemeNames::default(), false))
            .transpose()
            .map_err(|e| anyhow!("[ui] theme_fallback: {e}"))?;
        let target = std::fs::canonicalize(dir).ok();
        let first = Kit::load(
            target.as_deref().unwrap_or(dir),
            names,
            target.as_deref() != Some(dir),
        );
        let (kit, failed) = match (first, fallback) {
            (Ok(k), _) => (k, None),
            (Err(e), Some(f)) => {
                tracing::warn!("{e}; serving [ui] theme_fallback");
                (f, Some(Instant::now()))
            }
            (Err(e), None) => return Err(e),
        };
        Ok(KitSource {
            dir: dir.to_path_buf(),
            names: names.clone(),
            live: Mutex::new(Live {
                kit: Arc::new(kit),
                target,
                failed,
            }),
        })
    }

    /// The kit to serve: when theme_dir now points somewhere else, or its target failed a minute ago, the target
    /// is read first. Resolved under the lock, so a request that raced a switch can't bring the old kit back.
    pub fn kit(&self) -> Arc<Kit> {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        let target = std::fs::canonicalize(&self.dir).ok();
        if target != live.target || live.failed.is_some_and(|t| t.elapsed() >= RETRY) {
            live.target = target.clone();
            live.failed = None;
            match target.map(|t| {
                let linked = t != self.dir;
                Kit::load(&t, &self.names, linked)
            }) {
                Some(Ok(k)) => {
                    tracing::info!(
                        "[ui] theme_dir {}: serving kit {}",
                        self.dir.display(),
                        k.version
                    );
                    live.kit = Arc::new(k);
                }
                Some(Err(e)) => {
                    tracing::warn!("{e}; keeping kit {}", live.kit.version);
                    live.failed = Some(Instant::now());
                }
                None => tracing::warn!(
                    "[ui] theme_dir {} is gone; keeping kit {}",
                    self.dir.display(),
                    live.kit.version
                ),
            }
        }
        Arc::clone(&live.kit)
    }
}
