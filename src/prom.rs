use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

/// Minimal Prometheus HTTP API client. Curlew only reads; the store is
/// swappable behind this boundary (VictoriaMetrics is API-compatible).
pub struct PromClient {
    http: reqwest::Client,
    base: String,
    auth: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PromError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("bad response: {0}")]
    BadResponse(String),
}

type Result<T> = std::result::Result<T, PromError>;

#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    status: String,
    data: T,
}

#[derive(Debug, Deserialize, Clone)]
#[allow(dead_code)]
struct ValueData {
    #[serde(rename = "resultType")]
    result_type: String,
    result: Vec<ValueResult>,
}

#[derive(Debug, Deserialize, Clone)]
struct ValueResult {
    metric: BTreeMap<String, String>,
    value: ValuePair,
}

#[derive(Debug, Deserialize, Clone)]
struct RangeResult {
    metric: BTreeMap<String, String>,
    values: Vec<ValuePair>,
}

#[derive(Debug, Deserialize, Clone)]
#[allow(dead_code)]
struct RangeData {
    #[serde(rename = "resultType")]
    result_type: String,
    result: Vec<RangeResult>,
}

#[derive(Debug, Deserialize, Clone)]
struct ValuePair {
    ts: f64,
    v: String,
}

/// A single sample: unix-seconds timestamp (fractional allowed) and value.
/// Serializes as a `[ts, v]` pair (uPlot-ready).
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize)]
pub struct Sample {
    pub ts: f64,
    pub v: f64,
}

impl serde::Serialize for Sample {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeTuple;
        let mut t = s.serialize_tuple(2)?;
        t.serialize_element(&self.ts)?;
        t.serialize_element(&self.v)?;
        t.end()
    }
}

/// One labelled series over a time range, sorted by ts.
#[derive(Debug, Clone)]
pub struct Series {
    /// Label set (a panel's series are grouped by one of these).
    pub labels: BTreeMap<String, String>,
    pub values: Vec<Sample>,
}

/// Metadata for a metric name, from /api/v1/metadata (help/type if present).
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct MetricMeta {
    pub r#type: String,
    pub help: String,
}

impl PromClient {
    pub fn new(base: &str, auth: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("rustls client builds without a system TLS store");
        Self {
            http,
            base: base.trim_end_matches('/').into(),
            auth,
        }
    }

    fn authed(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(a) = &self.auth {
            // A password may itself contain ':'.
            if let Some((user, pass)) = a.split_once(':') {
                req = req.basic_auth(user, Some(pass));
            } else {
                req = req.bearer_auth(a);
            }
        }
        req
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<ApiResponse<T>> {
        let url = format!("{}{path}", self.base);
        let req = self.http.get(&url).query(query);
        let resp = self.authed(req).send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(PromError::BadResponse(format!("{status}: {body}")));
        }
        let api: ApiResponse<T> = serde_json::from_str(&body)
            .map_err(|e| PromError::BadResponse(format!("parse: {e}: {body}")))?;
        if api.status != "success" {
            return Err(PromError::BadResponse(format!("prometheus error: {body}")));
        }
        Ok(api)
    }

    /// GET /api/v1/series — the label sets of the series matching `match[]`
    /// that hold samples inside [start, end]. Unlike the label-values
    /// endpoint (whose start/end the API documents as *approximate* — values
    /// of dropped entities can persist, as the real-Prometheus job shows), this
    /// endpoint honours the window exactly, so it is what discovery uses.
    /// `data` is a bare array of label maps.
    pub async fn series(
        &self,
        matchers: &[String],
        start: f64,
        end: f64,
    ) -> Result<Vec<BTreeMap<String, String>>> {
        let mut q: Vec<(&str, String)> =
            vec![("start", start.to_string()), ("end", end.to_string())];
        for m in matchers {
            q.push(("match[]", m.clone()));
        }
        let api = self
            .get_json::<Vec<BTreeMap<String, String>>>("/api/v1/series", &q)
            .await?;
        Ok(api.data)
    }

    /// GET /api/v1/query — instant evaluation.
    pub async fn query(
        &self,
        expr: &str,
        ts: f64,
    ) -> Result<Vec<(BTreeMap<String, String>, Option<f64>)>> {
        let api = self
            .get_json::<ValueData>(
                "/api/v1/query",
                &[("query", expr.to_string()), ("time", ts.to_string())],
            )
            .await?;
        let out = api
            .data
            .result
            .into_iter()
            .map(|r| {
                let v = r.value.v.parse::<f64>().ok();
                (r.metric, v.filter(|x| x.is_finite()))
            })
            .collect();
        Ok(out)
    }

    /// GET /api/v1/query_range. Returns one Series per matching label set.
    pub async fn query_range(
        &self,
        expr: &str,
        start: f64,
        end: f64,
        step: f64,
    ) -> Result<Vec<Series>> {
        let api = self
            .get_json::<RangeData>(
                "/api/v1/query_range",
                &[
                    ("query", expr.to_string()),
                    ("start", start.to_string()),
                    ("end", end.to_string()),
                    ("step", step.to_string()),
                ],
            )
            .await?;
        let out = api
            .data
            .result
            .into_iter()
            .map(|r| {
                let values = r
                    .values
                    .into_iter()
                    .filter_map(|p| {
                        p.v.parse::<f64>()
                            .ok()
                            .filter(|x| x.is_finite())
                            .map(|v| Sample { ts: p.ts, v })
                    })
                    .collect();
                Series {
                    labels: r.metric,
                    values,
                }
            })
            .collect();
        Ok(out)
    }

    /// GET /api/v1/metadata — type/help for a metric name (may be empty).
    #[allow(dead_code)]
    pub async fn metadata(&self, metric: &str) -> Result<MetricMeta> {
        #[derive(Deserialize)]
        struct MetaData {
            result: Vec<MetaEntry>,
        }
        #[derive(Deserialize)]
        struct MetaEntry {
            #[serde(rename = "type")]
            r#type: Option<String>,
            help: Option<String>,
        }
        let api = self
            .get_json::<MetaData>("/api/v1/metadata", &[("metric", metric.to_string())])
            .await?;
        let mut out = MetricMeta::default();
        for e in api.data.result {
            out.r#type = e.r#type.unwrap_or_default();
            out.help = e.help.unwrap_or_default();
            if !out.r#type.is_empty() && !out.help.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    /// GET /api/v1/metadata (all metrics) — Prometheus answers
    /// `data: {name: [{type, help, unit}]}`. Type and help per metric name.
    pub async fn metadata_all(&self) -> Result<std::collections::HashMap<String, MetricMeta>> {
        #[derive(Deserialize)]
        struct MetaEntry {
            #[serde(rename = "type")]
            r#type: Option<String>,
            help: Option<String>,
        }
        let url = format!("{}/api/v1/metadata", self.base);
        let v: serde_json::Value = self
            .authed(self.http.get(&url))
            .send()
            .await?
            .json()
            .await?;
        let mut out = std::collections::HashMap::new();
        if let Some(map) = v.get("data").and_then(|d| d.as_object()) {
            for (name, entries) in map {
                if let Ok(list) = serde_json::from_value::<Vec<MetaEntry>>(entries.clone()) {
                    if let Some(e) = list.into_iter().next() {
                        out.insert(
                            name.clone(),
                            MetricMeta {
                                r#type: e.r#type.unwrap_or_default(),
                                help: e.help.unwrap_or_default(),
                            },
                        );
                    }
                }
            }
        }
        Ok(out)
    }

    /// Health probe: instant query of a constant.
    pub async fn healthy(&self) -> bool {
        self.query("vector(1)", 0.0).await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> PromClient {
        PromClient::new(&server.uri(), None)
    }

    #[tokio::test]
    async fn series_parses_bare_label_sets() {
        // /api/v1/series data is a bare array of label maps (no {result} wrapper).
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/series"))
            .and(query_param("match[]", "{job=\"node\"}"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"status":"success","data":[
                    {"__name__":"up","job":"node","instance":"web1:9100"}
                ]}),
            ))
            .mount(&server)
            .await;
        let c = client(&server);
        let v = c
            .series(&["{job=\"node\"}".into()], 1.0, 2.0)
            .await
            .unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].get("instance"), Some(&"web1:9100".into()));
    }

    #[tokio::test]
    async fn query_parses_scalar_pairs_and_drops_nan() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status":"success",
                "data":{"resultType":"vector","result":[
                    {"metric":{"service":"scorer"},"value":[1700000000,"0.5"]},
                    {"metric":{"service":"api"},"value":[1700000000,"NaN"]}
                ]}
            })))
            .mount(&server)
            .await;
        let c = client(&server);
        let v = c.query("up", 1700000000.0).await.unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].1, Some(0.5));
        assert_eq!(v[1].1, None);
    }

    #[tokio::test]
    async fn query_range_parses_series() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query_range"))
            .and(query_param("query", "up"))
            .and(query_param("start", "1"))
            .and(query_param("end", "3"))
            .and(query_param("step", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status":"success",
                "data":{"resultType":"matrix","result":[
                    {"metric":{"service":"scorer"},"values":[[1.0,"1"],[2.0,"0"],[3.0,"1"]]}
                ]}
            })))
            .mount(&server)
            .await;
        let c = client(&server);
        let s = c.query_range("up", 1.0, 3.0, 1.0).await.unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].values.len(), 3);
        assert_eq!(s[0].values[1].v, 0.0);
    }

    #[tokio::test]
    async fn error_status_surfaces() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/query"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let c = client(&server);
        assert!(c.query("up", 0.0).await.is_err());
    }
}
