//! An optional theme kit, read once at start from `[ui] theme_dir` and served under /theme/: kit.css,
//! kit-theme.js (run before paint), kit.js, and the fonts/*.woff2 and birds/*.svg that kit.css names. The
//! deploy pins the kit's files; a missing kit.css, kit-theme.js or kit.js refuses the start, naming it.

use anyhow::anyhow;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub struct Kit {
    pub css: Vec<u8>,
    pub theme_js: Vec<u8>,
    pub js: Vec<u8>,
    pub fonts: BTreeMap<String, Vec<u8>>,
    pub birds: BTreeMap<String, Vec<u8>>,
    /// The first 16 hex of a sha256 over every file served: the kit URLs' `?v=`.
    pub version: String,
}

impl Kit {
    pub fn load(dir: &Path) -> anyhow::Result<Kit> {
        let read = |name: &str| {
            std::fs::read(dir.join(name))
                .map_err(|e| anyhow!("[ui] theme_dir {}: {name}: {e}", dir.display()))
        };
        let files = |sub: &str, ext: &str| -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
            let mut out = BTreeMap::new();
            let Ok(entries) = std::fs::read_dir(dir.join(sub)) else {
                return Ok(out);
            };
            for e in entries {
                let name = e?.file_name().to_string_lossy().into_owned();
                if name.ends_with(ext) {
                    out.insert(name.clone(), read(&format!("{sub}/{name}"))?);
                }
            }
            Ok(out)
        };
        let (css, theme_js, js) = (read("kit.css")?, read("kit-theme.js")?, read("kit.js")?);
        let (fonts, birds) = (files("fonts", ".woff2")?, files("birds", ".svg")?);
        let mut h = Sha256::new();
        for (name, bytes) in [
            ("kit.css", &css),
            ("kit-theme.js", &theme_js),
            ("kit.js", &js),
        ]
        .into_iter()
        .chain(fonts.iter().map(|(n, b)| (n.as_str(), b)))
        .chain(birds.iter().map(|(n, b)| (n.as_str(), b)))
        {
            h.update(name.as_bytes());
            h.update(Sha256::digest(bytes));
        }
        Ok(Kit {
            css,
            theme_js,
            js,
            fonts,
            birds,
            version: hex::encode(&h.finalize()[..8]),
        })
    }
}
