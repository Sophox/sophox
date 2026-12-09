//! The public SPARQL endpoint of Sophox.
//!
//! It accepts SPARQL 1.1 protocol queries (GET, form POST, or `application/sparql-query` POST), adds the `PREFIX`
//! lines a query is missing, and forwards it to QLever. Updates and QLever's admin commands are refused, so the
//! QLever access token never needs to leave the internal network.

pub mod prefixes;

use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tower_http::cors::CorsLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;
use tracing::warn;

/// Query parameters forwarded to QLever. Everything else, notably `update`, `cmd` and `access-token`, is dropped.
const FORWARDED_PARAMS: &[&str] = &["default-graph-uri", "named-graph-uri", "timeout"];

const SPARQL_JSON: &str = "application/sparql-results+json";

/// The largest accepted request body.
const MAX_BODY: usize = 1024 * 1024;

#[derive(Clone)]
pub struct Proxy {
    client: reqwest::Client,
    upstream: reqwest::Url,
}

impl Proxy {
    /// Creates a proxy that forwards to the QLever endpoint at `upstream`, e.g. `http://qlever:7001/`.
    pub fn new(upstream: reqwest::Url) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self { client, upstream })
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/sparql", get(sparql).post(sparql))
            .route("/health", get(|| async { "ok" }))
            .layer(RequestBodyLimitLayer::new(MAX_BODY))
            .layer(
                CorsLayer::new()
                    .allow_origin(tower_http::cors::Any)
                    .allow_methods([Method::GET, Method::POST])
                    .allow_headers([header::ACCEPT, header::CONTENT_TYPE]),
            )
            .layer(TraceLayer::new_for_http())
            .with_state(self)
    }
}

/// A request's parameters after decoding, whichever way they were sent.
#[derive(Debug, Default, PartialEq)]
pub struct Request {
    pub query: Option<String>,
    pub params: Vec<(String, String)>,
    pub accept: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum Rejection {
    Update,
    NoQuery,
    UnsupportedBody(String),
}

impl IntoResponse for Rejection {
    fn into_response(self) -> Response {
        match self {
            Rejection::Update => {
                (StatusCode::FORBIDDEN, "This endpoint is read-only.\n").into_response()
            }
            Rejection::NoQuery => {
                (StatusCode::BAD_REQUEST, "Missing the 'query' parameter.\n").into_response()
            }
            Rejection::UnsupportedBody(ct) => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("Unsupported content type '{ct}'.\n"),
            )
                .into_response(),
        }
    }
}

/// Decodes a SPARQL protocol request.
pub fn parse_request(
    raw_query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Request, Rejection> {
    let mut pairs: Vec<(String, String)> = raw_query
        .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
        .unwrap_or_default();

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    let mut body_query = None;
    if !body.is_empty() {
        match content_type.as_deref() {
            Some("application/x-www-form-urlencoded") | None => {
                pairs.extend(form_urlencoded::parse(body).into_owned());
            }
            Some("application/sparql-query") => {
                body_query = Some(String::from_utf8_lossy(body).into_owned())
            }
            Some("application/sparql-update") => return Err(Rejection::Update),
            Some(other) => return Err(Rejection::UnsupportedBody(other.to_string())),
        }
    }

    let mut req = Request {
        query: body_query,
        accept: headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        ..Request::default()
    };
    for (key, value) in pairs {
        match key.as_str() {
            "update" => return Err(Rejection::Update),
            "query" => req.query = Some(value),
            // Blazegraph accepted ?format=json; QLever only looks at the Accept header.
            "format" => {
                if let Some(mime) = format_to_mime(&value) {
                    req.accept = Some(mime.to_string());
                }
            }
            k if FORWARDED_PARAMS.contains(&k) => req.params.push((key, value)),
            _ => {}
        }
    }
    if req.query.is_none() {
        return Err(Rejection::NoQuery);
    }
    Ok(req)
}

fn format_to_mime(format: &str) -> Option<&'static str> {
    Some(match format {
        "json" | "srj" => SPARQL_JSON,
        "xml" | "srx" => "application/sparql-results+xml",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        _ => return None,
    })
}

/// Accept headers that only ask for HTML or anything (e.g. a browser) get JSON.
fn accept_for_upstream(accept: Option<&str>) -> &str {
    match accept {
        Some(a) if !a.trim().is_empty() && !a.starts_with("text/html") && a.trim() != "*/*" => a,
        _ => SPARQL_JSON,
    }
}

async fn sparql(
    State(proxy): State<Proxy>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let req = match parse_request(raw.as_deref(), &headers, &body) {
        Ok(req) => req,
        Err(rejection) => return rejection.into_response(),
    };
    let query = req.query.as_deref().unwrap_or_default();
    let query = prefixes::add_missing_prefixes(query);

    // The serializer isn't Send, so finish it before awaiting.
    let form = {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("query", &query);
        for (k, v) in &req.params {
            form.append_pair(k, v);
        }
        form.finish()
    };

    let upstream = proxy
        .client
        .post(proxy.upstream.clone())
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ACCEPT, accept_for_upstream(req.accept.as_deref()))
        .body(form)
        .send()
        .await;
    let upstream = match upstream {
        Ok(resp) => resp,
        Err(err) => {
            warn!("QLever is unreachable: {err}");
            let mut resp = (
                StatusCode::SERVICE_UNAVAILABLE,
                "The query engine is unavailable, possibly restarting. Please retry shortly.\n",
            )
                .into_response();
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("30"));
            return resp;
        }
    };

    let mut resp = Response::builder().status(upstream.status().as_u16());
    for name in [header::CONTENT_TYPE, header::CONTENT_DISPOSITION] {
        if let Some(value) = upstream.headers().get(name.as_str()) {
            resp = resp.header(name, value.as_bytes());
        }
    }
    resp.body(Body::from_stream(upstream.bytes_stream()))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn get_request() {
        let req = parse_request(
            Some("query=SELECT%201&timeout=5s&cmd=clear-cache"),
            &HeaderMap::new(),
            b"",
        )
        .unwrap();
        assert_eq!(req.query.as_deref(), Some("SELECT 1"));
        assert_eq!(req.params, [("timeout".to_string(), "5s".to_string())]);
    }

    #[test]
    fn form_post_and_format() {
        let h = headers(&[(
            header::CONTENT_TYPE,
            "application/x-www-form-urlencoded; charset=UTF-8",
        )]);
        let req = parse_request(None, &h, b"query=ASK%7B%7D&format=json&access-token=x").unwrap();
        assert_eq!(req.query.as_deref(), Some("ASK{}"));
        assert_eq!(req.accept.as_deref(), Some(SPARQL_JSON));
        assert!(req.params.is_empty());
    }

    #[test]
    fn raw_query_post() {
        let h = headers(&[(header::CONTENT_TYPE, "application/sparql-query")]);
        let req = parse_request(None, &h, b"SELECT * {}").unwrap();
        assert_eq!(req.query.as_deref(), Some("SELECT * {}"));
    }

    #[test]
    fn updates_are_refused() {
        let h = headers(&[(header::CONTENT_TYPE, "application/sparql-update")]);
        assert_eq!(
            parse_request(None, &h, b"CLEAR ALL"),
            Err(Rejection::Update)
        );
        assert_eq!(
            parse_request(Some("update=CLEAR%20ALL"), &HeaderMap::new(), b""),
            Err(Rejection::Update)
        );
        assert_eq!(
            parse_request(None, &HeaderMap::new(), b""),
            Err(Rejection::NoQuery)
        );
    }

    #[test]
    fn browsers_get_json() {
        assert_eq!(
            accept_for_upstream(Some("text/html,application/xhtml+xml")),
            SPARQL_JSON
        );
        assert_eq!(accept_for_upstream(Some("*/*")), SPARQL_JSON);
        assert_eq!(accept_for_upstream(None), SPARQL_JSON);
        assert_eq!(accept_for_upstream(Some("text/csv")), "text/csv");
    }
}
