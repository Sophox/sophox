//! Runs the proxy against a fake QLever that echoes what it received.

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use sparql_proxy::Proxy;

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/")
}

/// Answers with the received Accept header and the decoded form, one `key=value` per line.
async fn echo(
    headers: HeaderMap,
    body: Bytes,
) -> ([(header::HeaderName, &'static str); 1], String) {
    let accept = headers[header::ACCEPT].to_str().unwrap().to_string();
    let mut out = format!("accept={accept}\n");
    for (k, v) in form_urlencoded::parse(&body) {
        out.push_str(&format!("{k}={v}\n"));
    }
    ([(header::CONTENT_TYPE, "text/plain; qlever=echo")], out)
}

async fn proxy_for(upstream: &str) -> String {
    serve(Proxy::new(upstream.parse().unwrap()).unwrap().router()).await
}

#[tokio::test]
async fn forwards_with_prefixes_and_drops_admin_params() {
    let qlever = serve(Router::new().route("/", post(echo))).await;
    let proxy = proxy_for(&qlever).await;

    let params = form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("query", "SELECT * { ?s osmt:amenity ?v }"),
            ("timeout", "10s"),
            ("cmd", "clear-cache"),
            ("access-token", "secret"),
        ])
        .finish();
    let resp = reqwest::Client::new()
        .get(format!("{proxy}sparql?{params}"))
        .header(header::ACCEPT, "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[header::CONTENT_TYPE],
        "text/plain; qlever=echo"
    );
    assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    insta::assert_snapshot!(resp.text().await.unwrap(), @r"
    accept=application/sparql-results+json
    query=PREFIX osmt: <https://wiki.openstreetmap.org/wiki/Key:>
    SELECT * { ?s osmt:amenity ?v }
    timeout=10s
    ");
}

#[tokio::test]
async fn refuses_updates_without_contacting_qlever() {
    // Nothing listens here, so any forwarded request would fail with 503.
    let proxy = proxy_for("http://127.0.0.1:9/").await;
    let resp = reqwest::Client::new()
        .post(format!("{proxy}sparql"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body("update=CLEAR%20ALL")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unreachable_qlever_is_503_with_retry_after() {
    let proxy = proxy_for("http://127.0.0.1:9/").await;
    let resp = reqwest::get(format!("{proxy}sparql?query=ASK%7B%7D"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(resp.headers()[header::RETRY_AFTER], "30");
}
