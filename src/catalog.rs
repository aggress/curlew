/// A curated panel spec. Views are *not* inferred from metric names; they
/// are driven by this catalog (see docs/DESIGN.md). Each spec binds a
/// PromQL expression, a display unit, an optional objective threshold, and
/// the entity kind it applies to.
#[derive(Debug, Clone)]
pub struct PanelSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub unit: &'static str,
    pub kind: EntityKind,
    /// PromQL expression. `{entity}` is substituted with the entity name.
    pub expr: &'static str,
    /// Optional objective threshold line.
    pub threshold: Option<f64>,
    pub threshold_label: Option<&'static str>,
    /// Tone when current value exceeds `warn_at` / `bad_at`.
    pub warn_at: Option<f64>,
    pub bad_at: Option<f64>,
    /// Lower-is-better (cpu) vs higher-is-better (none yet).
    pub lower_is_better: bool,
    /// the metric this panel is about (a base name; a histogram's
    /// series are its `_bucket`/`_sum`/`_count` suffixes). None = no
    /// cross-check against /api/v1/metadata.
    pub metric: Option<&'static str>,
    /// the metric type the catalog expects the backend to report.
    pub metric_type: Option<MetricType>,
    /// the label the panel is dimensioned by; the poller
    /// splits its series per label value into top-N lines + "other".
    pub top_n_by: Option<&'static str>,
    /// how many label values get their own line (default 8); the
    /// rest are summed into the "other" line.
    pub top_n: usize,
    /// The headline is the largest line, not their sum (a % per filesystem).
    pub top_n_max: bool,
    /// the entity page draws each line as its own card (a drive each).
    pub split: bool,
    /// the panel's "which one" — an instant query returning the
    /// deciding series with its labels, the label name to read, and the word
    /// the poller puts in the title ("disk used (fullest: /var)").
    pub which: Option<(&'static str, &'static str, &'static str)>,
}

/// the Prometheus type a panel's metric should have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricType {
    Counter,
    Gauge,
    Histogram,
}

impl MetricType {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "counter" => Some(Self::Counter),
            "gauge" => Some(Self::Gauge),
            "histogram" => Some(Self::Histogram),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    Host,
    Service,
}

impl EntityKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "host" => Some(Self::Host),
            "service" => Some(Self::Service),
            _ => None,
        }
    }
}

/// the default catalog is a TOML file compiled into the
/// binary; a deployment overrides it by id (`[catalog] path`).
pub const DEFAULT_TOML: &str = include_str!("../assets/catalog.toml");

/// One `[[panel]]` of a catalog file. In an override file only `id` is
/// required: the fields given replace the default's, `enabled = false`
/// removes the panel, and an unknown id adds one (then every field that has
/// no default must be given).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PanelToml {
    id: String,
    title: Option<String>,
    unit: Option<String>,
    kind: Option<String>,
    expr: Option<String>,
    threshold: Option<f64>,
    threshold_label: Option<String>,
    warn_at: Option<f64>,
    bad_at: Option<f64>,
    lower_is_better: Option<bool>,
    /// the metric this panel is about (cross-checked against the
    /// backend's /api/v1/metadata type).
    metric: Option<String>,
    /// expected metric type ("counter" | "gauge" | "histogram");
    /// any other value is a load error, like a bad kind.
    #[serde(rename = "type")]
    r#type: Option<String>,
    /// Mapping set this panel belongs to (e.g. "semconv", "obi"); a panel
    /// with a set other than `[catalog] mapping` is dropped. None = always.
    mapping: Option<String>,
    enabled: Option<bool>,
    /// the label the panel is dimensioned by (valid label name;
    /// any other value is a load error, like a bad kind).
    top_n_by: Option<String>,
    /// how many label values get their own line (default 8).
    top_n: Option<usize>,
    /// one card per line on the entity page; needs `top_n_by`.
    split: Option<bool>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogToml {
    #[serde(default)]
    panel: Vec<PanelToml>,
}

/// The catalog's strings live for the process (like the old static
/// catalog), so PanelSpec keeps `&'static str` fields.
fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn to_spec(p: &PanelToml) -> anyhow::Result<PanelSpec> {
    let need = |f: &Option<String>, name: &str| {
        f.clone()
            .ok_or_else(|| anyhow::anyhow!("catalog panel {:?}: missing `{name}`", p.id))
    };
    let kind = need(&p.kind, "kind")?;
    let metric_type = match p.r#type.as_deref() {
        None => None,
        Some(t) => Some(MetricType::parse(t).ok_or_else(|| {
            anyhow::anyhow!(
                "catalog panel {:?}: type must be counter, gauge or histogram",
                p.id
            )
        })?),
    };
    let top_n_by = match &p.top_n_by {
        None => None,
        Some(l) if valid_label_name(l) => Some(leak(l.clone())),
        Some(l) => {
            return Err(anyhow::anyhow!(
                "catalog panel {:?}: top_n_by {:?} is not a valid label name",
                p.id,
                l
            ))
        }
    };
    let top_n = p.top_n.unwrap_or(8);
    if top_n == 0 {
        return Err(anyhow::anyhow!(
            "catalog panel {:?}: top_n must be at least 1",
            p.id
        ));
    }
    let split = p.split.unwrap_or(false);
    if split && top_n_by.is_none() {
        return Err(anyhow::anyhow!(
            "catalog panel {:?}: split needs top_n_by",
            p.id
        ));
    }
    Ok(PanelSpec {
        id: leak(p.id.clone()),
        title: leak(need(&p.title, "title")?),
        unit: leak(p.unit.clone().unwrap_or_default()),
        kind: EntityKind::parse(&kind).ok_or_else(|| {
            anyhow::anyhow!("catalog panel {:?}: kind must be host or service", p.id)
        })?,
        expr: leak(need(&p.expr, "expr")?),
        threshold: p.threshold,
        threshold_label: p.threshold_label.clone().map(leak),
        warn_at: p.warn_at,
        bad_at: p.bad_at,
        lower_is_better: p.lower_is_better.unwrap_or(true),
        metric: p.metric.clone().map(leak),
        metric_type,
        top_n_by,
        top_n,
        top_n_max: false,
        split,
        which: None,
    })
}

/// a valid Prometheus label name (what `top_n_by` must be).
fn valid_label_name(s: &str) -> bool {
    let mut c = s.chars();
    match c.next() {
        Some(f) if f.is_ascii_alphabetic() || f == '_' => {
            c.all(|x| x.is_ascii_alphanumeric() || x == '_')
        }
        _ => false,
    }
}

/// Parse the default catalog and merge an override onto it by id.
pub fn build(override_toml: Option<&str>, mapping: &str) -> anyhow::Result<Vec<PanelSpec>> {
    let base: CatalogToml = toml::from_str(DEFAULT_TOML)?;
    let mut panels: Vec<PanelToml> = base.panel;
    if let Some(text) = override_toml {
        let over: CatalogToml =
            toml::from_str(text).map_err(|e| anyhow::anyhow!("catalog override: {e}"))?;
        for o in over.panel {
            match panels.iter_mut().find(|p| p.id == o.id) {
                Some(p) => {
                    macro_rules! take {
                        ($($f:ident),*) => { $( if o.$f.is_some() { p.$f = o.$f.clone(); } )* };
                    }
                    take!(
                        title,
                        unit,
                        kind,
                        expr,
                        threshold,
                        threshold_label,
                        warn_at,
                        bad_at,
                        lower_is_better,
                        metric,
                        r#type,
                        mapping,
                        enabled,
                        top_n_by,
                        top_n,
                        split
                    );
                }
                None => panels.push(o),
            }
        }
    }
    panels
        .iter()
        .filter(|p| p.enabled != Some(false))
        .filter(|p| p.mapping.as_deref().is_none_or(|m| m == mapping))
        .map(to_spec)
        .collect()
}

/// the catalog in force, set once at boot from the config (default +
/// override); the embedded default until then (tests).
static CURRENT: std::sync::OnceLock<Vec<PanelSpec>> = std::sync::OnceLock::new();

pub fn set_current(panels: Vec<PanelSpec>) {
    let _ = CURRENT.set(panels);
}

impl PanelSpec {
    pub fn render_expr(&self, entity: &str) -> String {
        render(self.expr, entity)
    }
}

/// Render an `{entity}`-templated expression: `{host_match}` is the
/// host selector — `host="x"` when `[discovery] host_label` is set, else
/// `instance=~"x:[0-9]+"` — and `{temp_chips}` the CPU chip regex.
pub fn render(expr: &str, entity: &str) -> String {
    let mut e = expr.to_string();
    if e.contains("{host_match}") {
        let m = match host_label() {
            Some(l) => format!("{l}=\"{{entity}}\""),
            None => "instance=~\"{entity}:[0-9]+\"".to_string(),
        };
        e = e.replace("{host_match}", &m);
    }
    if e.contains("{temp_chips}") {
        e = e.replace("{temp_chips}", &temp_chips_regex());
    }
    e.replace("{entity}", entity)
}

/// the label that names a host (e.g. `host`), set once at boot from
/// `[discovery] host_label`; None = hosts are named by their instance.
static HOST_LABEL: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

pub fn set_host_label(label: Option<&str>) {
    let _ = HOST_LABEL.set(label.map(str::to_string));
}

pub fn host_label() -> Option<String> {
    HOST_LABEL.get().cloned().flatten()
}

/// the CPU temperature chips, set once at boot from
/// `[discovery] temp_chips`; the default list until then (tests).
static TEMP_CHIPS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

pub fn set_temp_chips(chips: &[String]) {
    let _ = TEMP_CHIPS.set(chips.to_vec());
}

/// The chips as a PromQL regex alternation, escaped for a quoted string.
pub fn temp_chips_regex() -> String {
    let chips = TEMP_CHIPS
        .get()
        .cloned()
        .unwrap_or_else(crate::config::default_temp_chips);
    chips
        .iter()
        .map(|c| regex::escape(c).replace('\\', "\\\\"))
        .collect::<Vec<_>>()
        .join("|")
}

/// Map a current value to a tone class using the spec's warn/bad bounds.
pub fn tone_for(spec: &PanelSpec, value: Option<f64>) -> String {
    let Some(v) = value else { return String::new() };
    if !v.is_finite() {
        return String::new();
    }
    if let Some(bad) = spec.bad_at {
        let over = if spec.lower_is_better {
            v > bad
        } else {
            v < bad
        };
        if over {
            return "bad".into();
        }
    }
    if let Some(warn) = spec.warn_at {
        let over = if spec.lower_is_better {
            v > warn
        } else {
            v < warn
        };
        if over {
            return "warn".into();
        }
    }
    String::new()
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub panels: Vec<PanelSpec>,
}

impl Catalog {
    /// The embedded default catalog (a compile-time asset; its parse is
    /// covered by tests, so failure here is a build bug, not a runtime one).
    pub fn default_catalog() -> Self {
        Self {
            panels: build(None, "semconv").expect("embedded assets/catalog.toml is valid"),
        }
    }

    /// The catalog in force: the boot-time merge when set, else the default.
    pub fn current() -> Self {
        match CURRENT.get() {
            Some(p) => Self { panels: p.clone() },
            None => Self::default_catalog(),
        }
    }

    pub fn panels_for(&self, kind: EntityKind) -> Vec<&PanelSpec> {
        self.panels.iter().filter(|p| p.kind == kind).collect()
    }

    /// Index by id for direct lookup.
    #[allow(dead_code)] // used by tests and by the snapshots
    pub fn by_id(&self, id: &str) -> Option<&PanelSpec> {
        self.panels.iter().find(|p| p.id == id)
    }
}

impl Default for Catalog {
    fn default() -> Self {
        Self::default_catalog()
    }
}
