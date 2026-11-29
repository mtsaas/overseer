use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::auth::Principal;
use crate::decision::DecisionProvider;
use crate::domain::{
    ApprovedTag, CollisionRecord, Conflict, ConflictSource, ConflictStatus, DomainError, Post,
    PostStatus, PublishOutcome, RankedPost, VoteResult, authoritative_conflict_loser,
    compose_embedding_text, normalize_repo, normalize_tag, normalize_tags, validate_post_body,
    validate_reason,
};
use crate::embeddings::{EmbedInputType, EmbeddingProvider};
use crate::hooks::{self, HookEventInput, HookSessionTracker};
use crate::ranking::{RankingWeights, default_min_similarity_for_provider, score_post};
use crate::storage::{NewPostRecord, SurrealStore};

#[derive(Debug, Clone, Deserialize)]
pub struct ApproveTagInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PublishInput {
    pub body: String,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchInput {
    pub query: String,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    #[serde(default)]
    pub include_proposed: bool,
    #[serde(default)]
    pub include_superseded: bool,
    /// Optional minimum cosine similarity threshold in `[0.0, 1.0]`.
    /// Omit to use the server's provider-calibrated default.
    #[serde(default)]
    pub min_similarity: Option<f64>,
}

fn default_search_limit() -> usize {
    8
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReportConflictInput {
    pub post_a_id: String,
    pub post_b_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approve,
    Reject,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReviewProposalInput {
    pub post_id: String,
    pub decision: ReviewDecision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolutionAction {
    KeepA,
    KeepB,
    ApproveBoth,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResolveConflictInput {
    pub conflict_id: String,
    pub action: ConflictResolutionAction,
    #[serde(default)]
    pub resolution_note: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AdminSupersedeInput {
    pub old_post_id: String,
    pub body: String,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HydratedConflict {
    pub conflict: Conflict,
    pub post_a: Post,
    pub post_b: Post,
    /// ID of the post currently served to agents in `search` while this conflict is open.
    pub currently_live_post_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReviewBoardState {
    pub principal: Principal,
    pub conflicts: Vec<HydratedConflict>,
    pub pending: Vec<Post>,
    pub approved: Vec<Post>,
    pub superseded: Vec<Post>,
    pub tags: Vec<ApprovedTag>,
    pub repos: Vec<String>,
    pub user_votes: HashMap<String, i8>,
    pub collisions_by_post: HashMap<String, Vec<CollisionRecord>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReindexReport {
    pub total_posts: usize,
    pub reindexed_posts: usize,
    pub provider: String,
    pub model: String,
    pub dimensions: usize,
}

#[derive(Clone)]
pub struct OverseerService {
    store: SurrealStore,
    embedder: Arc<dyn EmbeddingProvider>,
    decision: Arc<dyn DecisionProvider>,
    weights: RankingWeights,
    default_min_similarity: f64,
    hook_tracker: Arc<HookSessionTracker>,
}

impl OverseerService {
    pub fn new(
        store: SurrealStore,
        embedder: Arc<dyn EmbeddingProvider>,
        decision: Arc<dyn DecisionProvider>,
    ) -> Self {
        let default_min_similarity = default_min_similarity_for_provider(embedder.provider_name());
        Self {
            store,
            embedder,
            decision,
            weights: RankingWeights::default(),
            default_min_similarity,
            hook_tracker: Arc::new(HookSessionTracker::new()),
        }
    }

    pub fn with_min_similarity(mut self, min_similarity: f64) -> Self {
        self.default_min_similarity = min_similarity.clamp(0.0, 1.0);
        self
    }

    pub fn default_min_similarity(&self) -> f64 {
        self.default_min_similarity
    }

    pub fn embedder_info(&self) -> (&'static str, &str, usize) {
        (
            self.embedder.provider_name(),
            self.embedder.model_name(),
            self.embedder.dimensions(),
        )
    }

    pub fn decision_info(&self) -> (&'static str, &str) {
        (self.decision.provider_name(), self.decision.model_name())
    }

    pub async fn health_check(&self) -> Result<(), DomainError> {
        self.store.ping().await
    }

    /// Evaluates an opt-in `UserPromptSubmit` lifecycle hook event.
    pub async fn evaluate_hook(
        &self,
        principal: &Principal,
        input: HookEventInput,
    ) -> serde_json::Value {
        hooks::evaluate_hook(self, &self.hook_tracker, principal, input).await
    }

    // ---- Pre-Approved Hashtags ----

    pub async fn approve_tag(
        &self,
        principal: &Principal,
        input: ApproveTagInput,
    ) -> Result<ApprovedTag, DomainError> {
        if !principal.can_manage_boards() {
            return Err(DomainError::Forbidden(
                "only Admin principals can manage approved hashtags".into(),
            ));
        }
        let name = normalize_tag(&input.name)?;
        self.store
            .upsert_approved_tag(
                name,
                input.description.trim().to_string(),
                principal.id.clone(),
            )
            .await
    }

    pub async fn delete_tag(
        &self,
        principal: &Principal,
        raw_name: &str,
    ) -> Result<(), DomainError> {
        if !principal.can_manage_boards() {
            return Err(DomainError::Forbidden(
                "only Admin principals can remove approved hashtags".into(),
            ));
        }
        let name = normalize_tag(raw_name)?;
        self.store.delete_approved_tag(&name).await
    }

    pub async fn list_approved_tags(&self) -> Result<Vec<ApprovedTag>, DomainError> {
        self.store.list_approved_tags().await
    }

    fn validate_tags_against_approved(
        tags: &[String],
        approved: &[ApprovedTag],
    ) -> Result<(), DomainError> {
        let approved_names: Vec<String> = approved.iter().map(|t| t.name.clone()).collect();
        let unapproved: Vec<String> = tags
            .iter()
            .filter(|t| !approved_names.contains(t))
            .cloned()
            .collect();
        if !unapproved.is_empty() {
            return Err(DomainError::UnapprovedTags {
                unapproved,
                approved: approved_names,
            });
        }
        Ok(())
    }

    // ---- Core Agent Workflows (4 Core MCP Tools) ----

    /// Submits a <= 250-char engineering principle.
    /// Runs the configured decision model to:
    /// 1. Auto-assign pre-approved hashtags when omitted.
    /// 2. Detect repeat-correction collisions against already-approved principles (incrementing
    ///    `collision_count` instead of creating duplicate noise).
    /// 3. Automatically flag semantic conflicts as non-destructive open edges.
    pub async fn publish(
        &self,
        principal: &Principal,
        input: PublishInput,
    ) -> Result<PublishOutcome, DomainError> {
        let body = validate_post_body(&input.body)?;
        let repo = normalize_repo(input.repo.as_deref())?;
        let approved_tags = self.store.list_approved_tags().await?;

        let explicit_tags = if input.tags.is_empty() {
            None
        } else {
            let norm = normalize_tags(&input.tags)?;
            Self::validate_tags_against_approved(&norm, &approved_tags)?;
            Some(norm)
        };
        let need_tags = explicit_tags.is_none();

        // Embed body for neighbor lookup (scoped to same repo + global so unrelated repos don't collide)
        let initial_vec = self
            .embedder
            .embed(&body, EmbedInputType::Document)
            .await
            .map_err(|e| DomainError::Embedding(e.to_string()))?;

        let raw_neighbors = self
            .store
            .vector_search(initial_vec.clone(), 8, repo.as_deref())
            .await?;
        let active_neighbors: Vec<(Post, f64)> = raw_neighbors
            .into_iter()
            .filter(|(p, _)| matches!(p.status, PostStatus::Authoritative | PostStatus::Proposed))
            .take(5)
            .collect();

        // Run server-side decision model (OpenAI /v1/decisions gpt-6-luna or local heuristic)
        let analysis = self
            .decision
            .analyze_submission(&body, &approved_tags, need_tags, &active_neighbors)
            .await
            .map_err(|e| DomainError::Decision(format!("{e:#}")))?;

        // 1. Repeat-correction collision against an already-approved principle
        if let Some(dup) = analysis.duplicate_of
            && let Ok(updated) = self
                .store
                .record_collision(
                    &dup.existing_post_id,
                    body.clone(),
                    principal.id.clone(),
                    principal.display_name.clone(),
                )
                .await
        {
            let count = updated.collision_count;
            return Ok(PublishOutcome::Collision {
                existing_post: updated,
                collision_count: count,
                message: format!(
                    "Matched existing approved principle (repeat-correction collision #{count}); recorded instead of creating a duplicate."
                ),
            });
        }

        // 2. Resolve final pre-approved tags
        let approved_set: HashSet<&str> = approved_tags.iter().map(|t| t.name.as_str()).collect();
        let tags = match explicit_tags {
            Some(t) => t,
            None => {
                let mut picked: Vec<String> = analysis
                    .suggested_tags
                    .into_iter()
                    .filter(|t| approved_set.contains(t.as_str()))
                    .collect();
                if picked.is_empty()
                    && let Some(first) = approved_tags.first()
                {
                    picked.push(first.name.clone());
                }
                if picked.is_empty() {
                    return Err(DomainError::NoTags);
                }
                picked
            }
        };

        // Re-embed canonical body + tags text
        let embed_text = compose_embedding_text(&body, &tags);
        let embedding = self
            .embedder
            .embed(&embed_text, EmbedInputType::Document)
            .await
            .map_err(|e| DomainError::Embedding(e.to_string()))?;

        let now = Utc::now();
        let (status, approved_by, approved_at) = if principal.can_publish_authoritative() {
            (
                PostStatus::Authoritative,
                Some(principal.id.clone()),
                Some(now),
            )
        } else {
            (PostStatus::Proposed, None, None)
        };

        let post = self
            .store
            .create_post(NewPostRecord {
                body,
                repo,
                tags,
                status,
                author_id: principal.id.clone(),
                author_name: principal.display_name.clone(),
                author_email: principal.email.clone(),
                author_is_agent: principal.is_agent,
                approved_by,
                approved_at,
                supersedes: None,
                supersede_reason: None,
                embedding,
                embedding_provider: self.embedder.provider_name().to_string(),
                embedding_model: self.embedder.model_name().to_string(),
                embedding_dimensions: self.embedder.dimensions(),
            })
            .await?;

        // 3. Create non-destructive open Conflict records for detected contradictions
        let mut detected_conflicts = Vec::new();
        for c in analysis.conflicts {
            if c.existing_post_id == post.id {
                continue;
            }
            if let Ok(conflict) = self
                .store
                .create_conflict(
                    c.existing_post_id,
                    post.id.clone(),
                    c.reason,
                    ConflictSource::ServerAuto,
                    principal.id.clone(),
                    principal.display_name.clone(),
                )
                .await
            {
                detected_conflicts.push(conflict);
            }
        }

        Ok(PublishOutcome::Created {
            post,
            auto_tagged: need_tags,
            detected_conflicts,
        })
    }

    /// Semantically searches project principles (optionally scoped to `repo` + global principles).
    /// Asymmetric conflict policy:
    /// - `Proposed` vs. `Authoritative`: `Authoritative` remains 100% live & unpenalized.
    /// - `Authoritative` vs. `Authoritative`: higher-voted stays live (tie-break: newer);
    ///   lower-voted is suppressed until resolved in `/review`.
    pub async fn search(
        &self,
        input: SearchInput,
        track_impressions: bool,
    ) -> Result<Vec<RankedPost>, DomainError> {
        let query = input.query.trim();
        if query.is_empty() {
            return Err(DomainError::EmptyReason);
        }

        let repo_filter = normalize_repo(input.repo.as_deref())?;
        let tag_filter: Vec<String> = input
            .tags
            .iter()
            .map(|t| normalize_tag(t))
            .collect::<Result<Vec<_>, _>>()?;

        let limit = input.limit.clamp(1, 50);
        let candidate_limit = (limit * 6).max(32);

        let query_vec = self
            .embedder
            .embed(query, EmbedInputType::Query)
            .await
            .map_err(|e| DomainError::Embedding(e.to_string()))?;

        let candidates = self
            .store
            .vector_search(query_vec, candidate_limit, repo_filter.as_deref())
            .await?;

        // Build map of open conflicts and determine which authoritative conflict losers to suppress.
        let open_conflicts = self
            .store
            .list_conflicts(Some(ConflictStatus::Open))
            .await?;

        let mut post_lookup: HashMap<String, Post> = candidates
            .iter()
            .map(|(p, _)| (p.id.clone(), p.clone()))
            .collect();

        let mut suppressed_ids: HashSet<String> = HashSet::new();
        let mut conflicts_by_post: HashMap<String, Vec<String>> = HashMap::new();

        for conflict in &open_conflicts {
            conflicts_by_post
                .entry(conflict.post_a_id.clone())
                .or_default()
                .push(conflict.id.clone());
            conflicts_by_post
                .entry(conflict.post_b_id.clone())
                .or_default()
                .push(conflict.id.clone());

            let post_a = match post_lookup.get(&conflict.post_a_id).cloned() {
                Some(p) => Some(p),
                None => {
                    let fetched = self.store.get_post(&conflict.post_a_id).await?;
                    if let Some(ref p) = fetched {
                        post_lookup.insert(p.id.clone(), p.clone());
                    }
                    fetched
                }
            };
            let post_b = match post_lookup.get(&conflict.post_b_id).cloned() {
                Some(p) => Some(p),
                None => {
                    let fetched = self.store.get_post(&conflict.post_b_id).await?;
                    if let Some(ref p) = fetched {
                        post_lookup.insert(p.id.clone(), p.clone());
                    }
                    fetched
                }
            };

            if let (Some(pa), Some(pb)) = (post_a, post_b)
                && pa.status == PostStatus::Authoritative
                && pb.status == PostStatus::Authoritative
            {
                let loser = authoritative_conflict_loser(&pa, &pb);
                suppressed_ids.insert(loser.to_string());
            }
        }

        let min_sim = input
            .min_similarity
            .unwrap_or(self.default_min_similarity)
            .clamp(0.0, 1.0);

        let mut ranked = Vec::new();
        for (post, sim) in candidates {
            if sim < min_sim {
                continue;
            }
            let status_ok = match post.status {
                PostStatus::Authoritative => true,
                PostStatus::Proposed => input.include_proposed,
                PostStatus::Superseded => input.include_superseded,
                PostStatus::Rejected => false,
            };
            if !status_ok {
                continue;
            }
            if post.status == PostStatus::Authoritative && suppressed_ids.contains(&post.id) {
                continue;
            }
            if !tag_filter.is_empty() && !tag_filter.iter().all(|t| post.tags.contains(t)) {
                continue;
            }

            let score = score_post(&post, sim, self.weights);
            ranked.push((post, score));
        }

        ranked.sort_by(|a, b| {
            b.1.total
                .partial_cmp(&a.1.total)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        ranked.truncate(limit);

        let returned_ids: Vec<String> = ranked.iter().map(|(p, _)| p.id.clone()).collect();
        if track_impressions && !returned_ids.is_empty() {
            let store = self.store.clone();
            let ids = returned_ids.clone();
            tokio::spawn(async move {
                if let Err(err) = store.record_impressions(&ids).await {
                    tracing::warn!(error = %err, "failed to record search impressions");
                }
            });
        }

        let results = ranked
            .into_iter()
            .map(|(mut post, score)| {
                if track_impressions {
                    post.impression_count += 1;
                }
                let open_conflicts = conflicts_by_post.remove(&post.id).unwrap_or_default();
                RankedPost {
                    post,
                    score,
                    open_conflicts,
                }
            })
            .collect();

        Ok(results)
    }

    /// Fire-and-forget non-blocking telemetry recording which retrieved principles an agent
    /// actually chose to apply or agree with. Spawns the DB update and returns immediately.
    pub fn ack_applied(&self, post_ids: Vec<String>) -> usize {
        let mut unique = Vec::new();
        for raw in post_ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !unique.iter().any(|s: &String| s == trimmed) {
                unique.push(trimmed.to_string());
            }
        }
        let count = unique.len();
        if count > 0 {
            let store = self.store.clone();
            tokio::spawn(async move {
                if let Err(err) = store.record_applied(&unique).await {
                    tracing::warn!(error = %err, "failed to record ack_applied telemetry");
                }
            });
        }
        count
    }

    /// Flags two principles as conflicting based on local agent codebase context.
    /// Does NOT downgrade or mutate any approved post's status.
    pub async fn report_conflict(
        &self,
        principal: &Principal,
        input: ReportConflictInput,
    ) -> Result<Conflict, DomainError> {
        if input.post_a_id == input.post_b_id {
            return Err(DomainError::SelfConflict(input.post_a_id));
        }
        let reason = validate_reason(&input.reason)?;
        let post_a = self
            .store
            .get_post(&input.post_a_id)
            .await?
            .ok_or_else(|| DomainError::PostNotFound(input.post_a_id.clone()))?;
        let post_b = self
            .store
            .get_post(&input.post_b_id)
            .await?
            .ok_or_else(|| DomainError::PostNotFound(input.post_b_id.clone()))?;

        self.store
            .create_conflict(
                post_a.id,
                post_b.id,
                reason,
                ConflictSource::AgentReported,
                principal.id.clone(),
                principal.display_name.clone(),
            )
            .await
    }

    pub async fn get_post(&self, post_id: &str) -> Result<Post, DomainError> {
        self.store
            .get_post(post_id)
            .await?
            .ok_or_else(|| DomainError::PostNotFound(post_id.to_string()))
    }

    // ---- Human Curation & Embedded /review Inbox Workflows ----

    pub async fn review_board_state(
        &self,
        principal: &Principal,
    ) -> Result<ReviewBoardState, DomainError> {
        let all_posts = self.store.list_posts(None, 500).await?;
        let post_map: HashMap<String, Post> = all_posts
            .iter()
            .map(|p| (p.id.clone(), p.clone()))
            .collect();

        let open_conflicts = self
            .store
            .list_conflicts(Some(ConflictStatus::Open))
            .await?;

        let mut hydrated_conflicts = Vec::new();
        let mut pending_in_conflict: HashSet<String> = HashSet::new();

        for conflict in open_conflicts {
            let Some(post_a) = post_map.get(&conflict.post_a_id).cloned() else {
                continue;
            };
            let Some(post_b) = post_map.get(&conflict.post_b_id).cloned() else {
                continue;
            };

            if post_a.status == PostStatus::Proposed {
                pending_in_conflict.insert(post_a.id.clone());
            }
            if post_b.status == PostStatus::Proposed {
                pending_in_conflict.insert(post_b.id.clone());
            }

            let currently_live_post_id = match (post_a.status, post_b.status) {
                (PostStatus::Authoritative, PostStatus::Authoritative) => {
                    let loser = authoritative_conflict_loser(&post_a, &post_b);
                    if loser == post_a.id {
                        Some(post_b.id.clone())
                    } else {
                        Some(post_a.id.clone())
                    }
                }
                (PostStatus::Authoritative, _) => Some(post_a.id.clone()),
                (_, PostStatus::Authoritative) => Some(post_b.id.clone()),
                _ => None,
            };

            hydrated_conflicts.push(HydratedConflict {
                conflict,
                post_a,
                post_b,
                currently_live_post_id,
            });
        }

        let mut pending = Vec::new();
        let mut approved = Vec::new();
        let mut superseded = Vec::new();
        let mut repo_set: HashSet<String> = HashSet::new();

        for post in all_posts {
            if post.status != PostStatus::Rejected
                && let Some(ref r) = post.repo
            {
                repo_set.insert(r.clone());
            }
            match post.status {
                PostStatus::Proposed => {
                    if !pending_in_conflict.contains(&post.id) {
                        pending.push(post);
                    }
                }
                PostStatus::Authoritative => approved.push(post),
                PostStatus::Superseded => superseded.push(post),
                PostStatus::Rejected => {}
            }
        }

        let mut repos: Vec<String> = repo_set.into_iter().collect();
        repos.sort();

        let tags = self.store.list_approved_tags().await?;
        let user_votes = self.store.list_user_votes(&principal.id).await?;
        let recent_collisions = self.store.list_recent_collisions(200).await?;
        let mut collisions_by_post: HashMap<String, Vec<CollisionRecord>> = HashMap::new();
        for rec in recent_collisions {
            collisions_by_post
                .entry(rec.post_id.clone())
                .or_default()
                .push(rec);
        }

        Ok(ReviewBoardState {
            principal: principal.clone(),
            conflicts: hydrated_conflicts,
            pending,
            approved,
            superseded,
            tags,
            repos,
            user_votes,
            collisions_by_post,
        })
    }

    pub async fn review_proposal(
        &self,
        principal: &Principal,
        input: ReviewProposalInput,
    ) -> Result<Post, DomainError> {
        if !principal.can_approve() {
            return Err(DomainError::Forbidden(
                "only Authoritative or Admin principals can approve or reject proposals".into(),
            ));
        }

        let post = self.get_post(&input.post_id).await?;
        if post.status != PostStatus::Proposed {
            return Err(DomainError::InvalidState(format!(
                "post '{}' has status {:?}, expected proposed",
                post.id, post.status
            )));
        }

        match input.decision {
            ReviewDecision::Approve => {
                self.store
                    .update_post_status(
                        &post.id,
                        PostStatus::Authoritative,
                        Some(principal.id.clone()),
                    )
                    .await
            }
            ReviewDecision::Reject => {
                let rejected = self
                    .store
                    .update_post_status(&post.id, PostStatus::Rejected, None)
                    .await?;
                self.store
                    .close_open_conflicts_for_retired_post(
                        &post.id,
                        "Proposal rejected during review",
                        &principal.id,
                    )
                    .await?;
                Ok(rejected)
            }
        }
    }

    pub async fn resolve_conflict(
        &self,
        principal: &Principal,
        input: ResolveConflictInput,
    ) -> Result<Conflict, DomainError> {
        if !principal.can_approve() {
            return Err(DomainError::Forbidden(
                "only Authoritative or Admin principals can resolve conflicts".into(),
            ));
        }

        let conflict = self
            .store
            .get_conflict(&input.conflict_id)
            .await?
            .ok_or_else(|| DomainError::ConflictNotFound(input.conflict_id.clone()))?;

        if conflict.status == ConflictStatus::Resolved {
            return Err(DomainError::ConflictAlreadyResolved(conflict.id));
        }

        let post_a = self.get_post(&conflict.post_a_id).await?;
        let post_b = self.get_post(&conflict.post_b_id).await?;

        let note = if input.resolution_note.trim().is_empty() {
            match input.action {
                ConflictResolutionAction::KeepA => {
                    format!("Kept '{}', retired '{}'", post_a.id, post_b.id)
                }
                ConflictResolutionAction::KeepB => {
                    format!("Kept '{}', retired '{}'", post_b.id, post_a.id)
                }
                ConflictResolutionAction::ApproveBoth => {
                    "Approved both principles as non-conflicting".into()
                }
            }
        } else {
            validate_reason(&input.resolution_note)?
        };

        match input.action {
            ConflictResolutionAction::KeepA | ConflictResolutionAction::KeepB => {
                let (winner, loser) = if input.action == ConflictResolutionAction::KeepA {
                    (&post_a, &post_b)
                } else {
                    (&post_b, &post_a)
                };

                if winner.status == PostStatus::Proposed {
                    self.store
                        .update_post_status(
                            &winner.id,
                            PostStatus::Authoritative,
                            Some(principal.id.clone()),
                        )
                        .await?;
                }

                match loser.status {
                    PostStatus::Authoritative => {
                        self.store
                            .mark_superseded(&loser.id, &winner.id, Some(note.clone()))
                            .await?;
                    }
                    PostStatus::Proposed => {
                        self.store
                            .update_post_status(&loser.id, PostStatus::Rejected, None)
                            .await?;
                    }
                    _ => {}
                }

                let resolved = self
                    .store
                    .resolve_conflict(
                        &conflict.id,
                        Some(winner.id.clone()),
                        note.clone(),
                        principal.id.clone(),
                    )
                    .await?;

                self.store
                    .close_open_conflicts_for_retired_post(
                        &loser.id,
                        &format!("Retired during conflict resolution ({})", conflict.id),
                        &principal.id,
                    )
                    .await?;

                Ok(resolved)
            }
            ConflictResolutionAction::ApproveBoth => {
                if post_a.status == PostStatus::Proposed {
                    self.store
                        .update_post_status(
                            &post_a.id,
                            PostStatus::Authoritative,
                            Some(principal.id.clone()),
                        )
                        .await?;
                }
                if post_b.status == PostStatus::Proposed {
                    self.store
                        .update_post_status(
                            &post_b.id,
                            PostStatus::Authoritative,
                            Some(principal.id.clone()),
                        )
                        .await?;
                }

                self.store
                    .resolve_conflict(&conflict.id, None, note, principal.id.clone())
                    .await
            }
        }
    }

    /// Admin/Authoritative UI action to directly replace an approved principle with a revised one.
    pub async fn supersede_post(
        &self,
        principal: &Principal,
        input: AdminSupersedeInput,
    ) -> Result<Post, DomainError> {
        if !principal.can_approve() {
            return Err(DomainError::Forbidden(
                "only Authoritative or Admin principals can supersede posts directly".into(),
            ));
        }
        let old = self.get_post(&input.old_post_id).await?;
        let body = validate_post_body(&input.body)?;
        let reason = validate_reason(&input.reason)?;
        let repo = match input.repo {
            Some(ref raw) => normalize_repo(Some(raw.as_str()))?,
            None => old.repo.clone(),
        };
        let approved_tags = self.store.list_approved_tags().await?;

        let tags = if input.tags.is_empty() {
            old.tags.clone()
        } else {
            let norm = normalize_tags(&input.tags)?;
            Self::validate_tags_against_approved(&norm, &approved_tags)?;
            norm
        };

        let embed_text = compose_embedding_text(&body, &tags);
        let embedding = self
            .embedder
            .embed(&embed_text, EmbedInputType::Document)
            .await
            .map_err(|e| DomainError::Embedding(e.to_string()))?;

        let now = Utc::now();
        let new_post = self
            .store
            .create_post(NewPostRecord {
                body,
                repo,
                tags,
                status: PostStatus::Authoritative,
                author_id: principal.id.clone(),
                author_name: principal.display_name.clone(),
                author_email: principal.email.clone(),
                author_is_agent: false,
                approved_by: Some(principal.id.clone()),
                approved_at: Some(now),
                supersedes: Some(old.id.clone()),
                supersede_reason: Some(reason.clone()),
                embedding,
                embedding_provider: self.embedder.provider_name().to_string(),
                embedding_model: self.embedder.model_name().to_string(),
                embedding_dimensions: self.embedder.dimensions(),
            })
            .await?;

        self.store
            .mark_superseded(&old.id, &new_post.id, Some(reason))
            .await?;
        self.store
            .close_open_conflicts_for_retired_post(
                &old.id,
                &format!("Superseded by {}", new_post.id),
                &principal.id,
            )
            .await?;

        Ok(new_post)
    }

    pub async fn cast_vote(
        &self,
        principal: &Principal,
        post_id: &str,
        value: i8,
    ) -> Result<VoteResult, DomainError> {
        if !principal.can_cast_human_vote() {
            return Err(DomainError::Forbidden(
                "human votes require a delegated human identity; autonomous agents cannot vote"
                    .into(),
            ));
        }
        self.store.cast_vote(post_id, &principal.id, value).await
    }

    /// Counts existing posts whose stored embedding provenance (`provider`, `model`, `dimensions`)
    /// does not match the active embedding provider.
    pub async fn count_mismatched_embeddings(&self) -> Result<usize, DomainError> {
        let posts = self.store.list_all_posts().await?;
        let active_provider = self.embedder.provider_name();
        let active_model = self.embedder.model_name();
        let active_dims = self.embedder.dimensions();

        let mismatched = posts
            .iter()
            .filter(|p| {
                p.embedding_provider.as_deref() != Some(active_provider)
                    || p.embedding_model.as_deref() != Some(active_model)
                    || p.embedding_dimensions != Some(active_dims)
            })
            .count();
        Ok(mismatched)
    }

    /// Ensures the HNSW embedding index exists at the active embedder's dimensionality.
    pub async fn ensure_embedding_index(&self) -> Result<(), DomainError> {
        self.store.ensure_embedding_index().await
    }

    /// Re-embeds every stored post with the active embedding provider, drops any prior HNSW
    /// index, updates all stored vectors & provenance, and rebuilds the HNSW index at the active
    /// vector dimensionality.
    ///
    /// All embeddings are computed *before* touching the database or dropping the old index so
    /// an upstream API or network failure leaves existing vectors and indexes completely intact.
    pub async fn reindex_embeddings(&self) -> Result<ReindexReport, DomainError> {
        let posts = self.store.list_all_posts().await?;
        let provider = self.embedder.provider_name().to_string();
        let model = self.embedder.model_name().to_string();
        let dimensions = self.embedder.dimensions();
        let total_posts = posts.len();

        // Compute all embeddings up front before modifying storage or dropping the HNSW index.
        let mut computed: Vec<(String, Vec<f32>)> = Vec::with_capacity(total_posts);
        for post in &posts {
            let embed_text = compose_embedding_text(&post.body, &post.tags);
            let embedding = self
                .embedder
                .embed(&embed_text, EmbedInputType::Document)
                .await
                .map_err(|e| DomainError::Embedding(format!("post {}: {e}", post.id)))?;
            computed.push((post.id.clone(), embedding));
        }

        self.store.drop_embedding_index().await?;

        let mut reindexed_posts = 0usize;
        for (post_id, embedding) in computed {
            self.store
                .update_post_embedding(&post_id, embedding, &provider, &model, dimensions)
                .await?;
            reindexed_posts += 1;
        }

        self.store.rebuild_embedding_index().await?;

        Ok(ReindexReport {
            total_posts,
            reindexed_posts,
            provider,
            model,
            dimensions,
        })
    }

    /// Seeds initial pre-approved hashtags if absent.
    pub async fn seed_defaults(
        &self,
        system_admin: &Principal,
        default_tags: &[String],
    ) -> Result<(), DomainError> {
        for tag in default_tags {
            let norm = normalize_tag(tag)?;
            self.store
                .upsert_approved_tag(norm, String::new(), system_admin.id.clone())
                .await?;
        }
        Ok(())
    }
}
