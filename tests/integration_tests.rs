use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use rsa::RsaPrivateKey;
use rsa::pkcs8::EncodePrivateKey;
use rsa::traits::PublicKeyParts;
use serde::Serialize;
use serde_json::{Value, json};
use tower::ServiceExt;

use overseer::api::{AppState, build_router};
use overseer::auth::dev::DevAuthProvider;
use overseer::auth::entra::{EntraAuthProvider, EntraConfig, Jwk, JwkSet};
use overseer::auth::{AuthProvider, AuthorityLevel, Principal};
use overseer::decision::LocalDecisionProvider;
use overseer::domain::{ConflictSource, ConflictStatus, DomainError, PostStatus, PublishOutcome};
use overseer::embeddings::local::LocalHashEmbedder;
use overseer::service::{
    ConflictResolutionAction, OverseerService, PublishInput, ReportConflictInput,
    ResolveConflictInput, SearchInput,
};
use overseer::storage::SurrealStore;

fn principal(id: &str, authority: AuthorityLevel, is_agent: bool) -> Principal {
    Principal {
        id: id.into(),
        display_name: id.into(),
        email: Some(format!("{id}@team.example")),
        tenant_id: Some("tenant-1".into()),
        roles: vec![],
        groups: vec![],
        authority,
        is_agent,
    }
}

async fn make_test_service() -> OverseerService {
    let embedder = Arc::new(LocalHashEmbedder::new(128));
    let decision = Arc::new(LocalDecisionProvider::new());
    let store = SurrealStore::connect("mem://", "overseer_test", "mem", 128)
        .await
        .expect("connect mem surrealdb");
    let service = OverseerService::new(store, embedder, decision);

    let admin = principal("alice", AuthorityLevel::Admin, false);
    service
        .seed_defaults(
            &admin,
            &[
                "architecture".into(),
                "database".into(),
                "security".into(),
                "testing".into(),
                "gotcha".into(),
                "conventions".into(),
            ],
        )
        .await
        .expect("seed tags");

    service
}

#[tokio::test]
async fn enforces_250_char_limit_and_auto_tagging() {
    let service = make_test_service().await;
    let lead = principal("lead", AuthorityLevel::Authoritative, false);

    // 251-char body rejected
    let err = service
        .publish(
            &lead,
            PublishInput {
                body: "x".repeat(251),
                repo: None,
                tags: vec!["database".into()],
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        DomainError::BodyTooLong {
            actual: 251,
            max: 250
        }
    ));

    // Unapproved tag rejected
    let err = service
        .publish(
            &lead,
            PublishInput {
                body: "Always use parameterized SQL queries for tenant data.".into(),
                repo: None,
                tags: vec!["unapproved-tag".into()],
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::UnapprovedTags { .. }));

    // Omitting tags lets Overseer's decision provider auto-assign pre-approved tags
    let outcome = service
        .publish(
            &lead,
            PublishInput {
                body:
                    "Always run Postgres migrations as expand-and-contract for blue/green deploys."
                        .into(),
                repo: None,
                tags: vec![],
            },
        )
        .await
        .expect("auto-tagged publish");

    match outcome {
        PublishOutcome::Created {
            post,
            auto_tagged,
            detected_conflicts,
        } => {
            assert!(auto_tagged);
            assert_eq!(post.status, PostStatus::Authoritative);
            assert!(post.tags.contains(&"database".to_string()));
            assert!(detected_conflicts.is_empty());
        }
        other => panic!("expected Created, got {other:?}"),
    }
}

#[tokio::test]
async fn repeat_correction_collision_increments_instead_of_duplicating() {
    let service = make_test_service().await;
    let admin = principal("clark", AuthorityLevel::Admin, false);
    let contrib = principal("alex", AuthorityLevel::Contributor, false);

    let first = service
        .publish(
            &admin,
            PublishInput {
                body: "Always run the full Bazel test suite only at the end of a task.".into(),
                repo: None,
                tags: vec!["testing".into()],
            },
        )
        .await
        .expect("publish original");

    let original_id = match first {
        PublishOutcome::Created { post, .. } => post.id,
        other => panic!("expected Created, got {other:?}"),
    };

    // Restating the same rule triggers a repeat-correction collision rather than a duplicate post
    let second = service
        .publish(
            &contrib,
            PublishInput {
                body: "Make sure to run the full Bazel test suite only at the end of the task."
                    .into(),
                repo: None,
                tags: vec![],
            },
        )
        .await
        .expect("collision response");

    match second {
        PublishOutcome::Collision {
            existing_post,
            collision_count,
            ..
        } => {
            assert_eq!(existing_post.id, original_id);
            assert_eq!(collision_count, 1);
        }
        other => panic!("expected Collision, got {other:?}"),
    }

    // Confirm review board state exposes collision history on the approved post
    let state = service.review_board_state(&admin).await.unwrap();
    assert_eq!(state.approved.len(), 1);
    assert_eq!(state.pending.len(), 0);
    assert_eq!(state.approved[0].collision_count, 1);
    assert_eq!(
        state
            .collisions_by_post
            .get(&original_id)
            .map(Vec::len)
            .unwrap_or(0),
        1
    );
}

#[tokio::test]
async fn asymmetric_conflict_proposed_never_devalues_authoritative() {
    let service = make_test_service().await;
    let admin = principal("clark", AuthorityLevel::Admin, false);
    let contrib = principal("alex", AuthorityLevel::Contributor, false);

    // 1. Admin publishes an approved rule
    let approved_post = match service
        .publish(
            &admin,
            PublishInput {
                body: "Always use the shared DataGrid component for unbounded tabular views."
                    .into(),
                repo: None,
                tags: vec!["architecture".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Created, got {other:?}"),
    };

    // 2. Contributor submits a contradicting proposal -> server auto-flags conflict
    let (proposed_post, conflicts) = match service
        .publish(
            &contrib,
            PublishInput {
                body: "Never use the shared DataGrid component for unbounded tabular views; render raw HTML tables."
                    .into(),
                repo: None,
                tags: vec!["architecture".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created {
            post,
            detected_conflicts,
            ..
        } => (post, detected_conflicts),
        other => panic!("expected Created, got {other:?}"),
    };

    assert_eq!(proposed_post.status, PostStatus::Proposed);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].source, ConflictSource::ServerAuto);

    // 3. The approved post MUST still be Authoritative with status_multiplier == 1.0 in search!
    let refreshed = service.get_post(&approved_post.id).await.unwrap();
    assert_eq!(refreshed.status, PostStatus::Authoritative);

    let hits = service
        .search(
            SearchInput {
                query: "shared DataGrid component tabular views".into(),
                repo: None,
                tags: vec![],
                limit: 5,
                include_proposed: false,
                include_superseded: false,
                min_similarity: None,
            },
            false,
        )
        .await
        .unwrap();

    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].post.id, approved_post.id);
    assert!((hits[0].score.status_multiplier - 1.0).abs() < 1e-9);

    // 4. Review board shows the pair in the top "In Conflict" swim lane, with approved marked live
    let board = service.review_board_state(&admin).await.unwrap();
    assert_eq!(board.conflicts.len(), 1);
    assert_eq!(
        board.conflicts[0].currently_live_post_id.as_deref(),
        Some(approved_post.id.as_str())
    );
    // Pending post in conflict is shown in the conflict lane, not duplicated in Pending
    assert!(board.pending.is_empty());

    // 5. Admin picks KeepB (replace with proposal) -> proposal approved, old superseded!
    let resolved = service
        .resolve_conflict(
            &admin,
            ResolveConflictInput {
                conflict_id: conflicts[0].id.clone(),
                action: ConflictResolutionAction::KeepB,
                resolution_note: "Switched to lightweight tables".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(resolved.status, ConflictStatus::Resolved);
    assert_eq!(
        resolved.winning_post_id.as_deref(),
        Some(proposed_post.id.as_str())
    );
    assert_eq!(
        service.get_post(&proposed_post.id).await.unwrap().status,
        PostStatus::Authoritative
    );
    assert_eq!(
        service.get_post(&approved_post.id).await.unwrap().status,
        PostStatus::Superseded
    );
}

#[tokio::test]
async fn two_authoritative_posts_in_conflict_keep_higher_voted_live() {
    let service = make_test_service().await;
    let admin = principal("clark", AuthorityLevel::Admin, false);
    let voter1 = principal("kelon", AuthorityLevel::Contributor, false);
    let voter2 = principal("nate", AuthorityLevel::Contributor, false);

    let post_a = match service
        .publish(
            &admin,
            PublishInput {
                body: "Store auth sessions in Redis with sliding 30-minute expiration.".into(),
                repo: None,
                tags: vec!["security".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Created, got {other:?}"),
    };

    let post_b = match service
        .publish(
            &admin,
            PublishInput {
                body: "Use stateless JWT bearer cookies without server-side session storage."
                    .into(),
                repo: None,
                tags: vec!["security".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Created, got {other:?}"),
    };

    // Upvote post_a so it has higher vote_score (+2 vs 0)
    service.cast_vote(&voter1, &post_a.id, 1).await.unwrap();
    service.cast_vote(&voter2, &post_a.id, 1).await.unwrap();

    // Local agent with full codebase context flags that these two approved rules contradict
    let conflict = service
        .report_conflict(
            &voter1,
            ReportConflictInput {
                post_a_id: post_a.id.clone(),
                post_b_id: post_b.id.clone(),
                reason: "Auth middleware cannot be both Redis-session and stateless JWT.".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(conflict.source, ConflictSource::AgentReported);

    // Search keeps the higher-voted post_a live and suppresses lower-voted post_b!
    let hits = service
        .search(
            SearchInput {
                query: "auth sessions Redis stateless JWT cookies".into(),
                repo: None,
                tags: vec![],
                limit: 10,
                include_proposed: false,
                include_superseded: false,
                min_similarity: None,
            },
            false,
        )
        .await
        .unwrap();

    let hit_ids: Vec<&str> = hits.iter().map(|h| h.post.id.as_str()).collect();
    assert!(hit_ids.contains(&post_a.id.as_str()));
    assert!(!hit_ids.contains(&post_b.id.as_str()));

    // Review board confirms post_a is currently live
    let state = service.review_board_state(&admin).await.unwrap();
    assert_eq!(state.conflicts.len(), 1);
    assert_eq!(
        state.conflicts[0].currently_live_post_id.as_deref(),
        Some(post_a.id.as_str())
    );
}

#[tokio::test]
async fn ack_applied_telemetry_boosts_rank_while_passive_impressions_do_not() {
    let service = make_test_service().await;
    let admin = principal("clark", AuthorityLevel::Admin, false);

    let p1 = match service
        .publish(
            &admin,
            PublishInput {
                body: "Validate webhook signatures using constant-time HMAC comparison.".into(),
                repo: None,
                tags: vec!["security".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Created, got {other:?}"),
    };

    // Fire-and-forget non-blocking telemetry
    let queued = service.ack_applied(vec![p1.id.clone(), p1.id.clone()]);
    assert_eq!(queued, 1);

    // Trigger a tracked search for passive impression
    let _ = service
        .search(
            SearchInput {
                query: "webhook signatures HMAC".into(),
                repo: None,
                tags: vec![],
                limit: 5,
                include_proposed: false,
                include_superseded: false,
                min_similarity: None,
            },
            true,
        )
        .await
        .unwrap();

    // Yield briefly for background tokio::spawn telemetry tasks
    tokio::time::sleep(Duration::from_millis(80)).await;

    let updated = service.get_post(&p1.id).await.unwrap();
    assert_eq!(updated.applied_count, 1);
    assert_eq!(updated.impression_count, 1);
    assert!(updated.last_applied_at.is_some());
}

#[tokio::test]
async fn repo_scoping_filters_search_and_isolates_cross_repo_collisions() {
    let service = make_test_service().await;
    let admin = principal("clark", AuthorityLevel::Admin, false);

    // 1. Global principle (repo = None)
    let global_post = match service
        .publish(
            &admin,
            PublishInput {
                body: "Always redact PII tokens from structured telemetry logs.".into(),
                repo: None,
                tags: vec!["security".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(global_post.repo, None);

    // 2. Repo-scoped principle via SSH git URL -> normalized to `acme/payments-api`
    let payments_post = match service
        .publish(
            &admin,
            PublishInput {
                body: "Always run database migrations with --lock-timeout=5s before deploy.".into(),
                repo: Some("git@github.com:Acme/Payments-Api.git".into()),
                tags: vec!["database".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Created, got {other:?}"),
    };
    assert_eq!(payments_post.repo.as_deref(), Some("acme/payments-api"));

    // 3. Different repo with the exact same wording should NOT collide with acme/payments-api!
    let ios_post = match service
        .publish(
            &admin,
            PublishInput {
                body: "Always run database migrations with --lock-timeout=5s before deploy.".into(),
                repo: Some("https://github.com/acme/ios-app".into()),
                tags: vec!["database".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Created (no cross-repo collision), got {other:?}"),
    };
    assert_eq!(ios_post.repo.as_deref(), Some("acme/ios-app"));

    // 4. Searching with HTTPS URL for payments-api returns payments-api + global, NOT ios-app
    let scoped_hits = service
        .search(
            SearchInput {
                query: "database migrations lock timeout telemetry logs".into(),
                repo: Some("https://github.com/acme/payments-api.git".into()),
                tags: vec![],
                limit: 10,
                include_proposed: false,
                include_superseded: false,
                min_similarity: None,
            },
            false,
        )
        .await
        .unwrap();
    let scoped_ids: Vec<&str> = scoped_hits.iter().map(|h| h.post.id.as_str()).collect();
    assert!(scoped_ids.contains(&global_post.id.as_str()));
    assert!(scoped_ids.contains(&payments_post.id.as_str()));
    assert!(!scoped_ids.contains(&ios_post.id.as_str()));

    // 5. Unfiltered search returns all 3
    let all_hits = service
        .search(
            SearchInput {
                query: "database migrations lock timeout telemetry logs".into(),
                repo: None,
                tags: vec![],
                limit: 10,
                include_proposed: false,
                include_superseded: false,
                min_similarity: None,
            },
            false,
        )
        .await
        .unwrap();
    assert_eq!(all_hits.len(), 3);

    // 6. Review board lists both distinct repos sorted
    let board = service.review_board_state(&admin).await.unwrap();
    assert_eq!(
        board.repos,
        vec!["acme/ios-app".to_string(), "acme/payments-api".to_string()]
    );
}

#[derive(Serialize)]
struct MockEntraClaims {
    iss: String,
    aud: String,
    sub: String,
    oid: String,
    tid: String,
    name: String,
    preferred_username: String,
    roles: Vec<String>,
    groups: Vec<String>,
    exp: usize,
    iat: usize,
}

#[tokio::test]
async fn entra_id_rs256_jwt_validation_and_role_mapping() {
    let mut rng = rsa::rand_core::OsRng;
    let priv_key = RsaPrivateKey::new(&mut rng, 2048).expect("generate rsa key");
    let pub_key = priv_key.to_public_key();
    let pem = priv_key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).unwrap();

    let n_b64 = URL_SAFE_NO_PAD.encode(pub_key.n().to_bytes_be());
    let e_b64 = URL_SAFE_NO_PAD.encode(pub_key.e().to_bytes_be());

    let tenant_id = "11111111-2222-3333-4444-555555555555";
    let client_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    let cfg = EntraConfig {
        tenant_id: tenant_id.into(),
        client_id: client_id.into(),
        audience: Some(format!("api://{client_id}")),
        authority_host: "https://login.microsoftonline.com".into(),
        jwks_uri: None,
        admin_roles: vec!["Overseer.Admin".into()],
        authoritative_roles: vec!["Overseer.Authoritative".into()],
        admin_groups: vec![],
        authoritative_groups: vec!["grp-staff-eng".into()],
        authoritative_users: vec![],
        admin_users: vec![],
        scopes: vec![format!("api://{client_id}/overseer.access")],
        jwks_cache_ttl_secs: 3600,
    };

    let jwks = JwkSet {
        keys: vec![Jwk {
            kid: Some("test-key-1".into()),
            kty: "RSA".into(),
            key_use: Some("sig".into()),
            n: Some(n_b64),
            e: Some(e_b64),
        }],
    };
    let provider = EntraAuthProvider::with_static_jwks_async(cfg, jwks)
        .await
        .expect("entra provider");

    let now = Utc::now().timestamp() as usize;
    let claims = MockEntraClaims {
        iss: format!("https://login.microsoftonline.com/{tenant_id}/v2.0"),
        aud: format!("api://{client_id}"),
        sub: "sub-001".into(),
        oid: "oid-staff-eng".into(),
        tid: tenant_id.into(),
        name: "Dana Staff".into(),
        preferred_username: "dana@contoso.com".into(),
        roles: vec![],
        groups: vec!["grp-staff-eng".into()],
        exp: now + 3600,
        iat: now - 10,
    };

    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key-1".into());
    let token = encode(
        &header,
        &claims,
        &EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
    )
    .expect("sign jwt");

    let principal = provider.authenticate(&token).await.expect("valid jwt");
    assert_eq!(principal.id, "oid-staff-eng");
    assert_eq!(principal.authority, AuthorityLevel::Authoritative);
    assert!(!principal.is_agent);
}

async fn mcp_post(
    app: &axum::Router,
    token: &str,
    session_id: Option<&str>,
    body: Value,
) -> (StatusCode, Option<String>, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost:8080")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(sid) = session_id {
        builder = builder.header("Mcp-Session-Id", sid);
    }

    let resp = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json_val: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, sid, json_val)
}

#[tokio::test]
async fn mcp_lean_five_tool_surface_and_end_to_end_flow() {
    let service = make_test_service().await;
    let app = build_router(AppState {
        service,
        auth: Arc::new(DevAuthProvider),
        public_url: "http://localhost:8080".into(),
        backup_status: None,
    });

    // 1. Initialize MCP session
    let (status, sid, _) = mcp_post(
        &app,
        "dev:clark:admin",
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0.0" }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Complete handshake if server returned a stateful session id
    if let Some(ref session_id) = sid {
        let (init_status, _, _) = mcp_post(
            &app,
            "dev:clark:admin",
            Some(session_id.as_str()),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
        assert_eq!(init_status, StatusCode::ACCEPTED);
    }

    // 2. Verify tools/list exposes ONLY the lean 5 tools (zero admin/board bloat!)
    let (status, _, list_res) = mcp_post(
        &app,
        "dev:clark:admin",
        sid.as_deref(),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut tool_names: Vec<String> = list_res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    tool_names.sort();
    assert_eq!(
        tool_names,
        vec![
            "ack_applied",
            "hook_context",
            "publish",
            "report_conflict",
            "search",
        ]
    );

    // 3. Call `publish` via MCP without tags (server auto-tags)
    let (status, _, pub_res) = mcp_post(
        &app,
        "dev:clark:admin",
        sid.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "publish",
                "arguments": {
                    "body": "Local Aspire stack cannot reach SQL Server through the agent bridge; verify setup in a PR preview."
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let post_id = pub_res["result"]["structuredContent"]["post"]["id"]
        .as_str()
        .expect("created post id")
        .to_string();

    // 4. Call `search` via MCP
    let (status, _, search_res) = mcp_post(
        &app,
        "dev:clark:admin",
        sid.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "search",
                "arguments": { "query": "Aspire stack SQL Server" }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let results = search_res["result"]["structuredContent"]["results"]
        .as_array()
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["post"]["id"].as_str(), Some(post_id.as_str()));

    // 5. Call non-blocking `ack_applied` via MCP
    let (status, _, ack_res) = mcp_post(
        &app,
        "dev:clark:admin",
        sid.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "ack_applied",
                "arguments": { "post_ids": [post_id] }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ack_res["result"]["structuredContent"]["ok"], true);
    assert_eq!(ack_res["result"]["structuredContent"]["queued"], 1);

    // 6. Read `overseer://tags` MCP resource
    let (status, _, res_read) = mcp_post(
        &app,
        "dev:clark:admin",
        sid.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "resources/read",
            "params": { "uri": "overseer://tags" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tags_text = res_read["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(tags_text.contains("architecture"));
}

#[tokio::test]
async fn review_inbox_html_and_curation_http_api_workflow() {
    let service = make_test_service().await;
    let app = build_router(AppState {
        service,
        auth: Arc::new(DevAuthProvider),
        public_url: "http://localhost:8080".into(),
        backup_status: None,
    });

    // 1. Embedded HTML UI served at /review
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/review")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Principle Review Inbox"));
    assert!(html.contains("Configure Swim Lanes"));

    // 2. Contributor submits a proposal via /api/review/posts
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/review/posts")
                .header(header::AUTHORIZATION, "Bearer dev:alex:contributor")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "body": "Cancel buttons must use the secondary variant; reserve primary for confirmation."
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let prop_id = created["post"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["post"]["status"], "proposed");

    // 3. Contributor cannot approve proposals (403 Forbidden)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/review/proposals/{prop_id}/approve"))
                .header(header::AUTHORIZATION, "Bearer dev:alex:contributor")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 4. Admin approves the proposal
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/review/proposals/{prop_id}/approve"))
                .header(header::AUTHORIZATION, "Bearer dev:clark:admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 5. Human upvotes it and checks /api/review/state
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/review/posts/{prop_id}/vote"))
                .header(header::AUTHORIZATION, "Bearer dev:clark:admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "value": 1 }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/review/state")
                .header(header::AUTHORIZATION, "Bearer dev:clark:admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let state: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(state["pending"].as_array().unwrap().len(), 0);
    assert_eq!(state["approved"].as_array().unwrap().len(), 1);
    assert_eq!(state["approved"][0]["vote_score"], 1);

    // 6. Admin adds a new approved hashtag via /api/review/tags
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/review/tags")
                .header(header::AUTHORIZATION, "Bearer dev:clark:admin")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "ui-ux", "description": "Frontend & UX conventions" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    // 7. Health & readiness probes return 200 OK
    let health = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let ready = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ready.status(), StatusCode::OK);
}

#[tokio::test]
async fn review_ui_vector_search_matches_mcp_semantics_without_impressions() {
    let service = make_test_service().await;
    let app = build_router(AppState {
        service,
        auth: Arc::new(DevAuthProvider),
        public_url: "http://localhost:8080".into(),
        backup_status: None,
    });

    // 1. Verify /review HTML wires up /api/review/search
    let html_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/review")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html_resp.status(), StatusCode::OK);
    let html = String::from_utf8(
        html_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("/api/review/search"));
    assert!(html.contains("Semantic Vector Search"));

    // Helper to POST JSON to /api/review/*
    async fn post_json(
        app: &axum::Router,
        uri: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let val: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        (status, val)
    }

    // 2. Seed global, two repo-scoped approved posts, and one pending proposal
    let (s, global_res) = post_json(
        &app,
        "/api/review/posts",
        "dev:clark:admin",
        json!({
            "body": "Use expand-and-contract database migrations with bounded lock timeouts.",
            "tags": ["database"]
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let global_id = global_res["post"]["id"].as_str().unwrap().to_string();

    let (s, payments_res) = post_json(
        &app,
        "/api/review/posts",
        "dev:clark:admin",
        json!({
            "body": "Payments Postgres migrations must avoid full table rewrites during checkout hours.",
            "repo": "acme/payments",
            "tags": ["database"]
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let payments_id = payments_res["post"]["id"].as_str().unwrap().to_string();

    let (s, mobile_res) = post_json(
        &app,
        "/api/review/posts",
        "dev:clark:admin",
        json!({
            "body": "Mobile SQLite migrations must run off the main UI thread on cold start.",
            "repo": "acme/mobile",
            "tags": ["database"]
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let mobile_id = mobile_res["post"]["id"].as_str().unwrap().to_string();

    let (s, pending_res) = post_json(
        &app,
        "/api/review/posts",
        "dev:alex:contributor",
        json!({
            "body": "Draft proposal: verify database migration rollback scripts in staging.",
            "tags": ["database"]
        }),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let pending_id = pending_res["post"]["id"].as_str().unwrap().to_string();

    // 3. Default UI vector search excludes pending proposals and returns embedding + score breakdown
    let (s, search_all) = post_json(
        &app,
        "/api/review/search",
        "dev:clark:admin",
        json!({ "query": "database migrations lock timeout" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(search_all["embedding"]["provider"], "local");
    let all_ids: Vec<&str> = search_all["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["post"]["id"].as_str().unwrap())
        .collect();
    assert!(all_ids.contains(&global_id.as_str()));
    assert!(all_ids.contains(&payments_id.as_str()));
    assert!(all_ids.contains(&mobile_id.as_str()));
    assert!(!all_ids.contains(&pending_id.as_str()));
    assert!(
        search_all["results"][0]["score"]["similarity"]
            .as_f64()
            .is_some()
    );
    assert!(
        search_all["results"][0]["score"]["total"]
            .as_f64()
            .is_some()
    );

    // 4. include_proposed: true surfaces pending proposals
    let (s, search_with_pending) = post_json(
        &app,
        "/api/review/search",
        "dev:clark:admin",
        json!({ "query": "database migration rollback", "include_proposed": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let with_pending_ids: Vec<&str> = search_with_pending["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["post"]["id"].as_str().unwrap())
        .collect();
    assert!(with_pending_ids.contains(&pending_id.as_str()));

    // 5. Repo-scoped UI vector search returns matching repo + global, excluding other repos
    let (s, search_payments) = post_json(
        &app,
        "/api/review/search",
        "dev:clark:admin",
        json!({ "query": "database migrations", "repo": "acme/payments" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let pay_ids: Vec<&str> = search_payments["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["post"]["id"].as_str().unwrap())
        .collect();
    assert!(pay_ids.contains(&global_id.as_str()));
    assert!(pay_ids.contains(&payments_id.as_str()));
    assert!(!pay_ids.contains(&mobile_id.as_str()));

    // 6. global_only: true excludes all repo-scoped posts
    let (s, search_global) = post_json(
        &app,
        "/api/review/search",
        "dev:clark:admin",
        json!({ "query": "database migrations", "global_only": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let global_ids: Vec<&str> = search_global["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["post"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(global_ids, vec![global_id.as_str()]);

    // 7. Upvoting boosts score.vote_boost in UI vector search, and impressions remain 0
    let (s, _) = post_json(
        &app,
        &format!("/api/review/posts/{payments_id}/vote"),
        "dev:clark:admin",
        json!({ "value": 1 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, search_after_vote) = post_json(
        &app,
        "/api/review/search",
        "dev:clark:admin",
        json!({ "query": "database migrations", "repo": "acme/payments" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let voted_item = search_after_vote["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["post"]["id"] == payments_id)
        .expect("payments post in results");
    assert!(voted_item["score"]["vote_boost"].as_f64().unwrap() > 0.0);

    // Wait briefly in case anything had spawned an async impression task, then verify impressions == 0
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let state_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/review/state")
                .header(header::AUTHORIZATION, "Bearer dev:clark:admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let state: Value =
        serde_json::from_slice(&state_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    for post in state["approved"].as_array().unwrap() {
        assert_eq!(
            post["impression_count"], 0,
            "UI vector search must not inflate agent impression counts"
        );
    }
}

#[tokio::test]
async fn similarity_threshold_filters_irrelevant_heavily_upvoted_posts() {
    let service = make_test_service().await;
    let admin = principal("clark", AuthorityLevel::Admin, false);

    // 1. Publish a totally unrelated post and give it +5 upvotes from 5 users
    let unrelated = match service
        .publish(
            &admin,
            PublishInput {
                body:
                    "Always align modal footer buttons right with primary confirmation rightmost."
                        .into(),
                repo: None,
                tags: vec!["conventions".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Created, got {other:?}"),
    };
    for voter in ["u1", "u2", "u3", "u4", "u5"] {
        let p = principal(voter, AuthorityLevel::Contributor, false);
        service.cast_vote(&p, &unrelated.id, 1).await.unwrap();
    }

    // 2. Publish a directly relevant post with 0 votes
    let relevant = match service
        .publish(
            &admin,
            PublishInput {
                body: "Use Kubernetes PodDisruptionBudgets and graceful SIGTERM draining for zero-downtime rollouts."
                    .into(),
                repo: None,
                tags: vec!["architecture".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Created, got {other:?}"),
    };

    // 3. Default search filters out the irrelevant +5 post via min_similarity threshold
    let hits = service
        .search(
            SearchInput {
                query: "Kubernetes PodDisruptionBudgets SIGTERM draining rollouts".into(),
                repo: None,
                tags: vec![],
                limit: 10,
                include_proposed: false,
                include_superseded: false,
                min_similarity: None,
            },
            false,
        )
        .await
        .unwrap();
    let hit_ids: Vec<&str> = hits.iter().map(|h| h.post.id.as_str()).collect();
    assert_eq!(
        hit_ids,
        vec![relevant.id.as_str()],
        "irrelevant +5-vote post must be filtered out by min_similarity"
    );

    // 4. Even if min_similarity is explicitly lowered to 0.0, similarity-scaled boosts ensure
    //    the relevant 0-vote match still outranks the irrelevant +5-vote post!
    let unfiltered = service
        .search(
            SearchInput {
                query: "Kubernetes PodDisruptionBudgets SIGTERM draining rollouts".into(),
                repo: None,
                tags: vec![],
                limit: 10,
                include_proposed: false,
                include_superseded: false,
                min_similarity: Some(0.0),
            },
            false,
        )
        .await
        .unwrap();
    assert_eq!(unfiltered.len(), 2);
    assert_eq!(
        unfiltered[0].post.id, relevant.id,
        "relevant match must outrank irrelevant +5-vote post even at min_similarity = 0.0"
    );
    assert!(unfiltered[0].score.total > unfiltered[1].score.total);
}

#[tokio::test]
async fn reindex_reembeds_posts_across_dimensions_and_tracks_model_metadata() {
    let temp_dir = std::env::temp_dir().join(format!(
        "overseer-reindex-test-{}",
        ulid::Ulid::new().to_string().to_ascii_lowercase()
    ));
    let endpoint = format!("surrealkv://{}", temp_dir.display());
    let admin = principal("clark", AuthorityLevel::Admin, false);

    // Phase 1: Seed 2 posts with a 64-dim embedder and verify stored embedding provenance
    let (post_1_id, post_2_id) = {
        let embedder_64 = Arc::new(LocalHashEmbedder::new(64));
        let decision = Arc::new(LocalDecisionProvider::new());
        let store = SurrealStore::connect(&endpoint, "overseer_test", "reindex", 64)
            .await
            .expect("connect 64d surrealkv");
        let service = OverseerService::new(store.clone(), embedder_64, decision);
        service
            .seed_defaults(&admin, &["database".into(), "security".into()])
            .await
            .unwrap();

        let p1 = match service
            .publish(
                &admin,
                PublishInput {
                    body: "Always use parameterized queries to prevent SQL injection.".into(),
                    repo: None,
                    tags: vec!["security".into()],
                },
            )
            .await
            .unwrap()
        {
            PublishOutcome::Created { post, .. } => post,
            other => panic!("expected Created, got {other:?}"),
        };
        assert_eq!(p1.embedding_provider.as_deref(), Some("local"));
        assert_eq!(p1.embedding_model.as_deref(), Some("local-hash-ngram-v1"));
        assert_eq!(p1.embedding_dimensions, Some(64));

        // Cast a vote to confirm reindex preserves votes & metadata untouched
        service.cast_vote(&admin, &p1.id, 1).await.unwrap();

        let p2 = match service
            .publish(
                &admin,
                PublishInput {
                    body: "Run Postgres schema changes as expand-and-contract migrations.".into(),
                    repo: Some("acme/billing".into()),
                    tags: vec!["database".into()],
                },
            )
            .await
            .unwrap()
        {
            PublishOutcome::Created { post, .. } => post,
            other => panic!("expected Created, got {other:?}"),
        };
        assert_eq!(p2.embedding_dimensions, Some(64));
        assert_eq!(service.count_mismatched_embeddings().await.unwrap(), 0);
        // Simulate a DB whose HNSW index was previously dropped while rows still have 64d vectors;
        // `--reindex` uses `connect_with_options(..., defer_embedding_index = true)` so it recovers cleanly.
        store.drop_embedding_index().await.unwrap();
        (p1.id, p2.id)
    };

    // Phase 2: Reopen the same persistent SurrealKV store with a 128-dim embedder using
    // defer_embedding_index = true (exact startup path for `--reindex`).
    // Embedded SurrealDB releases its SurrealKV LOCK asynchronously when the previous
    // handle drops, so wait briefly if the lock is still winding down.
    {
        let embedder_128 = Arc::new(LocalHashEmbedder::new(128));
        let decision = Arc::new(LocalDecisionProvider::new());
        let mut store_opt = None;
        let mut last_err = None;
        for _ in 0..25 {
            match SurrealStore::connect_with_options(
                &endpoint,
                "overseer_test",
                "reindex",
                128,
                true,
            )
            .await
            {
                Ok(s) => {
                    store_opt = Some(s);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
        let store = store_opt
            .unwrap_or_else(|| panic!("reconnect 128d surrealkv: {:?}", last_err.unwrap()));
        let service = OverseerService::new(store, embedder_128, decision);

        // Both posts were embedded with 64 dims -> detected as mismatched!
        assert_eq!(service.count_mismatched_embeddings().await.unwrap(), 2);

        // Trigger full re-embed + HNSW rebuild (what `--reindex` runs on startup)
        let report = service.reindex_embeddings().await.unwrap();
        assert_eq!(report.total_posts, 2);
        assert_eq!(report.reindexed_posts, 2);
        assert_eq!(report.provider, "local");
        assert_eq!(report.model, "local-hash-ngram-v1");
        assert_eq!(report.dimensions, 128);
        assert_eq!(service.count_mismatched_embeddings().await.unwrap(), 0);

        // Confirm stored provenance updated and votes/repo preserved
        let refreshed_1 = service.get_post(&post_1_id).await.unwrap();
        assert_eq!(refreshed_1.embedding_dimensions, Some(128));
        assert_eq!(refreshed_1.vote_score, 1);
        let refreshed_2 = service.get_post(&post_2_id).await.unwrap();
        assert_eq!(refreshed_2.embedding_dimensions, Some(128));
        assert_eq!(refreshed_2.repo.as_deref(), Some("acme/billing"));

        // Confirm vector search works cleanly on the rebuilt 128d HNSW index
        let hits = service
            .search(
                SearchInput {
                    query: "parameterized SQL injection queries".into(),
                    repo: None,
                    tags: vec![],
                    limit: 5,
                    include_proposed: false,
                    include_superseded: false,
                    min_similarity: None,
                },
                false,
            )
            .await
            .unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].post.id, post_1_id);
        assert_eq!(hits[0].post.embedding_dimensions, Some(128));
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn backup_replicator_surrealkv_roundtrip_dedup_retention_checksum_and_loop() {
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::{ObjectStoreExt, PutPayload};
    use overseer::backup::{AzureBackupConfig, BackupConfig, BackupReplicator, BackupRunOutcome};
    use overseer::decision::DecisionProvider;
    use overseer::embeddings::EmbeddingProvider;
    use overseer::service::ApproveTagInput;

    let src_dir = tempfile::tempdir().unwrap();
    let dst_dir = tempfile::tempdir().unwrap();
    let src_endpoint = format!("surrealkv://{}/overseer-db", src_dir.path().display());
    let dst_endpoint = format!("surrealkv://{}/overseer-db", dst_dir.path().display());

    let embedder: Arc<dyn EmbeddingProvider> = Arc::new(LocalHashEmbedder::new(64));
    let decision: Arc<dyn DecisionProvider> = Arc::new(LocalDecisionProvider::new());
    let object_store = Arc::new(InMemory::new());

    let src_store = SurrealStore::connect(&src_endpoint, "overseer", "memory", 64)
        .await
        .expect("connect source SurrealKV");
    let src_service = OverseerService::new(src_store.clone(), embedder.clone(), decision.clone());
    let admin = principal("alice", AuthorityLevel::Admin, false);
    src_service
        .seed_defaults(&admin, &["architecture".into(), "database".into()])
        .await
        .unwrap();

    // Populate posts, votes, and an open conflict
    let p1 = match src_service
        .publish(
            &admin,
            PublishInput {
                body: "Always use parameterized queries when calling PostgreSQL to prevent SQL injection.".into(),
                repo: Some("acme/api".into()),
                tags: vec!["database".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Published, got {other:?}"),
    };
    let p2 = match src_service
        .publish(
            &admin,
            PublishInput {
                body: "Keep SurrealKV StatefulSet replicas at 1 so the local PVC file lock never contends.".into(),
                repo: None,
                tags: vec!["architecture".into()],
            },
        )
        .await
        .unwrap()
    {
        PublishOutcome::Created { post, .. } => post,
        other => panic!("expected Published, got {other:?}"),
    };
    src_service.cast_vote(&admin, &p1.id, 1).await.unwrap();

    let backup_cfg = BackupConfig {
        enabled: true,
        interval_secs: 60,
        retention_count: 2,
        retention_max_age_hours: None,
        on_startup: false,
        on_shutdown: true,
        skip_if_unchanged: true,
        restore_on_empty: true,
        timeout_secs: 30,
        azure: AzureBackupConfig {
            prefix: "prod/overseer".into(),
            ..Default::default()
        },
    };

    let replicator = Arc::new(BackupReplicator::with_object_store(
        src_store.clone(),
        object_store.clone(),
        backup_cfg.clone(),
        "azure://testacct/backups/prod/overseer",
    ));

    // 1. First backup uploads gzipped snapshot + latest.json manifest
    let manifest1 = match replicator.backup_once(false).await.unwrap() {
        BackupRunOutcome::Uploaded(m) => m,
        other => panic!("expected Uploaded, got {other:?}"),
    };
    assert!(
        manifest1
            .blob_path
            .starts_with("prod/overseer/snapshots/overseer-")
    );
    assert!(manifest1.blob_path.ends_with(".surql.gz"));
    assert!(manifest1.uncompressed_bytes > 0);
    assert!(manifest1.compressed_bytes > 0);
    assert!(manifest1.compressed_bytes < manifest1.uncompressed_bytes);
    assert_eq!(manifest1.namespace, "overseer");
    assert_eq!(manifest1.database, "memory");

    // 2. Immediate second backup with no mutations is skipped in O(1)
    let second = replicator.backup_once(false).await.unwrap();
    assert!(matches!(second, BackupRunOutcome::SkippedUnchanged { .. }));
    let status = replicator.status_tracker().snapshot();
    assert_eq!(status.total_uploaded, 1);
    assert_eq!(status.total_skipped, 1);
    assert_eq!(status.total_failed, 0);

    // 3. Mutate DB twice more -> verify retention_count = 2 prunes the oldest snapshot
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    src_service.cast_vote(&admin, &p2.id, 1).await.unwrap();
    let manifest2 = match replicator.backup_once(false).await.unwrap() {
        BackupRunOutcome::Uploaded(m) => m,
        other => panic!("expected Uploaded, got {other:?}"),
    };
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    src_service
        .approve_tag(
            &admin,
            ApproveTagInput {
                name: "backups".into(),
                description: "Backup & disaster recovery conventions".into(),
            },
        )
        .await
        .unwrap();
    let manifest3 = match replicator.backup_once(false).await.unwrap() {
        BackupRunOutcome::Uploaded(m) => m,
        other => panic!("expected Uploaded, got {other:?}"),
    };
    assert_ne!(manifest1.blob_path, manifest2.blob_path);
    assert_ne!(manifest2.blob_path, manifest3.blob_path);

    let snapshots = replicator.list_snapshots().await.unwrap();
    assert_eq!(
        snapshots.len(),
        2,
        "retention_count=2 should prune oldest snapshot"
    );
    assert_eq!(snapshots[0].blob_path, manifest3.blob_path);
    assert!(snapshots[0].is_latest);
    assert_eq!(snapshots[1].blob_path, manifest2.blob_path);
    assert!(!snapshots[1].is_latest);

    // 4. Verify /healthz exposes live backup telemetry
    let app = build_router(AppState {
        service: src_service.clone(),
        auth: Arc::new(DevAuthProvider),
        public_url: "http://localhost:8080".into(),
        backup_status: Some(replicator.status_tracker()),
    });
    let health_resp = app
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);
    let health_json: Value =
        serde_json::from_slice(&health_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(health_json["backup"]["enabled"], true);
    assert_eq!(health_json["backup"]["total_uploaded"], 3);
    assert_eq!(health_json["backup"]["last_blob"], manifest3.blob_path);

    // 5. Restore into a brand-new empty SurrealKV DB via restore_latest_if_empty
    let dst_store = SurrealStore::connect(&dst_endpoint, "overseer", "memory", 64)
        .await
        .expect("connect destination SurrealKV");
    assert!(dst_store.is_empty().await.unwrap());

    let dst_replicator = BackupReplicator::with_object_store(
        dst_store.clone(),
        object_store.clone(),
        backup_cfg.clone(),
        "azure://testacct/backups/prod/overseer",
    );
    let restored = dst_replicator
        .restore_latest_if_empty(Some(dst_dir.path()))
        .await
        .unwrap()
        .expect("should auto-restore empty DB");
    assert_eq!(restored.blob_path, manifest3.blob_path);
    assert!(!dst_store.is_empty().await.unwrap());

    // Verify all posts, votes, tags, and HNSW vector search work identically on restored DB!
    let dst_service = OverseerService::new(dst_store.clone(), embedder.clone(), decision.clone());
    let restored_p1 = dst_service.get_post(&p1.id).await.unwrap();
    assert_eq!(restored_p1.body, p1.body);
    assert_eq!(restored_p1.vote_score, 1);
    assert_eq!(restored_p1.repo.as_deref(), Some("acme/api"));

    let restored_p2 = dst_service.get_post(&p2.id).await.unwrap();
    assert_eq!(restored_p2.vote_score, 1);

    let tags = dst_service.list_approved_tags().await.unwrap();
    assert!(tags.iter().any(|t| t.name == "backups"));

    let hits = dst_service
        .search(
            SearchInput {
                query: "parameterized SQL injection PostgreSQL".into(),
                repo: Some("acme/api".into()),
                tags: vec![],
                limit: 5,
                include_proposed: false,
                include_superseded: false,
                min_similarity: None,
            },
            false,
        )
        .await
        .unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].post.id, p1.id);

    // 6. Non-empty DB refuses restore without --force, and restore_latest_if_empty is a no-op
    assert!(
        dst_replicator
            .restore_latest_if_empty(Some(dst_dir.path()))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        dst_replicator
            .restore_snapshot(None, false, Some(dst_dir.path()))
            .await
            .is_err()
    );

    // 7. Tampered blob fails SHA-256 verification before touching the database
    let bad_dir = tempfile::tempdir().unwrap();
    let bad_endpoint = format!("surrealkv://{}/overseer-db", bad_dir.path().display());
    let bad_store = SurrealStore::connect(&bad_endpoint, "overseer", "memory", 64)
        .await
        .unwrap();
    let latest_path = ObjectPath::from(manifest3.blob_path.as_str());
    let orig_bytes = object_store
        .get(&latest_path)
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let mut corrupted = orig_bytes.to_vec();
    let last_idx = corrupted.len() - 1;
    corrupted[last_idx] ^= 0xFF;
    object_store
        .put(&latest_path, PutPayload::from(corrupted))
        .await
        .unwrap();
    let bad_replicator = BackupReplicator::with_object_store(
        bad_store.clone(),
        object_store.clone(),
        backup_cfg.clone(),
        "azure://testacct/backups/prod/overseer",
    );
    assert!(
        bad_replicator
            .restore_snapshot(None, false, Some(bad_dir.path()))
            .await
            .is_err(),
        "corrupted backup blob must fail checksum verification"
    );
    assert!(bad_store.is_empty().await.unwrap());

    // 8. Background loop flushes unbacked-up writes cleanly on shutdown
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handle = replicator.clone().spawn_background_loop(shutdown_rx);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    src_service
        .approve_tag(
            &admin,
            ApproveTagInput {
                name: "shutdown-flush".into(),
                description: "Verifies shutdown flush".into(),
            },
        )
        .await
        .unwrap();
    shutdown_tx.send(true).unwrap();
    handle.await.unwrap();
    assert_eq!(replicator.status_tracker().snapshot().total_uploaded, 4);
}

#[tokio::test]
async fn embedded_migrations_idempotency_upgrade_integrity_and_backup_restore() {
    use overseer::storage::{MIGRATIONS, Migration};

    let dir = tempfile::tempdir().unwrap();
    let endpoint = format!("surrealkv://{}/overseer-db", dir.path().display());

    // 1. Fresh connect applies 0001_initial_schema, records it in _schema_migration, and leaves DB logically empty.
    {
        let store = SurrealStore::connect(&endpoint, "overseer", "memory", 64)
            .await
            .unwrap();
        assert!(store.is_empty().await.unwrap());
        assert_eq!(store.schema_version().await.unwrap(), 1);

        let applied = store.applied_migrations().await.unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].version, 1);
        assert_eq!(applied[0].name, "initial_schema");

        // Re-running the same migration list is a no-op.
        let report = store.apply_migrations(MIGRATIONS).await.unwrap();
        assert!(report.applied.is_empty());
        assert_eq!(report.current_version, 1);

        // Seed a tag to verify data survives incremental migration and reconnect.
        store
            .upsert_approved_tag("security".into(), "Security rules".into(), "admin".into())
            .await
            .unwrap();
    }

    // 2. Reconnecting on the same SurrealKV directory is idempotent and preserves schema_version + data.
    //    SurrealDB drops embedded datastores asynchronously on a background task, so wait briefly for LOCK release.
    {
        let mut reconnect = None;
        for _ in 0..40 {
            match SurrealStore::connect(&endpoint, "overseer", "memory", 64).await {
                Ok(s) => {
                    reconnect = Some(s);
                    break;
                }
                Err(e) if e.to_string().contains("already locked") => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                Err(e) => panic!("unexpected reconnect error: {e}"),
            }
        }
        let store =
            reconnect.expect("SurrealKV LOCK should be released after dropping previous handle");
        assert_eq!(store.schema_version().await.unwrap(), 1);
        let tags = store.list_approved_tags().await.unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "security");

        // 3. Applying a new v2 migration executes only v2 (including a data backfill) and bumps version to 2.
        let v2_migrations = [
            MIGRATIONS[0],
            Migration {
                version: 2,
                name: "backfill_tag_descriptions",
                sql: "UPDATE approved_tag SET description = 'Backfilled description' WHERE name = 'security';",
            },
        ];
        let report = store.apply_migrations(&v2_migrations).await.unwrap();
        assert_eq!(report.applied, vec![2]);
        assert_eq!(report.current_version, 2);
        assert_eq!(store.schema_version().await.unwrap(), 2);

        let tags = store.list_approved_tags().await.unwrap();
        assert_eq!(tags[0].description, "Backfilled description");

        // 4. Editing an already-applied migration triggers a checksum mismatch error.
        let tampered_migrations = [
            MIGRATIONS[0],
            Migration {
                version: 2,
                name: "backfill_tag_descriptions",
                sql: "UPDATE approved_tag SET description = 'Tampered';",
            },
        ];
        let err = store
            .apply_migrations(&tampered_migrations)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("checksum mismatch"),
            "expected checksum mismatch error, got: {err}"
        );

        // 5. Running an older binary that only knows up to v1 against a v2 DB fails fast.
        let err = store
            .apply_migrations(MIGRATIONS)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("newer than this Overseer binary"),
            "expected newer-schema error, got: {err}"
        );
    }

    // 6. Importing a legacy pre-migration snapshot (without _schema_migration) cleanly restores data
    //    and records 0001_initial_schema without duplicate-key collisions.
    let legacy_dir = tempfile::tempdir().unwrap();
    let legacy_endpoint = format!("surrealkv://{}/overseer-db", legacy_dir.path().display());
    let legacy_store = SurrealStore::connect(&legacy_endpoint, "overseer", "memory", 64)
        .await
        .unwrap();
    let legacy_dump = legacy_dir.path().join("legacy.surql");
    std::fs::write(
        &legacy_dump,
        "OPTION IMPORT;\n\
         DEFINE TABLE IF NOT EXISTS approved_tag SCHEMALESS;\n\
         CREATE approved_tag:legacy CONTENT { name: 'legacy', description: 'From pre-migration backup', created_by: 'admin', created_at: '2026-01-01T00:00:00Z' };\n",
    )
    .unwrap();
    legacy_store.import_file(&legacy_dump, false).await.unwrap();
    assert_eq!(legacy_store.schema_version().await.unwrap(), 1);
    let legacy_tags = legacy_store.list_approved_tags().await.unwrap();
    assert!(legacy_tags.iter().any(|t| t.name == "legacy"));
}
