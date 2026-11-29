pub mod review;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::auth::{AuthProvider, OAuthProtectedResourceMetadata};
use crate::backup::BackupStatusTracker;
use crate::mcp::http::build_mcp_router;
use crate::service::OverseerService;

#[derive(Clone)]
pub struct AppState {
    pub service: OverseerService,
    pub auth: Arc<dyn AuthProvider>,
    pub public_url: String,
    pub backup_status: Option<Arc<BackupStatusTracker>>,
}

/// Overseer HTTP router:
/// - `/mcp` — Authenticated official `rmcp` Streamable HTTP MCP endpoint (lean agent surface)
/// - `/`, `/review`, `/api/review/*` — Embedded Pinterest-style mosaic review inbox for humans
/// - `/.well-known/oauth-protected-resource` (+ `/mcp`) — RFC 9728 OAuth discovery
/// - `/.well-known/oauth-authorization-server` — RFC 8414 metadata for Overseer's stateless OAuth proxy
/// - `/oauth/authorize` & `/oauth/token` — Stateless OAuth proxy stripping RFC 8707 `resource`
/// - `/healthz` — Kubernetes liveness probe
/// - `/readyz` — Kubernetes readiness probe (verifies SurrealDB responsiveness)
pub fn build_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let mcp_router = build_mcp_router(state.clone());
    let review_router = review::build_review_router();

    Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/readyz", get(readyz_handler))
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth_protected_resource_handler),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth_protected_resource_handler),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_authorization_server_handler),
        )
        .route("/oauth/authorize", get(oauth_authorize_proxy_handler))
        .route("/oauth/token", post(oauth_token_proxy_handler))
        .merge(review_router)
        .merge(mcp_router)
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn healthz_handler(State(state): State<AppState>) -> impl IntoResponse {
    let (provider, model, dims) = state.service.embedder_info();
    let (dec_provider, dec_model) = state.service.decision_info();
    let backup = match state.backup_status.as_ref() {
        Some(tracker) => {
            serde_json::to_value(tracker.snapshot()).unwrap_or_else(|_| json!({ "enabled": true }))
        }
        None => json!({ "enabled": false }),
    };
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "auth_provider": state.auth.name(),
        "embedding": {
            "provider": provider,
            "model": model,
            "dimensions": dims
        },
        "decision": {
            "provider": dec_provider,
            "model": dec_model
        },
        "backup": backup
    }))
}

async fn readyz_handler(State(state): State<AppState>) -> impl IntoResponse {
    match state.service.health_check().await {
        Ok(()) => (StatusCode::OK, Json(json!({ "status": "ready" }))),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "not_ready", "error": e.to_string() })),
        ),
    }
}

async fn oauth_protected_resource_handler(State(state): State<AppState>) -> impl IntoResponse {
    let base = state.public_url.trim_end_matches('/');
    let mut meta: OAuthProtectedResourceMetadata = state.auth.oauth_metadata(base);
    meta.resource = format!("{base}/mcp");
    if state.auth.oauth_upstream().is_some() {
        meta.authorization_servers = vec![base.to_string()];
    }
    Json(meta)
}

async fn oauth_authorization_server_handler(State(state): State<AppState>) -> Response {
    if state.auth.oauth_upstream().is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "oauth proxy not enabled for current auth provider" })),
        )
            .into_response();
    }

    let base = state.public_url.trim_end_matches('/');
    let prm = state.auth.oauth_metadata(base);

    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
        "scopes_supported": prm.scopes_supported
    }))
    .into_response()
}

async fn oauth_authorize_proxy_handler(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(upstream) = state.auth.oauth_upstream() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "oauth proxy not enabled" })),
        )
            .into_response();
    };

    let base = state.public_url.trim_end_matches('/');
    let default_scope = state.auth.oauth_metadata(base).scopes_supported.join(" ");
    let query = strip_resource_param(raw_query.as_deref().unwrap_or(""), Some(&default_scope));

    let redirect_url = if query.is_empty() {
        upstream.authorize_url
    } else {
        format!("{}?{query}", upstream.authorize_url)
    };

    Redirect::temporary(&redirect_url).into_response()
}

async fn oauth_token_proxy_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(upstream) = state.auth.oauth_upstream() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "oauth proxy not enabled" })),
        )
            .into_response();
    };

    let raw_form = String::from_utf8_lossy(&body);
    let filtered_form = strip_resource_param(&raw_form, None);

    let client = reqwest::Client::new();
    let mut req = client
        .post(&upstream.token_url)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(filtered_form);

    if let Some(auth_hdr) = headers.get(header::AUTHORIZATION) {
        req = req.header(header::AUTHORIZATION, auth_hdr);
    }

    match req.send().await {
        Ok(upstream_resp) => {
            let status = StatusCode::from_u16(upstream_resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            let content_type = upstream_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("application/json"));
            let resp_bytes = upstream_resp.bytes().await.unwrap_or_default();

            let mut out = (status, resp_bytes).into_response();
            out.headers_mut().insert(header::CONTENT_TYPE, content_type);
            out
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": "upstream_token_error",
                "error_description": e.to_string()
            })),
        )
            .into_response(),
    }
}

fn strip_resource_param(raw_urlencoded: &str, default_scope: Option<&str>) -> String {
    let mut dummy = reqwest::Url::parse("http://dummy.local/").expect("static url");
    dummy.set_query(Some(raw_urlencoded));

    let mut pairs: Vec<(String, String)> = dummy
        .query_pairs()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("resource"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    if let Some(scope) = default_scope
        && !scope.trim().is_empty()
        && !pairs
            .iter()
            .any(|(k, v)| k == "scope" && !v.trim().is_empty())
    {
        pairs.push(("scope".to_string(), scope.to_string()));
    }

    let mut out = reqwest::Url::parse("http://dummy.local/").expect("static url");
    {
        let mut ser = out.query_pairs_mut();
        for (k, v) in pairs {
            ser.append_pair(&k, &v);
        }
    }
    out.query().unwrap_or("").to_string()
}
