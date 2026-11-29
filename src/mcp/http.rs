use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};

use crate::api::AppState;
use crate::auth::{AuthError, Principal};
use crate::mcp::OverseerMcpServer;

/// Extracts and validates the `Authorization: Bearer <token>` header using the configured `AuthProvider`.
pub async fn authenticate_headers(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Principal, Response> {
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.strip_prefix("Bearer ")
                .or_else(|| s.strip_prefix("bearer "))
        });

    let token = match raw {
        Some(t) if !t.trim().is_empty() => t.trim(),
        _ => return Err(unauthorized_response(state, AuthError::MissingToken)),
    };

    state
        .auth
        .authenticate(token)
        .await
        .map_err(|err| unauthorized_response(state, err))
}

fn unauthorized_response(state: &AppState, err: AuthError) -> Response {
    let metadata_url = format!(
        "{}/.well-known/oauth-protected-resource",
        state.public_url.trim_end_matches('/')
    );
    let challenge = format!(
        "Bearer realm=\"overseer\", resource_metadata=\"{metadata_url}\", error=\"invalid_token\""
    );
    let body = serde_json::json!({
        "error": "unauthorized",
        "message": err.to_string(),
        "provider": state.auth.name(),
        "resource_metadata": metadata_url,
    });
    let mut resp = (StatusCode::UNAUTHORIZED, Json(body)).into_response();
    if let Ok(val) = HeaderValue::from_str(&challenge) {
        resp.headers_mut().insert(header::WWW_AUTHENTICATE, val);
    }
    resp
}

/// Axum middleware that authenticates every `/mcp` request via `AuthProvider` and
/// inserts the resolved [`Principal`] into request extensions (which `rmcp` forwards
/// into tool handlers via `http::request::Parts`).
async fn mcp_auth_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let principal = match authenticate_headers(&state, req.headers()).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    req.extensions_mut().insert(principal);
    next.run(req).await
}

/// Builds the official `rmcp` Streamable HTTP MCP sub-router protected by Entra ID Bearer auth.
pub fn build_mcp_router(state: AppState) -> Router<AppState> {
    let service_for_factory = state.service.clone();

    let mut allowed_hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    if let Ok(parsed) = reqwest::Url::parse(&state.public_url)
        && let Some(host) = parsed.host_str()
    {
        let host_str = host.to_string();
        if !allowed_hosts.contains(&host_str) {
            allowed_hosts.push(host_str.clone());
        }
        if let Some(port) = parsed.port() {
            let host_port = format!("{host_str}:{port}");
            if !allowed_hosts.contains(&host_port) {
                allowed_hosts.push(host_port);
            }
        }
    }

    let mut config = StreamableHttpServerConfig::default().with_allowed_hosts(allowed_hosts);
    config.legacy_session_mode = false;
    config.json_response = true;

    let mcp_service = StreamableHttpService::new(
        move || Ok(OverseerMcpServer::new(service_for_factory.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    );

    Router::new()
        .route_service("/mcp", mcp_service)
        .route_layer(middleware::from_fn_with_state(state, mcp_auth_middleware))
}
