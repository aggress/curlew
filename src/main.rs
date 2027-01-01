mod agents;
mod alert;
mod backup;
mod burn;
mod cache;
mod capture;
mod catalog;
mod chart;
mod config;
mod db;
mod discover;
mod doctor;
mod logs;
mod mcp;
mod narrate;
mod notify;
mod pins;
mod poller;
mod prom;
mod pushover;
mod relay;
mod report;
mod theme;
mod web;

use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use config::Config;

#[derive(Parser)]
#[command(
    name = "curlew",
    version,
    about = "An opinionated monitoring and alerting layer over standard observability backends"
)]
struct Cli {
    /// Path to curlew.toml. Without it: $XDG_CONFIG_HOME/curlew/curlew.toml
    /// (default $HOME/.config), then /etc/curlew/curlew.toml.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the poller, alert engine and web UI.
    Run,
    /// Check backends, identity contract and data freshness.
    Doctor {
        /// Load modules from this directory instead of the config's
        /// `modules_dir`.
        #[arg(long)]
        modules_dir: Option<PathBuf>,
        /// Judge one module: FAILs that belong to another module are shown
        /// as `ignored` and don't count; every other FAIL still does.
        #[arg(long)]
        only_module: Option<String>,
        /// The deploy preflight: FAILs about the fleet's data (logs identity, status reports, relay
        /// freshness, alive, fresh samples) are shown as `ignored` and don't count.
        #[arg(long)]
        preflight: bool,
        /// One JSON object: `ok` and every line with level, key, module, text.
        #[arg(long)]
        json: bool,
    },
    /// Record an operational event on an entity page.
    Event {
        #[command(subcommand)]
        action: EventAction,
    },
    /// Print the last schema step this binary knows, as one integer. Needs no
    /// config file and opens no database.
    SchemaVersion,
    /// Config-file operations.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Add one checked backup generation to <root> and keep the newest
    /// --keep (backup format 1, see src/backup.rs).
    Backup {
        #[arg(long)]
        to: PathBuf,
        #[arg(long, default_value_t = 14)]
        keep: usize,
    },
    /// Put a backup generation back into data_dir, or with --check verify it
    /// only (no config, no live data). Restore as curlew's user: the
    /// copy is owned by whoever runs it.
    Restore {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        check: bool,
        /// Replace an existing curlew.db (stop curlew first).
        #[arg(long)]
        force: bool,
    },
    /// Rename an entity everywhere in Curlew's database, its history
    /// included. Stop curlew first.
    RenameEntity { old: String, new: String },
    /// Forget a stale entity that has no alert history, and everything keyed on it. Stop curlew first.
    ForgetEntity { name: String },
    /// One relay pass: tell each owning project
    /// of its alerts through a messenger command (`<messenger> msg send -- <owner> -`,
    /// the text on stdin). Needs no config.
    Relay {
        /// Curlew's base URL, e.g. http://mon1.example.net:8787.
        #[arg(long)]
        url: String,
        /// Connect to this address for the URL's host, e.g. its VPN address.
        #[arg(long)]
        resolve: std::net::SocketAddr,
        /// Bind to this network interface, e.g. the VPN's.
        #[arg(long)]
        interface: String,
        #[arg(long)]
        state_dir: PathBuf,
        /// Owners the relay may send to, one per line.
        #[arg(long)]
        allow: PathBuf,
        /// The node_exporter textfile it writes after a full delivery.
        #[arg(long)]
        textfile: PathBuf,
        /// The messenger command, run as `<messenger> msg send -- <owner> -`.
        #[arg(long)]
        messenger: PathBuf,
        /// The base of the links in each message: the UI's address as people open it.
        #[arg(long)]
        link: String,
        /// A 0600 file holding one line `Authorization: Bearer cwa_…` (curl's -H @file),
        /// sent with each fetch (for the agents site).
        #[arg(long)]
        header_file: Option<PathBuf>,
        /// The clock, in unix seconds (tests).
        #[arg(long, hide = true)]
        now: Option<i64>,
    },
    /// Write a failed unit's last journal lines, redacted, to <dir>.
    /// Run by unit-capture@.service from OnFailure=;
    /// reads systemd's MONITOR_* environment, needs no config, always exits 0.
    UnitCapture {
        #[arg(long, default_value = "/var/lib/unit-capture")]
        dir: PathBuf,
        /// instead, send <dir>'s new records to this https URL (unit-capture-send.service), with the
        /// token from $CREDENTIALS_DIRECTORY/unit-capture-push.token and what was sent kept in $STATE_DIRECTORY.
        #[arg(long)]
        send: Option<String>,
    },
    /// Manage agent tokens (docs/AGENT_INTERFACE.md §4.4). Talks to the running service's
    /// admin socket; the service owns the store.
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Load and validate the config, rules and modules; opens no database
    /// and contacts no backend. Prints one line `config ok: <path>`.
    Check,
}

#[derive(Subcommand)]
enum TokenAction {
    /// Create a token (shown once) and print the MCP setup line.
    Add {
        name: String,
        /// "never" (default) or a humantime duration ("90d", "12h").
        #[arg(long, default_value = "never")]
        expires: String,
        /// Backend queries per minute.
        #[arg(long)]
        budget: Option<i64>,
        #[arg(long)]
        note: Option<String>,
        /// An entity it may read (repeat it; "*" = every one). None: every host's status row only.
        #[arg(long = "entity")]
        entities: Vec<String>,
    },
    /// List tokens (never a token or a hash).
    List,
    /// Revoke a token by name or 8-hex prefix, immediately.
    Revoke {
        /// Name or prefix.
        target: String,
    },
    /// Create a new token for the name; the old one stays valid for the
    /// grace period (default 0 — revoked at once).
    Rotate {
        name: String,
        /// Old-token grace ("10m", "0s"; default 0).
        #[arg(long, default_value = "0s")]
        grace: String,
        #[arg(long, default_value = "never")]
        expires: String,
        #[arg(long)]
        budget: Option<i64>,
        #[arg(long)]
        note: Option<String>,
        /// Replaces the old token's entities; none given = the same ones.
        #[arg(long = "entity")]
        entities: Vec<String>,
    },
}

#[derive(Subcommand)]
enum EventAction {
    /// Record a deploy tick: curlew event deploy <entity> [note]
    Deploy {
        entity: String,
        note: Option<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        // colour only on a terminal — under systemd the journal
        // would otherwise store raw escape codes.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();

    // --version carries the build (release, commit, schema step);
    // clap wants a &'static str, built once here.
    let version: &'static str = Box::leak(web::build_info().into_boxed_str());
    let cli = Cli::from_arg_matches(&Cli::command().version(version).get_matches())?;
    // answered before the config loads, so a deploy preflight can ask
    // a new binary with no curlew.toml beside it.
    if let Cmd::SchemaVersion = cli.cmd {
        println!("{}", db::schema_step());
        return Ok(());
    }
    if let Cmd::UnitCapture { dir, send } = &cli.cmd {
        return match send {
            Some(url) => capture::send(dir, url).await,
            None => capture::run(dir),
        };
    }
    // a restore drill runs this with only the binary and the generation.
    if let Cmd::Restore {
        from, check: true, ..
    } = &cli.cmd
    {
        backup::check(from)?;
        println!("restore check ok: {}", from.display());
        return Ok(());
    }
    if let Cmd::Relay {
        url,
        resolve,
        interface,
        state_dir,
        allow,
        textfile,
        messenger,
        link,
        header_file,
        now,
    } = cli.cmd
    {
        return relay::run(&relay::Args {
            url: url.trim_end_matches('/').to_string(),
            resolve,
            interface,
            state_dir,
            allow,
            textfile,
            messenger,
            link: link.trim_end_matches('/').to_string(),
            header_file,
            now,
        })
        .await;
    }
    // --modules-dir has to reach the load, where modules are merged.
    let modules_dir = match &cli.cmd {
        Cmd::Doctor { modules_dir, .. } => modules_dir.clone(),
        _ => None,
    };
    let config_path = config_path(cli.config.as_ref())?;
    let cfg = Arc::new(Config::load_with(&config_path, modules_dir.as_deref())?);
    catalog::set_temp_chips(&cfg.discovery.temp_chips);
    catalog::set_host_label(cfg.discovery.host_label.as_deref());
    narrate::set_display_tz(cfg.ui.tz()?);
    // answered once the config is fully read (tz and theme kit included); no
    // database, no backends.
    if let Cmd::Config {
        action: ConfigAction::Check,
    } = cli.cmd
    {
        load_kit(&cfg)?;
        println!("config ok: {}", config_path.display());
        return Ok(());
    }
    match &cli.cmd {
        Cmd::Backup { to, keep } => {
            let generation = backup::backup(&cfg.data_dir.join("curlew.db"), to, *keep)?;
            println!("backup ok: {}", generation.display());
            return Ok(());
        }
        Cmd::Restore { from, force, .. } => {
            let db = backup::restore(from, &cfg.data_dir, *force)?;
            println!("restored: {} from {}", db.display(), from.display());
            let restored = db::Db::open(&db)?;
            // queued when the backup was taken, so stale now: never sent at start
            let dropped = restored.drop_undelivered_pushes()?;
            if !dropped.is_empty() {
                println!(
                    "dropped {} notification(s) the backup still had queued, never sent: {}",
                    dropped.len(),
                    dropped.join(", ")
                );
            }
            let now = chrono::Utc::now().timestamp();
            let firing = restored.restart_repeats(now)?;
            if !firing.is_empty() {
                println!(
                    "{} alert(s) firing or acked in the backup, their repeats counted from now, none sent at start: {}",
                    firing.len(),
                    firing.join(", ")
                );
            }
            // tokens are as of the generation, so one revoked since is active again.
            let active: Vec<String> = restored
                .agent_token_list(now)?
                .into_iter()
                .filter(|t| t.status == "active" || t.status == "retiring")
                .map(|t| t.name)
                .collect();
            if !active.is_empty() {
                println!(
                    "agent tokens active as of the backup: {}; any revoked since are active again (curlew token revoke <name>)",
                    active.join(", ")
                );
            }
            return Ok(());
        }
        Cmd::ForgetEntity { name } => {
            let path = cfg.data_dir.join("curlew.db");
            anyhow::ensure!(path.exists(), "no database at {}", path.display());
            let n = db::Db::open(&path)?.forget_entity(name)?;
            println!("forgot {name}: {n} rows");
            return Ok(());
        }
        Cmd::RenameEntity { old, new } => {
            anyhow::ensure!(
                discover::entity_name_ok(new),
                "{new:?} is not a valid entity name"
            );
            let path = cfg.data_dir.join("curlew.db");
            anyhow::ensure!(path.exists(), "no database at {}", path.display());
            let n = db::Db::open(&path)?.rename_entity(old, new)?;
            println!("renamed {old} to {new}: {n} rows");
            return Ok(());
        }
        _ => {}
    }
    // the catalog in force = embedded default + [catalog] override.
    let override_text = match &cfg.catalog.path {
        Some(p) => Some(
            std::fs::read_to_string(p)
                .map_err(|e| anyhow::anyhow!("[catalog] path {}: {e}", p.display()))?,
        ),
        None => None,
    };
    catalog::set_current(catalog::build(
        override_text.as_deref(),
        &cfg.catalog.mapping,
    )?);

    match cli.cmd {
        Cmd::Doctor {
            only_module,
            preflight,
            json,
            ..
        } => {
            let opts = doctor::Options {
                only_module,
                preflight,
            };
            let report = doctor::run_with(&cfg, &opts).await?;
            if json {
                println!("{}", report.to_json());
            } else {
                print!("{}", report.render());
                println!("doctor: {}", if report.ok() { "pass" } else { "FAIL" });
            }
            if !report.ok() {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Run => run(cfg).await,
        Cmd::Event { action } => match action {
            EventAction::Deploy { entity, note } => {
                record_deploy(&cfg, &entity, note.as_deref()).await
            }
        },
        Cmd::Token { action } => token_cmd(&cfg, action),
        // Answered above, before the config loads.
        Cmd::SchemaVersion | Cmd::Relay { .. } | Cmd::UnitCapture { .. } => Ok(()),
        // Answered above, right after the config loads.
        Cmd::Config { .. } => Ok(()),
        // Answered above, right after the config loads.
        Cmd::Backup { .. }
        | Cmd::Restore { .. }
        | Cmd::RenameEntity { .. }
        | Cmd::ForgetEntity { .. } => Ok(()),
    }
}

/// the config file in force — `--config`, else the first that
/// exists of $XDG_CONFIG_HOME/curlew/curlew.toml (XDG_CONFIG_HOME unset or
/// empty means $HOME/.config) and /etc/curlew/curlew.toml.
fn config_path(explicit: Option<&PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.clone());
    }
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    // With neither variable set there is no XDG path; never fall back to a
    // path relative to the working directory.
    let xdg_path = xdg.map(|d| d.join("curlew").join("curlew.toml"));
    if let Some(p) = xdg_path.as_ref().filter(|p| p.is_file()) {
        return Ok(p.clone());
    }
    const ETC: &str = "/etc/curlew/curlew.toml";
    if std::path::Path::new(ETC).is_file() {
        return Ok(PathBuf::from(ETC));
    }
    match xdg_path {
        Some(p) => anyhow::bail!(
            "no config: pass --config, or create {} or {ETC}",
            p.display()
        ),
        None => anyhow::bail!("no config: pass --config, or create {ETC}"),
    }
}

/// record a deploy tick. With `public_url` set this is a
/// client of the running server's `POST /events/deploy`; otherwise (or if
/// the server is unreachable) the tick goes straight into the local JSONL.
async fn record_deploy(cfg: &Config, entity: &str, note: Option<&str>) -> anyhow::Result<()> {
    let entity = entity.trim();
    if entity.is_empty()
        || entity.len() > 128
        || !entity
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!("invalid entity name: {entity:?}");
    }
    poller::report_deploy(cfg, entity, note.unwrap_or("")).await
}

/// `[ui] theme_dir`'s kit; `config check` and `run` refuse one they can't read and have no fallback for.
fn load_kit(cfg: &Config) -> anyhow::Result<Option<theme::KitSource>> {
    let ui = &cfg.ui;
    ui.theme_dir
        .as_deref()
        .map(|d| theme::KitSource::start(d, &ui.theme_names, ui.theme_fallback.as_deref()))
        .transpose()
}

async fn run(cfg: Arc<Config>) -> anyhow::Result<()> {
    let kit = load_kit(&cfg)?;
    // systemd stops Curlew with SIGTERM; taken first so one sent
    // during start-up still ends in the checkpoint below.
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // the port first, so a second `curlew run` on the live config
    // stops on EADDRINUSE before it touches the db, outbox or sockets.
    let listener = tokio::net::TcpListener::bind(&cfg.bind).await?;
    std::fs::create_dir_all(&cfg.data_dir)?;
    let db = Arc::new(db::Db::open(&cfg.data_dir.join("curlew.db"))?);
    for s in pins::HOST_SUGGESTIONS {
        match db.refresh_pins(s.key, s.title, s.unit, s.expr) {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                pins = n,
                suggestion = s.key,
                "pinned charts brought up to date"
            ),
            Err(e) => tracing::warn!(error = %e, "pinned charts not refreshed"),
        }
    }

    // the running service owns token management; the
    // store only needs the db, so the socket comes up before the first
    // discovery/poll pass — `curlew token` right after a restart
    // must not fail. A bind failure (e.g. a configured /run/curlew missing) only logs.
    let (a, acfg) = (db.clone(), cfg.clone());
    tokio::spawn(async move { agents::serve_admin(a, acfg).await });

    let discovery = Arc::new(discover::Discovery::new(&cfg, db.clone()));

    // Initial discovery pass; failure is non-fatal (backends may still be booting).
    match discovery.refresh().await {
        Ok(entities) => tracing::info!(count = entities.len(), "initial discovery"),
        Err(e) => tracing::warn!(error = %e, "initial discovery failed; will retry"),
    }

    let cache = Arc::new(crate::cache::Cache::new());
    let pushover = Arc::new(pushover::Pushover::new(cfg.clone(), db.clone()));
    let poller = Arc::new(poller::Poller::new(
        cfg.clone(),
        db.clone(),
        discovery,
        cache.clone(),
        pushover.clone(),
    ));

    // First pass immediately so the UI has something on first paint.
    match poller.pass().await {
        Ok(_) => tracing::info!("initial poll pass complete"),
        Err(e) => tracing::warn!(error = %e, "initial poll pass failed"),
    }

    let p = poller.clone();
    tokio::spawn(async move { p.run().await });

    // Self-watchdog: pages when the pass loop itself stalls.
    let w = poller.clone();
    tokio::spawn(async move { w.run_watchdog().await });

    let state = web::AppState::new(cfg.clone(), db.clone(), cache, pushover).with_kit(kit);
    let app = state.clone().app();

    tracing::info!(
        bind = %cfg.bind,
        poll_secs = cfg.poll.cadence.secs(),
        "curlew starting"
    );
    // bound after `bind` (above), so a second `curlew run` stops on
    // EADDRINUSE before it can unlink the live service's socket.
    if let Some(s) = &cfg.sign_in {
        match bind_sign_in(&s.socket) {
            Ok(l) => {
                tracing::info!(socket = %s.socket.display(), "sign-in socket listening");
                let app = state.on_sign_in().app();
                tokio::spawn(async move {
                    if let Err(e) = axum::serve(l, app).await {
                        tracing::error!(error = %e, "sign-in socket stopped");
                    }
                });
            }
            Err(e) => tracing::error!(
                socket = %s.socket.display(),
                error = %e,
                "sign-in socket unavailable; the UI's writes are refused until a restart"
            ),
        }
    }
    // carry the TCP peer address into each request so the
    // token-ack deep link can be limited to the LAN/tailnet.
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    );
    tokio::select! {
        r = serve.into_future() => r?,
        _ = term.recv() => tracing::info!("SIGTERM: stopping"),
    }
    let _held = db.checkpoint()?;
    std::process::exit(0)
}

/// only a stale socket is unlinked, never a mistyped path's file.
/// The folder's setgid gives the socket nginx's group; 0660 lets it connect.
fn bind_sign_in(path: &std::path::Path) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        std::fs::remove_file(path)?;
    }
    let l = tokio::net::UnixListener::bind(path)?;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660)) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(l)
}

// `curlew token` — a thin client over the admin
// socket. Output: add/rotate print the token ONCE, then the exact
// `claude mcp add` line; list prints an aligned table (never a token or a
// hash); revoke prints what was revoked, or exits 1 when nothing matched.

fn token_cmd(cfg: &Config, action: TokenAction) -> anyhow::Result<()> {
    let (op, req) = match &action {
        TokenAction::Add {
            name,
            expires,
            budget,
            note,
            entities,
        } => (
            "add",
            serde_json::json!({
                "op": "add",
                "name": name,
                "expires": expires,
                "budget": budget,
                "note": note,
                "entities": entities,
            }),
        ),
        TokenAction::List => ("list", serde_json::json!({ "op": "list" })),
        TokenAction::Revoke { target } => (
            "revoke",
            serde_json::json!({ "op": "revoke", "target": target }),
        ),
        TokenAction::Rotate {
            name,
            grace,
            expires,
            budget,
            note,
            entities,
        } => (
            "rotate",
            serde_json::json!({
                "op": "rotate",
                "name": name,
                "grace": grace,
                "expires": expires,
                "budget": budget,
                "note": note,
                "entities": (!entities.is_empty()).then_some(entities),
            }),
        ),
    };
    let resp = agents::admin_request(&cfg.admin_socket(), &req)?;
    if resp.get("ok") != Some(&serde_json::Value::Bool(true)) {
        let e = resp
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        eprintln!("{op}: {e}");
        std::process::exit(1);
    }
    match action {
        TokenAction::Add { .. } | TokenAction::Rotate { .. } => {
            let token = resp.get("token").and_then(|v| v.as_str()).unwrap_or("");
            println!("{token}");
            println!("  (shown once — the store keeps only its hash)");
            let reads = resp.get("entities").and_then(|v| v.as_str()).unwrap_or("");
            println!(
                "  reads: {}",
                if reads.is_empty() {
                    "every host's status row only"
                } else {
                    reads
                }
            );
            println!("{}", mcp_add_line(cfg, token));
        }
        TokenAction::List => {
            let rows: Vec<&serde_json::Value> = resp
                .get("tokens")
                .and_then(|t| t.as_array())
                .map(|a| a.iter().collect())
                .unwrap_or_default();
            let mut cols = vec![vec![
                "NAME",
                "PREFIX",
                "CREATED",
                "LAST USED",
                "EXPIRES",
                "CALLS 24h",
                "STATUS",
                "ENTITIES",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()];
            for r in &rows {
                let g = |k: &str| r.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
                let expires = match r.get("expires_at").and_then(|v| v.as_i64()) {
                    None | Some(0) => "never".to_string(),
                    Some(ts) => ts_date(ts),
                };
                cols.push(vec![
                    g("name"),
                    g("prefix"),
                    ts_date(r.get("created_at").and_then(|v| v.as_i64()).unwrap_or(0)),
                    ts_age(r.get("last_used_at").and_then(|v| v.as_i64())),
                    expires,
                    r.get("calls_24h")
                        .and_then(|v| v.as_i64())
                        .map(|n| n.to_string())
                        .unwrap_or_default(),
                    g("status"),
                    g("entities"),
                ]);
            }
            let widths = (0..8)
                .map(|i| cols.iter().map(|c| c[i].len()).max().unwrap_or(0))
                .collect::<Vec<_>>();
            for row in &cols {
                let mut line = String::new();
                for (i, cell) in row.iter().enumerate() {
                    if i + 1 < row.len() {
                        line.push_str(&format!("{cell:<width$}  ", width = widths[i]));
                    } else {
                        line.push_str(cell);
                    }
                }
                println!("{line}");
            }
        }
        TokenAction::Revoke { target, .. } => {
            let revoked: Vec<&serde_json::Value> = resp
                .get("revoked")
                .and_then(|t| t.as_array())
                .map(|a| a.iter().collect())
                .unwrap_or_default();
            if revoked.is_empty() {
                println!("no active token matches {target}");
                std::process::exit(1);
            }
            for r in revoked {
                println!(
                    "revoked {} ({})",
                    r.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    r.get("prefix").and_then(|v| v.as_str()).unwrap_or("")
                );
            }
        }
    }
    Ok(())
}

/// The exact line to hand the agent (AGENTIF §4.4). Tokens are shown once;
/// this line repeats the token on purpose. It uses the agent-facing base URL
/// (LAN address, or the top-level public_url behind it); the localhost
/// fallback is only for when both are empty.
fn mcp_add_line(cfg: &Config, token: &str) -> String {
    let base = if cfg.agent_base_url().is_empty() {
        "http://localhost:19080"
    } else {
        cfg.agent_base_url()
    };
    format!(
        "claude mcp add --transport http curlew {base}/mcp --header \"Authorization: Bearer {token}\""
    )
}

/// Unix seconds → "YYYY-MM-DD" (UTC; the display tz stays a UI concern).
fn ts_date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "-".into())
}

/// Unix seconds → "2 min ago" / "12 days ago" / "never".
fn ts_age(ts: Option<i64>) -> String {
    let Some(ts) = ts else { return "never".into() };
    let d = chrono::Utc::now().timestamp().saturating_sub(ts);
    if d < 60 {
        "just now".into()
    } else if d < 3600 {
        format!("{} min ago", d / 60)
    } else if d < 86400 {
        format!("{} h ago", d / 3600)
    } else {
        format!("{} d ago", d / 86400)
    }
}

#[cfg(test)]
mod mcp_add_line_tests {
    use super::*;

    #[test]
    fn mcp_add_line_prefers_agents_public_url() {
        let mut cfg = Config {
            public_url: "http://10.0.0.20:8080".into(),
            ..Default::default()
        };
        cfg.agents.public_url = "http://web1:8787/".into();
        let line = mcp_add_line(&cfg, "tok-1");
        assert!(
            line.starts_with("claude mcp add --transport http curlew http://web1:8787/mcp"),
            "{line}"
        );
        assert!(line.contains("Bearer tok-1"), "{line}");
    }

    #[test]
    fn mcp_add_line_falls_back_to_public_url_then_localhost() {
        let cfg = Config {
            public_url: "http://10.0.0.20:8080".into(),
            ..Default::default()
        };
        assert!(
            mcp_add_line(&cfg, "t").contains("http://10.0.0.20:8080/mcp"),
            "{}",
            mcp_add_line(&cfg, "t")
        );
        assert!(
            mcp_add_line(&Config::default(), "t").contains("http://localhost:19080/mcp"),
            "both empty = localhost"
        );
    }
}
