pub mod http;
pub mod stdio;

use rmcp::ErrorData as McpError;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, GetPromptRequestParams, GetPromptResponse, GetPromptResult,
    Implementation, ListPromptsResult, ListResourcesResult, PaginatedRequestParams, Prompt,
    PromptArgument, PromptMessage, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, Role, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::domain::{DomainError, MAX_POST_BODY_CHARS, PublishOutcome};
use crate::hooks::HookEventInput;
use crate::service::{OverseerService, PublishInput, ReportConflictInput, SearchInput};

const SERVER_INSTRUCTIONS: &str = "Overseer is a continuously evolving collective engineering memory \
that captures human expertise, architectural decisions, and established patterns through everyday \
interactions with AI agents. \
1) RETRIEVE: Call `search` during planning or before making architectural/implementation decisions \
to pull ranked approved principles (pass `repo` such as 'org/repo' or git remote URL to filter to \
this project's principles plus global org-wide principles). \
2) TELEMETRY: Whenever you decide to apply or agree with one or more retrieved principles, call \
`ack_applied(post_ids)` — it is non-blocking fire-and-forget telemetry that improves ranking. \
3) CAPTURE: Call `publish` with a crisp <=250-char principle (pass `repo` to scope to a git repository \
or omit for global guidance; tags are optional and auto-assigned by Overseer's decision model, which \
also detects repeat-correction collisions and flags obvious semantic conflicts automatically). \
4) CONFLICTS: If you have codebase context showing that two retrieved principles contradict each \
other, call `report_conflict(post_a_id, post_b_id, reason)` so humans can resolve them in /review.";

/// Official `rmcp` MCP server implementation for Overseer (lean 5-tool agent surface).
#[derive(Clone)]
pub struct OverseerMcpServer {
    service: OverseerService,
    /// Used in single-user stdio mode (`overseer mcp`). In Streamable HTTP mode this is `None`
    /// and the authenticated [`Principal`] is read per-request from HTTP request extensions.
    static_principal: Option<Principal>,
    tool_router: ToolRouter<Self>,
}

impl OverseerMcpServer {
    pub fn new(service: OverseerService) -> Self {
        Self {
            service,
            static_principal: None,
            tool_router: Self::tool_router(),
        }
    }

    pub fn with_principal(service: OverseerService, principal: Principal) -> Self {
        Self {
            service,
            static_principal: Some(principal),
            tool_router: Self::tool_router(),
        }
    }

    fn resolve_principal(&self, ctx: &RequestContext<RoleServer>) -> Result<Principal, McpError> {
        if let Some(parts) = ctx.extensions.get::<axum::http::request::Parts>()
            && let Some(principal) = parts.extensions.get::<Principal>()
        {
            return Ok(principal.clone());
        }
        if let Some(ref principal) = self.static_principal {
            return Ok(principal.clone());
        }
        Err(McpError::invalid_request(
            "missing authenticated principal on MCP request",
            None,
        ))
    }
}

// ---- Typed Tool Parameters ----

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchParams {
    /// Natural-language description of the task, plan, error, or design decision.
    pub query: String,
    /// Optional git repository (e.g. `org/repo` or git remote URL) to filter to principles relevant to this project (matching repo + global principles).
    #[serde(default)]
    pub repo: Option<String>,
    /// Optional pre-approved hashtags to filter by (all must match). Read `overseer://tags` to see valid tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Maximum number of principles to return (1..=50, default 8).
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    /// Include unapproved proposed posts (default false).
    #[serde(default)]
    pub include_proposed: bool,
    /// Include outdated superseded posts (default false).
    #[serde(default)]
    pub include_superseded: bool,
    /// Optional minimum cosine similarity threshold in [0.0, 1.0] applied before vote/applied re-ranking. Omit to use the server's provider-calibrated default.
    #[serde(default)]
    pub min_similarity: Option<f64>,
}

fn default_search_limit() -> usize {
    8
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AckAppliedParams {
    /// IDs of retrieved Overseer principles that you actually applied or agreed with.
    pub post_ids: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PublishParams {
    /// Crisp engineering principle or operational gotcha (strictly <= 250 characters).
    pub body: String,
    /// Optional git repository (e.g. `org/repo` or git remote URL) to scope this principle to a specific project; omit for global guidance.
    #[serde(default)]
    pub repo: Option<String>,
    /// Optional 1-5 pre-approved hashtags. Omit to let Overseer's decision model auto-tag from approved tags.
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReportConflictParams {
    /// First conflicting principle ID.
    pub post_a_id: String,
    /// Second conflicting principle ID.
    pub post_b_id: String,
    /// Why these two principles contradict each other given the codebase (<= 500 chars).
    pub reason: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HookContextParams {
    /// Lifecycle hook event name (opt-in `UserPromptSubmit`).
    pub event: String,
    /// Client session identifier.
    #[serde(default)]
    pub session_id: Option<String>,
    /// User prompt text (`UserPromptSubmit`).
    #[serde(default)]
    pub prompt: Option<String>,
    /// Optional git repository (e.g. `org/repo` or remote URL) to scope prefetched principles.
    #[serde(default)]
    pub repo: Option<String>,
}

fn map_domain_err(err: DomainError) -> McpError {
    match err {
        DomainError::Storage(msg) | DomainError::Embedding(msg) | DomainError::Decision(msg) => {
            McpError::internal_error(msg, None)
        }
        other => McpError::invalid_params(other.to_string(), None),
    }
}

fn text_and_json_result(summary: String, structured: Value) -> Result<CallToolResult, McpError> {
    let mut result = CallToolResult::success(vec![ContentBlock::text(summary)]);
    result.structured_content = Some(structured);
    Ok(result)
}

#[tool_router]
impl OverseerMcpServer {
    #[tool(
        name = "search",
        description = "Semantically search approved engineering principles, ranked by human votes > agent applications > semantic similarity (higher-voted post stays live during open conflicts). Pass optional `repo` (e.g. 'org/repo' or git remote URL) to filter to that repository plus global principles."
    )]
    async fn search(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let results = self
            .service
            .search(
                SearchInput {
                    query: params.query,
                    repo: params.repo,
                    tags: params.tags,
                    limit: params.limit,
                    include_proposed: params.include_proposed,
                    include_superseded: params.include_superseded,
                    min_similarity: params.min_similarity,
                },
                true,
            )
            .await
            .map_err(map_domain_err)?;

        let mut summary = String::new();
        if results.is_empty() {
            summary.push_str("No matching principles found.");
        } else {
            summary.push_str(&format!(
                "Found {} principle(s) (call `ack_applied` with IDs you actually use):\n",
                results.len()
            ));
            for (i, item) in results.iter().enumerate() {
                let p = &item.post;
                let tags = p
                    .tags
                    .iter()
                    .map(|t| format!("#{t}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let scope = match &p.repo {
                    Some(r) => format!(" | repo: {r}"),
                    None => String::new(),
                };
                summary.push_str(&format!(
                    "\n{}. [{}] {}{} | votes: {:+} | applied: {} | sim: {:.2}\n   {}\n   {}\n",
                    i + 1,
                    p.id,
                    p.status.as_str(),
                    scope,
                    p.vote_score,
                    p.applied_count,
                    item.score.similarity,
                    p.body,
                    tags
                ));
            }
        }

        text_and_json_result(summary, json!({ "results": results }))
    }

    #[tool(
        name = "ack_applied",
        description = "Non-blocking fire-and-forget telemetry: report which retrieved principle IDs you actually applied or agreed with so Overseer can rank principles by real leverage."
    )]
    async fn ack_applied(
        &self,
        Parameters(params): Parameters<AckAppliedParams>,
    ) -> Result<CallToolResult, McpError> {
        let accepted = self.service.ack_applied(params.post_ids);
        text_and_json_result(
            format!("Queued applied telemetry for {accepted} principle(s)."),
            json!({ "ok": true, "queued": accepted }),
        )
    }

    #[tool(
        name = "publish",
        description = "Submit a crisp <=250-char engineering principle or operational gotcha. Pass optional `repo` (e.g. 'org/repo' or git remote URL) to scope to a repository, or omit for global guidance. Tags are optional — Overseer's decision model auto-assigns pre-approved tags, detects repeat-correction collisions, and flags semantic conflicts automatically."
    )]
    async fn publish(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(params): Parameters<PublishParams>,
    ) -> Result<CallToolResult, McpError> {
        let principal = self.resolve_principal(&ctx)?;
        let outcome = self
            .service
            .publish(
                &principal,
                PublishInput {
                    body: params.body,
                    repo: params.repo,
                    tags: params.tags,
                },
            )
            .await
            .map_err(map_domain_err)?;

        let summary = match &outcome {
            PublishOutcome::Created {
                post,
                auto_tagged,
                detected_conflicts,
            } => {
                let tags = post
                    .tags
                    .iter()
                    .map(|t| format!("#{t}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let scope = match &post.repo {
                    Some(r) => format!(" for repo '{r}'"),
                    None => String::new(),
                };
                let mut msg = format!(
                    "Published principle '{}' as {}{} ({}{}).",
                    post.id,
                    post.status.as_str(),
                    scope,
                    tags,
                    if *auto_tagged { ", auto-tagged" } else { "" }
                );
                if !detected_conflicts.is_empty() {
                    msg.push_str(&format!(
                        " Flagged {} potential conflict(s) for human review in /review.",
                        detected_conflicts.len()
                    ));
                }
                msg
            }
            PublishOutcome::Collision {
                existing_post,
                collision_count,
                message,
            } => format!(
                "{message} Existing principle '{}' (collisions={collision_count}): {}",
                existing_post.id, existing_post.body
            ),
        };

        text_and_json_result(summary, json!(outcome))
    }

    #[tool(
        name = "report_conflict",
        description = "Flag two principles as conflicting when you have codebase context showing they contradict each other. Surfaces both side-by-side in /review without devaluing an approved post against an unapproved proposal."
    )]
    async fn report_conflict(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(params): Parameters<ReportConflictParams>,
    ) -> Result<CallToolResult, McpError> {
        let principal = self.resolve_principal(&ctx)?;
        let conflict = self
            .service
            .report_conflict(
                &principal,
                ReportConflictInput {
                    post_a_id: params.post_a_id,
                    post_b_id: params.post_b_id,
                    reason: params.reason,
                },
            )
            .await
            .map_err(map_domain_err)?;

        text_and_json_result(
            format!(
                "Flagged conflict '{}' between '{}' and '{}' for human resolution in /review.",
                conflict.id, conflict.post_a_id, conflict.post_b_id
            ),
            json!({ "conflict": conflict }),
        )
    }

    #[tool(
        name = "hook_context",
        description = "Internal opt-in lifecycle hook evaluator (`UserPromptSubmit`). Returns structured hook JSON (`hookSpecificOutput.additionalContext` or `{}`)."
    )]
    async fn hook_context(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(params): Parameters<HookContextParams>,
    ) -> Result<CallToolResult, McpError> {
        let principal = self.resolve_principal(&ctx)?;
        let payload = self
            .service
            .evaluate_hook(
                &principal,
                HookEventInput {
                    event: params.event,
                    session_id: params.session_id,
                    prompt: params.prompt,
                    repo: params.repo,
                },
            )
            .await;

        let json_text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
        let mut result = CallToolResult::success(vec![ContentBlock::text(json_text)]);
        result.structured_content = Some(payload);
        Ok(result)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OverseerMcpServer {
    fn get_info(&self) -> ServerConfig {
        let instructions = match &self.static_principal {
            Some(p) => format!(
                "{SERVER_INSTRUCTIONS} Authenticated as '{}' (authority: {:?}; max length: {MAX_POST_BODY_CHARS} chars).",
                p.display_name, p.authority
            ),
            None => SERVER_INSTRUCTIONS.to_string(),
        };

        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_prompts()
                .build(),
        )
        .with_server_info(Implementation::new("overseer", env!("CARGO_PKG_VERSION")))
        .with_instructions(instructions)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let resources = vec![
            Resource::new("overseer://tags", "Approved Hashtags")
                .with_description("Human-approved hashtag vocabulary for filtering `search` or tagging `publish`.")
                .with_mime_type("application/json"),
        ];
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri;
        if uri == "overseer://tags" {
            let tags = self
                .service
                .list_approved_tags()
                .await
                .map_err(|e| McpError::internal_error(e.to_string(), None))?;
            let text = serde_json::to_string_pretty(&tags).unwrap_or_default();
            return Ok(ReadResourceResult::new(vec![ResourceContents::text(text, uri)]).into());
        }

        Err(McpError::resource_not_found(
            format!("Unknown resource URI: {uri}"),
            None,
        ))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let prompts = vec![
            Prompt::new(
                "plan_with_overseer",
                Some(
                    "Search Overseer for approved team principles relevant to your current implementation plan.",
                ),
                Some(vec![
                    PromptArgument::new("task")
                        .with_description("What you are planning to build, refactor, or debug")
                        .with_required(true),
                ]),
            ),
            Prompt::new(
                "capture_principle",
                Some(
                    "Distill a correction, convention, or operational gotcha into a crisp <=250-char Overseer principle.",
                ),
                Some(vec![
                    PromptArgument::new("lesson")
                        .with_description("Raw correction, mistake, or lesson to distill")
                        .with_required(true),
                ]),
            ),
        ];
        Ok(ListPromptsResult::with_all_items(prompts))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        let args = request.arguments.unwrap_or_default();
        match request.name.as_str() {
            "plan_with_overseer" => {
                let task = args.get("task").and_then(Value::as_str).unwrap_or("<task>");
                let msg = format!(
                    "Before implementing '{task}', call Overseer `search` with a concise query describing the \
                     feature/area. Review the returned principles, call `ack_applied` with the IDs of any \
                     principles you apply, and call `report_conflict` if two principles contradict each other \
                     given the codebase."
                );
                Ok(GetPromptResult::new(vec![PromptMessage::new(
                    Role::User,
                    ContentBlock::text(msg),
                )])
                .with_description("Pull approved team guidance into your plan.")
                .into())
            }
            "capture_principle" => {
                let lesson = args
                    .get("lesson")
                    .and_then(Value::as_str)
                    .unwrap_or("<lesson>");
                let msg = format!(
                    "Distill this lesson into a crisp <=250-character imperative engineering principle: {lesson}\n\
                     Call Overseer `publish` with the distilled `body` (tags are optional — Overseer auto-tags, \
                     detects repeat-correction collisions, and flags semantic conflicts automatically)."
                );
                Ok(GetPromptResult::new(vec![PromptMessage::new(
                    Role::User,
                    ContentBlock::text(msg),
                )])
                .with_description("Capture a durable principle or gotcha into Overseer.")
                .into())
            }
            other => Err(McpError::invalid_params(
                format!("Unknown prompt: {other}"),
                None,
            )),
        }
    }
}
