use crate::alexa::{AlexaClient, ItemStatus, SessionReadiness};
use crate::mcp::types::JsonRpcRequest;
use crate::mcp::McpHandler;
use crate::metrics::MetricsRegistry;
use axum::{
    body::Body,
    extract::{MatchedPath, Query, State},
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Json, Response,
    },
    routing::{get, post},
    Router,
};
use futures::stream::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio_stream::wrappers::IntervalStream;
use tokio_stream::StreamExt as _;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::info;

static REQ_SEQ: AtomicU64 = AtomicU64::new(1);

/// Shared state injected into every HTTP handler.
#[derive(Clone)]
pub struct AppState {
    pub mcp_handler: Arc<McpHandler>,
    pub alexa_client: Arc<AlexaClient>,
    pub metrics: Arc<MetricsRegistry>,
    pub auth_token: Option<String>,
    pub cors_allowed_origins: Vec<String>,
}

#[derive(Deserialize)]
pub struct ItemsQuery {
    pub status: Option<String>,
}

#[derive(Deserialize)]
pub struct CookiesQuery {
    #[serde(default = "default_true")]
    pub save: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
pub struct AddItemsRequest {
    pub item: Option<String>,
    pub items: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub struct CompleteItemRequest {
    pub item: String,
    #[serde(default = "default_true")]
    pub completed: bool,
}

#[derive(Deserialize)]
pub struct DeleteItemRequest {
    pub item: String,
}

#[derive(Deserialize)]
pub struct AnnounceRequest {
    pub message: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
}

/// Builds the HTTP router: public health/metrics probes + Bearer-protected MCP & REST surface.
pub fn create_router(state: AppState) -> Router {
    let cors = build_cors_layer(&state.cors_allowed_origins);

    let public_routes = Router::new()
        .route("/health", get(health_check))
        .route("/ready", get(readiness_check))
        .route("/metrics", get(metrics_handler));

    let protected_routes = Router::new()
        .route("/", post(mcp_message_handler))
        .route(
            "/mcp",
            post(mcp_message_handler)
                .get(mcp_get_handler)
                .delete(mcp_delete_handler),
        )
        .route("/sse", get(sse_handler).post(mcp_message_handler))
        .route("/message", post(mcp_message_handler))
        .route("/api/alexa/items", get(alexa_items_handler))
        .route("/api/alexa/items/add", post(alexa_add_handler))
        .route("/api/alexa/items/complete", post(alexa_complete_handler))
        .route("/api/alexa/items/delete", post(alexa_delete_handler))
        .route("/api/alexa/announce", post(alexa_announce_handler))
        .route("/api/alexa/cookies", get(alexa_cookies_handler))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ));

    Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            metrics_and_request_id,
        ))
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn build_cors_layer(allowed_origins: &[String]) -> CorsLayer {
    let base = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::ACCEPT,
            header::HeaderName::from_static("mcp-session-id"),
            header::HeaderName::from_static("x-request-id"),
        ]);

    let parsed: Vec<HeaderValue> = allowed_origins
        .iter()
        .filter_map(|origin| HeaderValue::from_str(origin).ok())
        .collect();
    if parsed.is_empty() {
        base
    } else {
        base.allow_origin(AllowOrigin::list(parsed))
    }
}

async fn metrics_and_request_id(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let start = Instant::now();
    let method = req.method().to_string();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "unmatched".to_string());

    let req_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("req-{}", REQ_SEQ.fetch_add(1, Ordering::Relaxed)));

    if let Ok(header_val) = HeaderValue::from_str(&req_id) {
        req.headers_mut().insert("x-request-id", header_val);
    }

    let mut response = next.run(req).await;
    if let Ok(header_val) = HeaderValue::from_str(&req_id) {
        response.headers_mut().insert("x-request-id", header_val);
    }
    state.metrics.record_http_request(
        &method,
        &route,
        response.status().as_u16(),
        start.elapsed().as_secs_f64(),
    );
    response
}

async fn require_bearer_auth(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let Some(expected) = state.auth_token.as_deref() else {
        return unauthorized_response("Authentication token is not configured");
    };

    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.strip_prefix("Bearer "))
        .map(str::trim);

    match provided {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => {
            next.run(req).await
        }
        _ => unauthorized_response("Invalid or missing Bearer token"),
    }
}

fn unauthorized_response(message: &str) -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "success": false, "error": message })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (lhs, rhs) in a.iter().zip(b.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
}

async fn health_check() -> impl IntoResponse {
    Json(json!({
        "status": "healthy",
        "service": "alexa-mcp",
        "version": env!("CARGO_PKG_VERSION")
    }))
}

async fn readiness_check(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    match state.alexa_client.session_status().await {
        SessionReadiness::Ready { cookie_count } => (
            StatusCode::OK,
            Json(json!({
                "status": "ready",
                "service": "alexa-mcp",
                "version": env!("CARGO_PKG_VERSION"),
                "amazon_session": "valid",
                "cookie_count": cookie_count
            })),
        ),
        SessionReadiness::Missing => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "service": "alexa-mcp",
                "version": env!("CARGO_PKG_VERSION"),
                "amazon_session": "missing"
            })),
        ),
        SessionReadiness::Expired { expired_names } => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "service": "alexa-mcp",
                "version": env!("CARGO_PKG_VERSION"),
                "amazon_session": "expired",
                "expired_cookies": expired_names
            })),
        ),
        SessionReadiness::Unauthorized => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "service": "alexa-mcp",
                "version": env!("CARGO_PKG_VERSION"),
                "amazon_session": "unauthorized"
            })),
        ),
    }
}

async fn metrics_handler(State(state): State<AppState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        state.metrics.render_prometheus(),
    )
}

async fn sse_handler() -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    info!("New MCP client connected to /sse");
    let initial_event = Event::default().event("endpoint").data("/message");
    let interval = tokio::time::interval(Duration::from_secs(15));
    let keep_alive = IntervalStream::new(interval).map(|_| Ok(Event::default().comment("ping")));
    let stream = futures::stream::once(async move { Ok(initial_event) }).chain(keep_alive);
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn mcp_get_handler(headers: HeaderMap) -> Response {
    let accepts_sse = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("text/event-stream"))
        .unwrap_or(false);
    if accepts_sse {
        sse_handler().await.into_response()
    } else {
        StatusCode::METHOD_NOT_ALLOWED.into_response()
    }
}

async fn mcp_delete_handler() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn mcp_message_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http")
        .to_string();

    let session_id = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("alexa-mcp-{}", REQ_SEQ.fetch_add(1, Ordering::Relaxed)));

    if let Some(batch) = payload.as_array() {
        let mut responses = Vec::new();
        for entry in batch {
            let Ok(req) = serde_json::from_value::<JsonRpcRequest>(entry.clone()) else {
                continue;
            };
            let is_notification = req.id.is_none() && req.method.starts_with("notifications/");
            let resp = state
                .mcp_handler
                .handle_request_with_context(req, &request_id)
                .await;
            if !is_notification {
                responses.push(resp);
            }
        }
        let mut response = if responses.is_empty() {
            StatusCode::ACCEPTED.into_response()
        } else {
            (StatusCode::OK, Json(responses)).into_response()
        };
        if let Ok(val) = HeaderValue::from_str(&session_id) {
            response.headers_mut().insert("mcp-session-id", val);
        }
        return response;
    }

    let Ok(req) = serde_json::from_value::<JsonRpcRequest>(payload) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "jsonrpc": "2.0",
                "error": { "code": -32600, "message": "Invalid JSON-RPC request" }
            })),
        )
            .into_response();
    };

    let is_notification = req.id.is_none() && req.method.starts_with("notifications/");
    let rpc_resp = state
        .mcp_handler
        .handle_request_with_context(req, &request_id)
        .await;

    let mut response = if is_notification {
        StatusCode::ACCEPTED.into_response()
    } else {
        (StatusCode::OK, Json(rpc_resp)).into_response()
    };
    if let Ok(val) = HeaderValue::from_str(&session_id) {
        response.headers_mut().insert("mcp-session-id", val);
    }
    response
}

async fn alexa_items_handler(
    State(state): State<AppState>,
    Query(params): Query<ItemsQuery>,
) -> (StatusCode, Json<Value>) {
    let status = params
        .status
        .as_deref()
        .map(ItemStatus::parse)
        .unwrap_or(ItemStatus::All);
    match state.alexa_client.get_shopping_list().await {
        Ok(list) => (
            StatusCode::OK,
            Json(json!({
                "success": true,
                "list_id": list.list_id,
                "status": status,
                "total_count": list.total_count,
                "active_count": list.active_count,
                "completed_count": list.completed_count,
                "items": list.filtered(status)
            })),
        ),
        Err(error) => internal_error(error),
    }
}

async fn alexa_add_handler(
    State(state): State<AppState>,
    Json(payload): Json<AddItemsRequest>,
) -> (StatusCode, Json<Value>) {
    let mut items = payload.items.unwrap_or_default();
    if let Some(item) = payload.item {
        items.push(item);
    }
    let items: Vec<String> = items
        .into_iter()
        .filter(|item| !item.trim().is_empty())
        .collect();
    if items.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": "Parameter 'item' or 'items' is required" })),
        );
    }

    let mut details = Vec::new();
    for item in &items {
        match state.alexa_client.add_item(item).await {
            Ok(()) => details.push(json!({ "item": item, "success": true })),
            Err(error) => details
                .push(json!({ "item": item, "success": false, "error": format!("{error:?}") })),
        }
    }
    let failed = details
        .iter()
        .filter(|detail| detail.get("success") == Some(&json!(false)))
        .count();
    (
        if failed == 0 {
            StatusCode::OK
        } else {
            StatusCode::BAD_GATEWAY
        },
        Json(
            json!({ "success": failed == 0, "added": items.len() - failed, "failed": failed, "details": details }),
        ),
    )
}

async fn alexa_complete_handler(
    State(state): State<AppState>,
    Json(payload): Json<CompleteItemRequest>,
) -> (StatusCode, Json<Value>) {
    match state
        .alexa_client
        .complete_item(&payload.item, payload.completed)
        .await
    {
        Ok(item) => (
            StatusCode::OK,
            Json(json!({ "success": true, "item": item })),
        ),
        Err(error) => internal_error(error),
    }
}

async fn alexa_delete_handler(
    State(state): State<AppState>,
    Json(payload): Json<DeleteItemRequest>,
) -> (StatusCode, Json<Value>) {
    match state.alexa_client.delete_item(&payload.item).await {
        Ok(item) => (
            StatusCode::OK,
            Json(json!({ "success": true, "item": item })),
        ),
        Err(error) => internal_error(error),
    }
}

async fn alexa_cookies_handler(
    State(state): State<AppState>,
    Query(params): Query<CookiesQuery>,
) -> (StatusCode, Json<Value>) {
    if !state.alexa_client.allow_cookie_export() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "success": false,
                "error": "Cookie export is disabled (set ALEXA_ALLOW_COOKIE_EXPORT=true to enable)"
            })),
        );
    }
    match state.alexa_client.export_cookies(params.save).await {
        Ok(export) => (
            StatusCode::OK,
            Json(json!({ "success": true, "export": export })),
        ),
        Err(error) => internal_error(error),
    }
}

async fn alexa_announce_handler(
    State(state): State<AppState>,
    Json(payload): Json<AnnounceRequest>,
) -> (StatusCode, Json<Value>) {
    match state
        .alexa_client
        .announce(
            &payload.message,
            payload.title.as_deref(),
            payload.locale.as_deref(),
        )
        .await
    {
        Ok(()) => (StatusCode::OK, Json(json!({ "success": true }))),
        Err(error) => internal_error(error),
    }
}

fn internal_error(error: anyhow::Error) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "success": false, "error": format!("{error:?}") })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::BrowserClient;
    use crate::config::AppConfig;
    use crate::cookies::RawCookie;
    use crate::telemetry::OtlpAuditor;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn build_test_router(
        auth_token: Option<&str>,
        allow_cookie_export: bool,
        cookies: Vec<RawCookie>,
    ) -> Router {
        let mut config = AppConfig::from_env();
        config.alexa_cookies = cookies;
        config.auth_token = auth_token.map(ToString::to_string);
        config.allow_cookie_export = allow_cookie_export;

        let metrics = Arc::new(MetricsRegistry::new());
        let browser = BrowserClient::from_config(&config);
        let alexa_client = Arc::new(AlexaClient::new(config.clone(), browser, metrics.clone()));
        let auditor = Arc::new(OtlpAuditor::new(None, Vec::new(), "alexa-mcp".to_string()));
        let mcp_handler = Arc::new(McpHandler::new(
            alexa_client.clone(),
            metrics.clone(),
            auditor,
        ));

        create_router(AppState {
            mcp_handler,
            alexa_client,
            metrics,
            auth_token: config.auth_token,
            cors_allowed_origins: Vec::new(),
        })
    }

    async fn send_http(router: Router, raw_request: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(raw_request.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        server.abort();
        String::from_utf8_lossy(&resp).to_string()
    }

    #[tokio::test]
    async fn health_and_metrics_are_public_and_ready_checks_cookies() {
        let router_missing = build_test_router(Some("secret-token"), false, Vec::new());
        let health = send_http(
            router_missing.clone(),
            "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(health.starts_with("HTTP/1.1 200 OK"));

        let ready_missing = send_http(
            router_missing.clone(),
            "GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(ready_missing.starts_with("HTTP/1.1 503 Service Unavailable"));

        let metrics = send_http(
            router_missing,
            "GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(metrics.starts_with("HTTP/1.1 200 OK"));
        assert!(metrics.contains("alexa_mcp_http_requests_total"));

        let valid_cookie = RawCookie {
            name: "session-id".to_string(),
            value: "123".to_string(),
            domain: Some(".amazon.fr".to_string()),
            path: Some("/".to_string()),
            http_only: Some(true),
            secure: Some(true),
            expiration_date: Some(1_900_000_000.0),
            same_site: None,
            host_only: None,
            session: Some(false),
            store_id: None,
        };
        let router_ready = build_test_router(Some("secret-token"), false, vec![valid_cookie]);
        let ready_ok = send_http(
            router_ready,
            "GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(ready_ok.starts_with("HTTP/1.1 200 OK"));
        assert!(ready_ok.contains("\"amazon_session\":\"valid\""));
    }

    #[tokio::test]
    async fn protected_endpoints_enforce_bearer_auth_and_cookie_export_guard() {
        let router = build_test_router(Some("secret-token"), false, Vec::new());

        let unauth_cookies = send_http(
            router.clone(),
            "GET /api/alexa/cookies HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(unauth_cookies.starts_with("HTTP/1.1 401 Unauthorized"));

        let wrong_token = send_http(
            router.clone(),
            "GET /api/alexa/cookies HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wrong\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(wrong_token.starts_with("HTTP/1.1 401 Unauthorized"));

        let disabled_export = send_http(
            router.clone(),
            "GET /api/alexa/cookies HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(disabled_export.starts_with("HTTP/1.1 403 Forbidden"));

        let router_no_token = build_test_router(None, false, Vec::new());
        let fail_closed = send_http(
            router_no_token,
            "GET /api/alexa/items HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer anything\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(fail_closed.starts_with("HTTP/1.1 401 Unauthorized"));
    }

    #[tokio::test]
    async fn streamable_http_mcp_endpoint_handles_initialize_and_notifications() {
        let router = build_test_router(Some("secret-token"), false, Vec::new());
        let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#;
        let init_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            init_body.len(),
            init_body
        );
        let init_resp = send_http(router.clone(), &init_req).await;
        assert!(init_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(init_resp.to_ascii_lowercase().contains("mcp-session-id:"));
        assert!(init_resp.contains("2025-03-26"));

        let notif_body = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let notif_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            notif_body.len(),
            notif_body
        );
        let notif_resp = send_http(router, &notif_req).await;
        assert!(notif_resp.starts_with("HTTP/1.1 202 Accepted"));
    }
}
