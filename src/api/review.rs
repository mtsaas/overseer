use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use crate::api::AppState;
use crate::domain::DomainError;
use crate::mcp::http::authenticate_headers;
use crate::service::{
    AdminSupersedeInput, ApproveTagInput, ConflictResolutionAction, PublishInput,
    ResolveConflictInput, ReviewDecision, ReviewProposalInput, SearchInput,
};

const REVIEW_HTML: &str = include_str!("../ui/review.html");

pub fn build_review_router() -> Router<AppState> {
    Router::new()
        .route("/", get(review_page_handler))
        .route("/review", get(review_page_handler))
        .route("/api/review/meta", get(review_meta_handler))
        .route("/api/review/state", get(review_state_handler))
        .route("/api/review/search", post(review_search_handler))
        .route("/api/review/posts", post(create_post_handler))
        .route("/api/review/posts/{id}/vote", post(vote_post_handler))
        .route(
            "/api/review/posts/{id}/supersede",
            post(supersede_post_handler),
        )
        .route(
            "/api/review/proposals/{id}/approve",
            post(approve_proposal_handler),
        )
        .route(
            "/api/review/proposals/{id}/reject",
            post(reject_proposal_handler),
        )
        .route(
            "/api/review/conflicts/{id}/resolve",
            post(resolve_conflict_handler),
        )
        .route("/api/review/tags", post(approve_tag_handler))
        .route("/api/review/tags/{name}", delete(delete_tag_handler))
}

async fn review_page_handler() -> Html<&'static str> {
    Html(REVIEW_HTML)
}

async fn review_meta_handler(State(state): State<AppState>) -> impl IntoResponse {
    let (emb_provider, emb_model, emb_dims) = state.service.embedder_info();
    let (dec_provider, dec_model) = state.service.decision_info();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "auth_provider": state.auth.name(),
        "embedding": { "provider": emb_provider, "model": emb_model, "dimensions": emb_dims },
        "decision": { "provider": dec_provider, "model": dec_model },
        "search": { "default_min_similarity": state.service.default_min_similarity() }
    }))
}

fn domain_error_response(err: DomainError) -> Response {
    let status = match &err {
        DomainError::Forbidden(_) => StatusCode::FORBIDDEN,
        DomainError::PostNotFound(_) | DomainError::ConflictNotFound(_) => StatusCode::NOT_FOUND,
        DomainError::Storage(_) | DomainError::Embedding(_) | DomainError::Decision(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
        _ => StatusCode::BAD_REQUEST,
    };
    (status, Json(json!({ "error": err.to_string() }))).into_response()
}

async fn review_state_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let principal = match authenticate_headers(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state.service.review_board_state(&principal).await {
        Ok(board_state) => Json(board_state).into_response(),
        Err(e) => domain_error_response(e),
    }
}

#[derive(Debug, Deserialize)]
struct ReviewSearchPayload {
    query: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    global_only: bool,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default = "default_review_search_limit")]
    limit: usize,
    #[serde(default)]
    include_proposed: bool,
    #[serde(default)]
    include_superseded: bool,
    #[serde(default)]
    min_similarity: Option<f64>,
}

fn default_review_search_limit() -> usize {
    20
}

async fn review_search_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<ReviewSearchPayload>,
) -> Response {
    if let Err(resp) = authenticate_headers(&state, &headers).await {
        return resp;
    }

    let limit = payload.limit.clamp(1, 50);
    let fetch_limit = if payload.global_only {
        (limit * 3).min(50)
    } else {
        limit
    };
    let effective_min_sim = payload
        .min_similarity
        .unwrap_or_else(|| state.service.default_min_similarity())
        .clamp(0.0, 1.0);

    let search_input = SearchInput {
        query: payload.query.clone(),
        repo: if payload.global_only {
            None
        } else {
            payload.repo
        },
        tags: payload.tags,
        limit: fetch_limit,
        include_proposed: payload.include_proposed,
        include_superseded: payload.include_superseded,
        min_similarity: Some(effective_min_sim),
    };

    // Use the exact same vector search + threshold + ranking + conflict-suppression pipeline as MCP `search`,
    // with `track_impressions = false` so human UI queries do not inflate agent telemetry.
    match state.service.search(search_input, false).await {
        Ok(mut results) => {
            if payload.global_only {
                results.retain(|item| item.post.repo.is_none());
                results.truncate(limit);
            }
            let (emb_provider, emb_model, emb_dims) = state.service.embedder_info();
            Json(json!({
                "query": payload.query,
                "min_similarity": effective_min_sim,
                "embedding": {
                    "provider": emb_provider,
                    "model": emb_model,
                    "dimensions": emb_dims
                },
                "results": results
            }))
            .into_response()
        }
        Err(e) => domain_error_response(e),
    }
}

async fn create_post_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<PublishInput>,
) -> Response {
    let principal = match authenticate_headers(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state.service.publish(&principal, payload).await {
        Ok(outcome) => (StatusCode::CREATED, Json(outcome)).into_response(),
        Err(e) => domain_error_response(e),
    }
}

#[derive(Debug, Deserialize)]
struct VotePayload {
    value: i8,
}

async fn vote_post_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(post_id): Path<String>,
    Json(payload): Json<VotePayload>,
) -> Response {
    let principal = match authenticate_headers(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .service
        .cast_vote(&principal, &post_id, payload.value)
        .await
    {
        Ok(res) => Json(res).into_response(),
        Err(e) => domain_error_response(e),
    }
}

#[derive(Debug, Deserialize)]
struct SupersedePayload {
    body: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    reason: String,
}

async fn supersede_post_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(old_post_id): Path<String>,
    Json(payload): Json<SupersedePayload>,
) -> Response {
    let principal = match authenticate_headers(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .service
        .supersede_post(
            &principal,
            AdminSupersedeInput {
                old_post_id,
                body: payload.body,
                repo: payload.repo,
                tags: payload.tags,
                reason: payload.reason,
            },
        )
        .await
    {
        Ok(post) => Json(post).into_response(),
        Err(e) => domain_error_response(e),
    }
}

async fn approve_proposal_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(post_id): Path<String>,
) -> Response {
    let principal = match authenticate_headers(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .service
        .review_proposal(
            &principal,
            ReviewProposalInput {
                post_id,
                decision: ReviewDecision::Approve,
            },
        )
        .await
    {
        Ok(post) => Json(post).into_response(),
        Err(e) => domain_error_response(e),
    }
}

async fn reject_proposal_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(post_id): Path<String>,
) -> Response {
    let principal = match authenticate_headers(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .service
        .review_proposal(
            &principal,
            ReviewProposalInput {
                post_id,
                decision: ReviewDecision::Reject,
            },
        )
        .await
    {
        Ok(post) => Json(post).into_response(),
        Err(e) => domain_error_response(e),
    }
}

#[derive(Debug, Deserialize)]
struct ResolveConflictPayload {
    action: ConflictResolutionAction,
    #[serde(default)]
    resolution_note: String,
}

async fn resolve_conflict_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(conflict_id): Path<String>,
    Json(payload): Json<ResolveConflictPayload>,
) -> Response {
    let principal = match authenticate_headers(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .service
        .resolve_conflict(
            &principal,
            ResolveConflictInput {
                conflict_id,
                action: payload.action,
                resolution_note: payload.resolution_note,
            },
        )
        .await
    {
        Ok(conflict) => Json(conflict).into_response(),
        Err(e) => domain_error_response(e),
    }
}

async fn approve_tag_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<ApproveTagInput>,
) -> Response {
    let principal = match authenticate_headers(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state.service.approve_tag(&principal, payload).await {
        Ok(tag) => (StatusCode::CREATED, Json(tag)).into_response(),
        Err(e) => domain_error_response(e),
    }
}

async fn delete_tag_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let principal = match authenticate_headers(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state.service.delete_tag(&principal, &name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => domain_error_response(e),
    }
}
