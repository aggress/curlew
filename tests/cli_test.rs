// The curlew binary itself, run as a deploy would run it (CARGO_BIN_EXE_curlew).
#[path = "common/doctor_mods.rs"]
mod doctor_mods;
#[path = "common/tmp.rs"]
mod tmp;
use doctor_mods::doctor_with_modules;

const LATEST: i64 = 9; // last step in db::MIGRATIONS

// answered before the config loads, so it works with no curlew.toml
// in sight and prints the schema step as one integer.
#[test]
fn schema_version_needs_no_config() {
    let dir = tmp::TmpDir::new("cli-schema");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_curlew"))
        .arg("schema-version")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{LATEST}\n"));
    // Opens no database: nothing is created where it ran.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

// --version names the build: release, commit and schema step.
#[test]
fn version_carries_release_commit_and_schema() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_curlew"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    let v = String::from_utf8_lossy(&out.stdout);
    assert!(v.starts_with("curlew release="), "{v}");
    assert!(v.contains(" commit="), "{v}");
    assert!(v.trim_end().ends_with(&format!(" schema={LATEST}")), "{v}");
}

// --modules-dir reaches the load, so a clashing module is a load
// error naming its file, and a valid one loads.
#[test]
fn doctor_modules_dir_loads_and_a_clash_names_the_file() {
    let m = "[module]\nservice = \"svc\"\n";
    let (code, out, err) = doctor_with_modules(&[("a.toml", m), ("b.toml", m)]);
    assert_eq!(code, 1, "{out}{err}");
    assert!(err.contains("Error:") && err.contains("b.toml"), "{err}");
    let (_, out, err) = doctor_with_modules(&[("a.toml", m)]);
    assert!(!err.contains("Error:"), "{err}");
    assert!(out.contains("module svc (file a.toml)"), "{out}");
}

const MINIMAL_CONFIG: &str = "[backends]\nmetrics = \"http://127.0.0.1:9\"\n";

/// Runs `curlew [-c <cfg>] config check` from `dir` with HOME and
/// XDG_CONFIG_HOME (unset when `None`) pointed at temp dirs.
fn config_check(
    dir: &std::path::Path,
    cfg: Option<&std::path::Path>,
    home: &std::path::Path,
    xdg: Option<&std::path::Path>,
) -> (i32, String, String) {
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_curlew"));
    if let Some(p) = cfg {
        c.arg("-c").arg(p);
    }
    c.arg("config")
        .arg("check")
        .current_dir(dir)
        .env("HOME", home)
        .env_remove("CURLEW_DATA_DIR");
    match xdg {
        Some(x) => c.env("XDG_CONFIG_HOME", x),
        None => c.env_remove("XDG_CONFIG_HOME"),
    };
    let out = c.output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

// config check loads the config, rules and modules, prints the path,
// exits 0, and opens no database (nothing is created where it ran).
#[test]
fn config_check_valid_config_prints_path_and_exits_zero() {
    let dir = tmp::TmpDir::new("cli-cfg-ok");
    std::fs::write(dir.join("curlew.toml"), MINIMAL_CONFIG).unwrap();
    let (code, out, err) = config_check(
        dir.path(),
        Some(&dir.join("curlew.toml")),
        dir.path(),
        Some(dir.path()),
    );
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(
        out,
        format!("config ok: {}\n", dir.join("curlew.toml").display())
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

// a TOML syntax error is a non-zero exit that names the file.
#[test]
fn config_check_syntax_error_names_the_file() {
    let dir = tmp::TmpDir::new("cli-cfg-bad");
    let file = dir.join("curlew-bad.toml");
    std::fs::write(&file, "[backends]\nmetrics =\n").unwrap();
    let (code, out, err) = config_check(dir.path(), Some(&file), dir.path(), Some(dir.path()));
    assert_ne!(code, 0, "{out}");
    assert!(
        err.contains("Error:") && err.contains("curlew-bad.toml"),
        "{err}"
    );
}

// with no --config, the XDG location ($XDG_CONFIG_HOME/curlew/
// curlew.toml) is found.
#[test]
fn config_check_finds_xdg_config_without_flag() {
    let home = tmp::TmpDir::new("cli-cfg-xdg-home");
    let xdg = tmp::TmpDir::new("cli-cfg-xdg");
    let file = xdg.join("curlew/curlew.toml");
    std::fs::create_dir_all(xdg.join("curlew")).unwrap();
    std::fs::write(&file, MINIMAL_CONFIG).unwrap();
    let (code, out, err) = config_check(home.path(), None, home.path(), Some(xdg.path()));
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(out, format!("config ok: {}\n", file.display()));
}

// XDG_CONFIG_HOME unset means $HOME/.config.
#[test]
fn config_check_falls_back_to_home_dot_config() {
    let home = tmp::TmpDir::new("cli-cfg-home");
    let file = home.join(".config/curlew/curlew.toml");
    std::fs::create_dir_all(home.join(".config/curlew")).unwrap();
    std::fs::write(&file, MINIMAL_CONFIG).unwrap();
    let (code, out, err) = config_check(home.path(), None, home.path(), None);
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(out, format!("config ok: {}\n", file.display()));
}

// no --config and no config in either place = "no config" naming
// both; a curlew.toml in the working directory is not used. Unrunnable on a
// machine that has /etc/curlew/curlew.toml.
#[test]
fn config_check_without_any_config_fails() {
    if std::path::Path::new("/etc/curlew/curlew.toml").exists() {
        return;
    }
    let home = tmp::TmpDir::new("cli-cfg-none-home");
    let xdg = tmp::TmpDir::new("cli-cfg-none-xdg");
    std::fs::write(home.join("curlew.toml"), MINIMAL_CONFIG).unwrap();
    let (code, out, err) = config_check(home.path(), None, home.path(), Some(xdg.path()));
    assert_ne!(code, 0, "{out}");
    assert!(err.contains("no config: pass --config"), "{err}");
    assert!(
        err.contains(xdg.path().display().to_string().as_str()),
        "{err}"
    );
}

// SIGTERM (systemd's stop) ends in a WAL checkpoint and a clean exit,
// so curlew.db alone holds everything; before, the kill left recent commits
// in curlew.db-wal, and a copy of the database file alone lost them.
#[test]
fn sigterm_folds_the_wal_into_the_database() {
    let dir = tmp::TmpDir::new("cli-sigterm");
    let cfg = dir.join("curlew.toml");
    std::fs::write(
        &cfg,
        format!(
            "bind = \"127.0.0.1:0\"\ndata_dir = {:?}\n{MINIMAL_CONFIG}",
            dir.path().display().to_string()
        ),
    )
    .unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_curlew"))
        .arg("-c")
        .arg(&cfg)
        .arg("run")
        .spawn()
        .unwrap();
    let wal = dir.join("curlew.db-wal");
    let wal_len = || std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while wal_len() == 0 {
        assert!(std::time::Instant::now() < deadline, "no WAL writes");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let kill = std::process::Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            panic!("still running 20 s after SIGTERM");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    assert_eq!(wal_len(), 0);
}

// a second `curlew run` on a live config stops on the taken port
// before it creates the database or unlinks the admin socket.
#[test]
fn run_on_a_taken_port_touches_nothing() {
    let dir = tmp::TmpDir::new("cli-port-taken");
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    // The live admin socket, as a plain file: serve_admin unlinks whatever is
    // there, and a deep build TMPDIR puts a real socket's path past SUN_LEN.
    let sock = dir.join("admin.sock");
    std::fs::write(&sock, "").unwrap();
    let cfg = dir.join("curlew.toml");
    std::fs::write(
        &cfg,
        format!(
            "bind = \"{}\"\ndata_dir = {:?}\n{MINIMAL_CONFIG}",
            taken.local_addr().unwrap(),
            dir.path().display().to_string()
        ),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_curlew"))
        .arg("-c")
        .arg(&cfg)
        .arg("run")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("Address already in use"), "{err}");
    assert!(
        !dir.join("curlew.db").exists(),
        "the database was created: {err}"
    );
    assert!(sock.exists(), "the live admin socket was unlinked: {err}");
}

// rename-entity never creates a database where it was pointed wrongly.
#[test]
fn rename_and_forget_entity_refuse_a_missing_database() {
    let dir = tmp::TmpDir::new("cli-rename");
    let cfg = dir.join("curlew.toml");
    std::fs::write(
        &cfg,
        format!(
            "data_dir = {:?}\n{MINIMAL_CONFIG}",
            dir.join("data").display().to_string()
        ),
    )
    .unwrap();
    for args in [
        &["rename-entity", "web1", "mon1"][..],
        &["forget-entity", "web1"],
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_curlew"))
            .args(["-c", cfg.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains("no database at"), "{err}");
        assert!(!dir.join("data").join("curlew.db").exists());
    }
}
