/// Runs `curlew doctor --modules-dir <dir>` against a config with no
/// reachable backend; (exit code, stdout, stderr).
pub fn doctor_with_modules(files: &[(&str, &str)]) -> (i32, String, String) {
    let dir = crate::tmp::TmpDir::new("cli-doctor");
    let mods = dir.join("mods");
    std::fs::create_dir_all(&mods).unwrap();
    for (name, text) in files {
        std::fs::write(mods.join(name), text).unwrap();
    }
    std::fs::write(
        dir.join("curlew.toml"),
        "[backends]\nmetrics = \"http://127.0.0.1:9\"\n",
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_curlew"))
        .arg("-c")
        .arg(dir.join("curlew.toml"))
        .arg("doctor")
        .arg("--modules-dir")
        .arg(&mods)
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}
