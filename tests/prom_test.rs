// Integration tests for the Prometheus HTTP client: wiremock-backed
// coverage of parse shapes, error paths, and query-param encoding.
//
// Note on param encoding: the client sends f64 timestamps via
// `to_string()`, which drops trailing ".0" (e.g. 1700000000.0 ->
// "1700000000"). Matchers below must use the exact rendered form.
#[path = "mods/prom.rs"]
mod prom;

use prom::PromClient;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(server: &MockServer) -> PromClient {
    PromClient::new(&server.uri(), None)
}

fn ok_matrix(results: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "status": "success",
        "data": { "resultType": "matrix", "result": results }
    }))
}

#[tokio::test]
async fn query_range_multiple_series_preserved() {
    let server = MockServer::start().await;
    let results = serde_json::json!([
        { "metric": { "service": "a" }, "values": [[1.0, "1"], [2.0, "2"]] },
        { "metric": { "service": "b" }, "values": [[1.0, "5"], [2.0, "6"], [3.0, "7"]] }
    ]);
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ok_matrix(results))
        .mount(&server)
        .await;
    let c = client(&server);
    let s = c.query_range("up", 1.0, 3.0, 1.0).await.unwrap();
    assert_eq!(s.len(), 2);
    assert_eq!(s[0].labels.get("service"), Some(&"a".to_string()));
    assert_eq!(s[0].values.len(), 2);
    assert_eq!(s[1].labels.get("service"), Some(&"b".to_string()));
    assert_eq!(s[1].values.len(), 3);
    assert_eq!(s[1].values[2], prom::Sample { ts: 3.0, v: 7.0 });
}

#[tokio::test]
async fn query_range_empty_result() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .respond_with(ok_matrix(serde_json::json!([])))
        .mount(&server)
        .await;
    let c = client(&server);
    let s = c.query_range("up", 1.0, 3.0, 1.0).await.unwrap();
    assert!(s.is_empty());
}

#[tokio::test]
async fn query_range_drops_non_finite_samples() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/v1/query_range")).respond_with(ok_matrix(serde_json::json!([
        {"metric": {"service": "a"}, "values": [[1.0, "1"], [2.0, "NaN"], [3.0, "+Inf"], [4.0, "oops"], [5.0, "9"]]}
    ])))
    .mount(&server)
    .await;
    let c = client(&server);
    let s = c.query_range("up", 1.0, 5.0, 1.0).await.unwrap();
    assert_eq!(s.len(), 1);
    let ts: Vec<f64> = s[0].values.iter().map(|p| p.ts).collect();
    assert_eq!(ts, vec![1.0, 5.0]);
}

#[tokio::test]
async fn query_empty_vector() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .mount(&server)
        .await;
    let c = client(&server);
    assert!(c.query("up", 0.0).await.unwrap().is_empty());
}

#[tokio::test]
async fn http_404_is_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(404).set_body_string("nope"))
        .mount(&server)
        .await;
    let c = client(&server);
    assert!(c.query("up", 0.0).await.is_err());
}

#[tokio::test]
async fn http_500_is_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    let c = client(&server);
    let e = c.query("up", 0.0).await.unwrap_err().to_string();
    assert!(e.contains("500"), "{e}");
}

#[tokio::test]
async fn prometheus_status_error_is_error() {
    // HTTP 200 but Prometheus reports an error (bad expression etc).
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "error",
            "errorType": "bad_data",
            "error": "1:1: parse error"
        })))
        .mount(&server)
        .await;
    let c = client(&server);
    // The error body has no `data` field, so this surfaces as a parse error;
    // the point is that it is an Err, not a silent success.
    let e = c.query(")((", 0.0).await.unwrap_err().to_string();
    assert!(e.contains("bad response"), "{e}");
}

#[tokio::test]
async fn prometheus_status_error_with_data_field() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "error",
            "errorType": "exec",
            "error": "boom",
            "data": { "resultType": "vector", "result": [] }
        })))
        .mount(&server)
        .await;
    let c = client(&server);
    let e = c.query("up", 0.0).await.unwrap_err().to_string();
    assert!(e.contains("prometheus error"), "{e}");
}

#[tokio::test]
async fn bad_json_is_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
        .mount(&server)
        .await;
    let c = client(&server);
    assert!(c.query("up", 0.0).await.is_err());
}

#[tokio::test]
async fn query_params_encode_whole_f64_without_dot() {
    // The client renders 1700000000.0 as "1700000000" (f64 to_string).
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "vector(1)"))
        .and(query_param("time", "1700000000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let c = client(&server);
    assert!(
        c.query("vector(1)", 1700000000.0).await.is_ok(),
        "must hit the exact-matched mock"
    );

    // and the client's own health probe uses ts 0.0 -> "0"
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(query_param("query", "vector(1)"))
        .and(query_param("time", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        c.healthy().await,
        "healthy() must hit the exact-matched mock"
    );
}

#[tokio::test]
async fn query_range_params_encode_fractional_ts() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query_range"))
        .and(query_param("query", "up"))
        .and(query_param("start", "1.5"))
        .and(query_param("end", "3.25"))
        .and(query_param("step", "0.5"))
        .respond_with(ok_matrix(serde_json::json!([])))
        .expect(1)
        .mount(&server)
        .await;
    let c = client(&server);
    c.query_range("up", 1.5, 3.25, 0.5).await.unwrap();
}

#[tokio::test]
async fn series_error_on_failure() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .respond_with(ResponseTemplate::new(502).set_body_string("bad gateway"))
        .mount(&server)
        .await;
    let c = client(&server);
    assert!(c
        .series(&["{job=\"node\"}".into()], 1.0, 2.0)
        .await
        .is_err());
}

#[tokio::test]
async fn series_sends_window_and_selector() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/series"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"status":"success","data":[
                {"__name__":"up","job":"node","instance":"web1:9100"}
            ]}),
        ))
        .mount(&server)
        .await;
    let c = client(&server);
    let v = c
        .series(&["{job=\"node\"}".into()], 1000.0, 2000.0)
        .await
        .unwrap();
    assert_eq!(v.len(), 1);
    let reqs = server.received_requests().await.unwrap();
    let q = reqs[0].url.query().unwrap_or("");
    // f64 timestamps render without the trailing ".0" (see note at top)
    assert!(
        q.contains("start=1000") && q.contains("end=2000"),
        "window missing: {q}"
    );
    let pair = reqs[0].url.query_pairs().find(|(k, _)| k == "match[]");
    assert_eq!(
        pair.map(|(_, v)| v.to_string()),
        Some("{job=\"node\"}".into())
    );
}

#[tokio::test]
async fn auth_header_is_bearer_or_basic() {
    use wiremock::matchers::header;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(header("authorization", "Bearer tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let c = PromClient::new(&server.uri(), Some("tok".into()));
    c.query("up", 0.0).await.unwrap();

    // "user:pass" is HTTP basic auth, base64 of the credentials
    let server2 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(header("authorization", "Basic dXNlcjpwYXNz"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .expect(1)
        .mount(&server2)
        .await;
    let c2 = PromClient::new(&server2.uri(), Some("user:pass".into()));
    c2.query("up", 0.0).await.unwrap();

    // A password with ':' in it is kept whole: the user ends at the first.
    let server3 = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .and(header("authorization", "Basic dXNlcjpwYTpzcw=="))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": { "resultType": "vector", "result": [] }
        })))
        .expect(1)
        .mount(&server3)
        .await;
    let c3 = PromClient::new(&server3.uri(), Some("user:pa:ss".into()));
    c3.query("up", 0.0).await.unwrap();
}

#[tokio::test]
async fn healthy_is_false_on_a_503() {
    let down = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/query"))
        .respond_with(ResponseTemplate::new(503).set_body_string("nope"))
        .mount(&down)
        .await;
    assert!(!client(&down).healthy().await);
}

#[tokio::test]
async fn metadata_all_maps_type_and_help_per_name() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "status": "success",
            "data": {
                "node_cpu_temp_celsius": [
                    { "type": "gauge", "help": "Temperature.", "unit": "C" }
                ],
                "empty_metric": []
            }
        })))
        .mount(&server)
        .await;
    let m = client(&server).metadata_all().await.unwrap();
    assert_eq!(m.len(), 1, "an empty entry list contributes nothing");
    let meta = &m["node_cpu_temp_celsius"];
    assert_eq!(meta.r#type, "gauge");
    assert_eq!(meta.help, "Temperature.");
}
