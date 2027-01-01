// per-test temp dir that removes itself on drop — even when the
// test panics. /tmp on the shared dev box is a small tmpfs, so tests must
// not litter it. Include with `#[path = "common/tmp.rs"] mod tmp;`; the
// directory is /tmp/curlew-test-<tag>-<pid>-<seq>.
static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct TmpDir(std::path::PathBuf);

impl TmpDir {
    /// A fresh unique directory, created. Panics on failure — fine in tests.
    pub fn new(tag: &str) -> Self {
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "curlew-test-{}-{}-{}",
            tag,
            std::process::id(),
            seq
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    #[allow(dead_code)] // shared helper; not every crate uses every fn
    pub fn path(&self) -> &std::path::Path {
        &self.0
    }

    pub fn join(&self, p: &str) -> std::path::PathBuf {
        self.0.join(p)
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
