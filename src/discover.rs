use std::collections::BTreeSet;

use crate::config::Config;
use crate::db::Db;
use crate::prom::PromClient;

/// Entity discovery from the metrics backend (the only viable source:
/// Curlew owns no registry). Refreshes the set of services and hosts from
/// /api/v1/series label sets and persists them to SQLite with first/last-
/// seen stamps.
pub struct Discovery {
    prom: PromClient,
    db: std::sync::Arc<Db>,
    cfg: crate::config::DiscoveryConfig,
    /// (service, host, unit globs) of units-only services.
    units_only: Vec<(String, String, Vec<String>)>,
    /// IP instance head -> short hostname from node_uname_info.
    uname: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // consumed structurally; poller reads DB entities
pub struct EntityView {
    pub name: String,
    pub kind: String,
    pub host: Option<String>,
    pub desc: String,
    pub status: String,
}

impl Discovery {
    pub fn new(cfg: &Config, db: std::sync::Arc<Db>) -> Self {
        let prom = PromClient::new(&cfg.backends.metrics, cfg.backends.metrics_auth.clone());
        Self {
            prom,
            db,
            cfg: cfg.discovery.clone(),
            units_only: cfg
                .services
                .iter()
                .filter_map(|s| {
                    Some((
                        s.name.clone(),
                        s.host.clone()?,
                        s.units.as_ref()?.r#match.clone(),
                    ))
                })
                .collect(),
            uname: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// One discovery pass. Returns the entity views that are now known.
    pub async fn refresh(&self) -> anyhow::Result<Vec<EntityView>> {
        let now = chrono::Utc::now().timestamp();
        // Discovery is time-bounded to [now - stale_grace, now]. The window
        // is enforced with /api/v1/series, which honours start/end exactly;
        // the label-values endpoint's start/end is documented as
        // *approximate*, and a real Prometheus keeps returning values of
        // dropped entities well past the grace (the real-Prometheus job shows it;
        // an entity retired a week ago must not count
        // as seen).
        let start = (now - self.cfg.stale_grace.secs()) as f64;
        let end = now as f64;

        // Services: label sets of every series carrying the service label
        // in the window. Each set's instance gives the owning host, so no
        // per-service follow-up query is needed.
        let svc_sel = format!("{{{}=~\".+\"}}", self.cfg.service_label);
        let svc_sets = self
            .prom
            .series(std::slice::from_ref(&svc_sel), start, end)
            .await
            .map_err(|e| anyhow::anyhow!("series({svc_sel}): {e}"))?;
        let mut services: std::collections::BTreeMap<String, Option<String>> =
            std::collections::BTreeMap::new();
        // every (service, owner) pair, so each host it runs on lists it.
        let mut placed = BTreeSet::new();
        for set in &svc_sets {
            if let (Some(s), Some(i)) = (
                set.get(&self.cfg.service_label),
                set.get(&self.cfg.instance_label),
            ) {
                // a host label on the series names the owning host.
                let owner = match self.cfg.host_label.as_ref().and_then(|l| set.get(l)) {
                    Some(h) => format!("={h}"),
                    None => i.clone(),
                };
                placed.insert((s.clone(), owner.clone()));
                services.entry(s.clone()).or_insert_with(|| Some(owner));
            }
        }

        // a units-only service is seen while one of its
        // matched units reports on its host. A service with series of its
        // own is placed by them; its module's `host` is then a mistake.
        for (svc, host, globs) in &self.units_only {
            if services.contains_key(svc) {
                tracing::warn!(service = %svc, "has series of its own: remove [service] host from its module");
                continue;
            }
            let re = globs
                .iter()
                .map(|g| unit_glob_regex(g))
                .collect::<Vec<_>>()
                .join("|");
            let sel = format!("node_systemd_unit_state{{name=~\"{re}\",state=\"active\"}}");
            // One service's failed query leaves it unseen this pass (stale
            // after the grace), never the rest of discovery.
            let sets = match self
                .prom
                .series(std::slice::from_ref(&sel), start, end)
                .await
            {
                Ok(sets) => sets,
                Err(e) => {
                    tracing::warn!(service = %svc, "series({sel}): {e}");
                    continue;
                }
            };
            let mut on_host = false;
            for set in &sets {
                let h = match self.cfg.host_label.as_ref().and_then(|l| set.get(l)) {
                    Some(h) => h.clone(),
                    None => match set.get(&self.cfg.instance_label) {
                        Some(i) => self.resolve_hostname(instance_head(i)).await,
                        None => continue,
                    },
                };
                on_host |= &h == host;
            }
            if on_host {
                let owner = format!("={host}");
                placed.insert((svc.clone(), owner.clone()));
                services.insert(svc.clone(), Some(owner));
            }
        }

        // Hosts: only the instances of the configured host jobs;
        // a self-scrape or any other job is not a host.
        let mut instances = BTreeSet::new();
        for job in &self.cfg.host_jobs {
            let sel = format!("{{job=\"{job}\"}}");
            let sets = self
                .prom
                .series(std::slice::from_ref(&sel), start, end)
                .await
                .map_err(|e| anyhow::anyhow!("series({sel}): {e}"))?;
            for set in sets {
                // with a host label, the label is the name ("=web1");
                // else the instance, resolved below.
                if let Some(h) = self.cfg.host_label.as_ref().and_then(|l| set.get(l)) {
                    instances.insert(format!("={h}"));
                } else if let Some(i) = set.get(&self.cfg.instance_label) {
                    instances.insert(i.clone());
                }
            }
        }

        // Instance values are host:port; the part before ':' is the host
        // name (identity contract §2.1), resolved through node_uname_info
        // when the instance is an IP.
        let mut hosts = BTreeSet::new();
        for inst in &instances {
            let name = match inst.strip_prefix('=') {
                Some(h) => h.to_string(),
                None => self.resolve_hostname(instance_head(inst)).await,
            };
            if !entity_name_ok(&name) {
                tracing::warn!(host = ?name, "skipped: not a valid entity name");
                continue;
            }
            hosts.insert(name.clone());
            self.db.upsert_entity(&name, "host", None, "", now)?;
        }

        // a label value reaches PromQL as an entity name, so only safe
        // names become entities; and a service named like a host would turn
        // the host into a service (its host alerts would stop).
        let mut known_hosts = hosts.clone();
        known_hosts.extend(
            self.db
                .list_entities()?
                .into_iter()
                .filter(|e| e.kind == "host")
                .map(|e| e.name),
        );
        services.retain(|s, _| {
            let ok = entity_name_ok(s) && !known_hosts.contains(s);
            if !ok {
                tracing::warn!(service = ?s, "skipped: not a valid entity name, or already a host");
            }
            ok
        });
        placed.retain(|(s, _)| services.contains_key(s));
        for (s, inst) in &services {
            // A service's owning host comes from the `instance` on its own
            // series, so "scorer on db1" can render.
            let host = match inst {
                Some(i) => match i.strip_prefix('=') {
                    Some(h) => Some(h.to_string()),
                    None => Some(self.resolve_hostname(instance_head(i)).await),
                },
                None => None,
            };
            let host = host.filter(|h| entity_name_ok(h));
            self.db
                .upsert_entity(s, "service", host.as_deref(), "", now)?;
        }

        for (s, owner) in &placed {
            let host = match owner.strip_prefix('=') {
                Some(h) => h.to_string(),
                None => self.resolve_hostname(instance_head(owner)).await,
            };
            if !entity_name_ok(&host) {
                continue;
            }
            self.db.touch_service_host(s, &host, now)?;
        }

        // Mark entities unseen in this pass as stale after the grace period.
        let seen = hosts
            .iter()
            .chain(services.keys())
            .cloned()
            .collect::<BTreeSet<_>>();
        let stale_after = now - self.cfg.stale_grace.secs();
        for e in self.db.list_entities()? {
            if !seen.contains(&e.name) && e.last_seen < stale_after && e.status != "stale" {
                tracing::info!(entity = %e.name, "marking stale");
                self.db.set_entity_status(&e.name, "stale")?;
            }
        }

        Ok(self
            .db
            .list_entities()?
            .into_iter()
            .map(|e| EntityView {
                name: e.name,
                kind: e.kind,
                host: e.host,
                desc: e.desc,
                status: e.status,
            })
            .collect())
    }

    /// Short hostname for an instance head, with a per-process cache (the
    /// resolution itself is `crate::discover::resolve_hostname`, shared with
    /// doctor).
    async fn resolve_hostname(&self, head: &str) -> String {
        if let Some(n) = self
            .uname
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(head)
        {
            return n.clone();
        }
        let name = resolve_hostname(&self.prom, head).await;
        self.uname
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(head.to_string(), name.clone());
        name
    }
}

/// Short hostname for an instance head: used as-is unless it is an IP, in
/// which case `node_uname_info{nodename}` gives the node's name; the IP is
/// the fallback when the query fails or returns nothing.
pub async fn resolve_hostname(prom: &PromClient, head: &str) -> String {
    if !is_ip(head) {
        return head.to_string();
    }
    let mut name = head.to_string();
    let expr = format!("node_uname_info{{instance=~\"{head}:[0-9]+\"}}");
    let ts = chrono::Utc::now().timestamp() as f64;
    if let Ok(rows) = prom.query(&expr, ts).await {
        if let Some(row) = rows.into_iter().next() {
            if let Some(n) = row.0.get("nodename").filter(|n| !n.is_empty()) {
                name = n.clone();
            }
        }
    }
    name
}

/// a unit-name glob (`*` only) as a PromQL regex string body.
fn unit_glob_regex(glob: &str) -> String {
    glob.split('*')
        .map(|part| {
            part.chars().fold(String::new(), |mut out, c| {
                if !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '@' | ':') {
                    out.push_str("\\\\");
                }
                out.push(c);
                out
            })
        })
        .collect::<Vec<_>>()
        .join(".*")
}

/// the only names an entity may have: `^[A-Za-z0-9_.-]{1,128}$`.
pub fn entity_name_ok(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// "host:port" -> "host" (IPv6 brackets stripped).
pub fn instance_head(instance: &str) -> &str {
    match instance.strip_prefix('[').and_then(|r| r.split_once(']')) {
        Some((h, _)) => h,
        None => instance.split(':').next().unwrap_or(instance),
    }
}

fn is_ip(head: &str) -> bool {
    head.parse::<std::net::IpAddr>().is_ok()
}
