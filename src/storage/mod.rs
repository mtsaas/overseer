pub mod migrations;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use surrealdb::Surreal;
use surrealdb::engine::any::{self, Any};
use surrealdb::method::Backup as SurrealBackup;
use surrealdb::types::SurrealValue;
use ulid::Ulid;

use crate::domain::{
    ApprovedTag, CollisionRecord, Conflict, ConflictSource, ConflictStatus, DomainError, Post,
    PostStatus, VoteResult,
};
use crate::ranking::similarity_from_cosine_distance;
pub use crate::storage::migrations::{AppliedMigration, MIGRATIONS, Migration, MigrationReport};

const POST_FIELDS: &str = "post_id, body, repo, tags, status, \
    author_id, author_name, author_email, author_is_agent, \
    approved_by, approved_at, supersedes, superseded_by, supersede_reason, \
    impression_count, applied_count, collision_count, upvotes, downvotes, vote_score, \
    created_at, updated_at, last_applied_at, last_collision_at, \
    embedding_provider, embedding_model, embedding_dimensions";

const CONFLICT_FIELDS: &str = "conflict_id, post_a_id, post_b_id, reason, source, status, \
    reported_by_id, reported_by_name, resolution_note, winning_post_id, \
    resolved_by, created_at, resolved_at";

#[derive(Debug, Clone, SurrealValue)]
struct ApprovedTagRow {
    name: String,
    description: String,
    created_by: String,
    created_at: String,
}

#[derive(Debug, Clone, SurrealValue)]
struct PostInsertRow {
    post_id: String,
    body: String,
    repo: Option<String>,
    tags: Vec<String>,
    status: String,
    author_id: String,
    author_name: String,
    author_email: Option<String>,
    author_is_agent: bool,
    approved_by: Option<String>,
    approved_at: Option<String>,
    supersedes: Option<String>,
    superseded_by: Option<String>,
    supersede_reason: Option<String>,
    impression_count: i64,
    applied_count: i64,
    collision_count: i64,
    upvotes: i64,
    downvotes: i64,
    vote_score: i64,
    embedding: Vec<f32>,
    embedding_provider: Option<String>,
    embedding_model: Option<String>,
    embedding_dimensions: Option<i64>,
    created_at: String,
    updated_at: String,
    last_applied_at: Option<String>,
    last_collision_at: Option<String>,
}

#[derive(Debug, Clone, SurrealValue)]
struct PostRow {
    post_id: String,
    body: String,
    repo: Option<String>,
    tags: Vec<String>,
    status: String,
    author_id: String,
    author_name: String,
    author_email: Option<String>,
    author_is_agent: bool,
    approved_by: Option<String>,
    approved_at: Option<String>,
    supersedes: Option<String>,
    superseded_by: Option<String>,
    supersede_reason: Option<String>,
    impression_count: i64,
    applied_count: i64,
    collision_count: i64,
    upvotes: i64,
    downvotes: i64,
    vote_score: i64,
    created_at: String,
    updated_at: String,
    last_applied_at: Option<String>,
    last_collision_at: Option<String>,
    embedding_provider: Option<String>,
    embedding_model: Option<String>,
    embedding_dimensions: Option<i64>,
}

#[derive(Debug, Clone, SurrealValue)]
struct PostSearchRow {
    post_id: String,
    body: String,
    repo: Option<String>,
    tags: Vec<String>,
    status: String,
    author_id: String,
    author_name: String,
    author_email: Option<String>,
    author_is_agent: bool,
    approved_by: Option<String>,
    approved_at: Option<String>,
    supersedes: Option<String>,
    superseded_by: Option<String>,
    supersede_reason: Option<String>,
    impression_count: i64,
    applied_count: i64,
    collision_count: i64,
    upvotes: i64,
    downvotes: i64,
    vote_score: i64,
    created_at: String,
    updated_at: String,
    last_applied_at: Option<String>,
    last_collision_at: Option<String>,
    embedding_provider: Option<String>,
    embedding_model: Option<String>,
    embedding_dimensions: Option<i64>,
    dist: Option<f64>,
}

#[derive(Debug, Clone, SurrealValue)]
struct VoteRow {
    post_id: String,
    user_id: String,
    value: i64,
    updated_at: String,
}

#[derive(Debug, Clone, SurrealValue)]
struct CollisionRow {
    collision_id: String,
    post_id: String,
    restated_body: String,
    actor_id: String,
    actor_name: String,
    created_at: String,
}

#[derive(Debug, Clone, SurrealValue)]
struct ConflictRow {
    conflict_id: String,
    post_a_id: String,
    post_b_id: String,
    reason: String,
    source: String,
    status: String,
    reported_by_id: String,
    reported_by_name: String,
    resolution_note: Option<String>,
    winning_post_id: Option<String>,
    resolved_by: Option<String>,
    created_at: String,
    resolved_at: Option<String>,
}

fn parse_dt(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn map_err(e: impl std::fmt::Display) -> DomainError {
    DomainError::Storage(e.to_string())
}

impl From<ApprovedTagRow> for ApprovedTag {
    fn from(r: ApprovedTagRow) -> Self {
        Self {
            name: r.name,
            description: r.description,
            created_by: r.created_by,
            created_at: parse_dt(&r.created_at),
        }
    }
}

impl From<PostRow> for Post {
    fn from(r: PostRow) -> Self {
        Self {
            id: r.post_id,
            body: r.body,
            repo: r.repo,
            tags: r.tags,
            status: PostStatus::parse(&r.status).unwrap_or(PostStatus::Proposed),
            author_id: r.author_id,
            author_name: r.author_name,
            author_email: r.author_email,
            author_is_agent: r.author_is_agent,
            approved_by: r.approved_by,
            approved_at: r.approved_at.as_deref().map(parse_dt),
            supersedes: r.supersedes,
            superseded_by: r.superseded_by,
            supersede_reason: r.supersede_reason,
            impression_count: r.impression_count.max(0) as u64,
            applied_count: r.applied_count.max(0) as u64,
            collision_count: r.collision_count.max(0) as u64,
            upvotes: r.upvotes.max(0) as u64,
            downvotes: r.downvotes.max(0) as u64,
            vote_score: r.vote_score,
            created_at: parse_dt(&r.created_at),
            updated_at: parse_dt(&r.updated_at),
            last_applied_at: r.last_applied_at.as_deref().map(parse_dt),
            last_collision_at: r.last_collision_at.as_deref().map(parse_dt),
            embedding_provider: r.embedding_provider,
            embedding_model: r.embedding_model,
            embedding_dimensions: r.embedding_dimensions.and_then(|d| usize::try_from(d).ok()),
        }
    }
}

impl PostSearchRow {
    fn into_post_and_similarity(self) -> (Post, f64) {
        let sim = self
            .dist
            .map(similarity_from_cosine_distance)
            .unwrap_or(0.0);
        let row = PostRow {
            post_id: self.post_id,
            body: self.body,
            repo: self.repo,
            tags: self.tags,
            status: self.status,
            author_id: self.author_id,
            author_name: self.author_name,
            author_email: self.author_email,
            author_is_agent: self.author_is_agent,
            approved_by: self.approved_by,
            approved_at: self.approved_at,
            supersedes: self.supersedes,
            superseded_by: self.superseded_by,
            supersede_reason: self.supersede_reason,
            impression_count: self.impression_count,
            applied_count: self.applied_count,
            collision_count: self.collision_count,
            upvotes: self.upvotes,
            downvotes: self.downvotes,
            vote_score: self.vote_score,
            created_at: self.created_at,
            updated_at: self.updated_at,
            last_applied_at: self.last_applied_at,
            last_collision_at: self.last_collision_at,
            embedding_provider: self.embedding_provider,
            embedding_model: self.embedding_model,
            embedding_dimensions: self.embedding_dimensions,
        };
        (Post::from(row), sim)
    }
}

impl From<CollisionRow> for CollisionRecord {
    fn from(r: CollisionRow) -> Self {
        Self {
            id: r.collision_id,
            post_id: r.post_id,
            restated_body: r.restated_body,
            actor_id: r.actor_id,
            actor_name: r.actor_name,
            created_at: parse_dt(&r.created_at),
        }
    }
}

impl From<ConflictRow> for Conflict {
    fn from(r: ConflictRow) -> Self {
        Self {
            id: r.conflict_id,
            post_a_id: r.post_a_id,
            post_b_id: r.post_b_id,
            reason: r.reason,
            source: ConflictSource::parse(&r.source).unwrap_or(ConflictSource::AgentReported),
            status: ConflictStatus::parse(&r.status).unwrap_or(ConflictStatus::Open),
            reported_by_id: r.reported_by_id,
            reported_by_name: r.reported_by_name,
            resolution_note: r.resolution_note,
            winning_post_id: r.winning_post_id,
            resolved_by: r.resolved_by,
            created_at: parse_dt(&r.created_at),
            resolved_at: r.resolved_at.as_deref().map(parse_dt),
        }
    }
}

pub struct NewPostRecord {
    pub body: String,
    pub repo: Option<String>,
    pub tags: Vec<String>,
    pub status: PostStatus,
    pub author_id: String,
    pub author_name: String,
    pub author_email: Option<String>,
    pub author_is_agent: bool,
    pub approved_by: Option<String>,
    pub approved_at: Option<DateTime<Utc>>,
    pub supersedes: Option<String>,
    pub supersede_reason: Option<String>,
    pub embedding: Vec<f32>,
    pub embedding_provider: String,
    pub embedding_model: String,
    pub embedding_dimensions: usize,
}

/// SurrealDB-backed single-project storage and HNSW vector search layer.
#[derive(Clone)]
pub struct SurrealStore {
    db: Surreal<Any>,
    namespace: String,
    database: String,
    embedding_dimensions: usize,
    mutation_seq: Arc<AtomicU64>,
}

impl SurrealStore {
    /// Connects to an embedded (`surrealkv://path`, `mem://`) or remote (`ws://...`) SurrealDB
    /// instance and ensures schema & HNSW vector indexes exist.
    pub async fn connect(
        endpoint: &str,
        namespace: &str,
        database: &str,
        embedding_dimensions: usize,
    ) -> Result<Self, DomainError> {
        Self::connect_with_options(endpoint, namespace, database, embedding_dimensions, false).await
    }

    /// Connects to SurrealDB, optionally deferring creation of `post_embedding_hnsw` until
    /// `reindex_embeddings()` has rewritten stored vectors to `embedding_dimensions`.
    pub async fn connect_with_options(
        endpoint: &str,
        namespace: &str,
        database: &str,
        embedding_dimensions: usize,
        defer_embedding_index: bool,
    ) -> Result<Self, DomainError> {
        let db = any::connect(endpoint).await.map_err(map_err)?;
        db.use_ns(namespace)
            .use_db(database)
            .await
            .map_err(map_err)?;

        let store = Self {
            db,
            namespace: namespace.to_string(),
            database: database.to_string(),
            embedding_dimensions,
            mutation_seq: Arc::new(AtomicU64::new(0)),
        };
        store.init_schema(!defer_embedding_index).await?;
        Ok(store)
    }

    async fn init_schema(&self, create_embedding_index: bool) -> Result<(), DomainError> {
        migrations::run_migrations(&self.db, MIGRATIONS).await?;

        if create_embedding_index {
            self.ensure_embedding_index().await?;
        }
        Ok(())
    }

    /// Returns all schema migrations recorded in `_schema_migration` in ascending order.
    pub async fn applied_migrations(&self) -> Result<Vec<AppliedMigration>, DomainError> {
        migrations::list_applied_migrations(&self.db).await
    }

    /// Returns the highest applied schema migration version (`0` if none applied).
    pub async fn schema_version(&self) -> Result<u32, DomainError> {
        Ok(self
            .applied_migrations()
            .await?
            .last()
            .map(|m| m.version)
            .unwrap_or(0))
    }

    /// Runs an explicit slice of migrations against the active database.
    pub async fn apply_migrations(
        &self,
        migrations: &[Migration],
    ) -> Result<MigrationReport, DomainError> {
        migrations::run_migrations(&self.db, migrations).await
    }

    /// Ensures the `post_embedding_hnsw` index exists at `self.embedding_dimensions`.
    pub async fn ensure_embedding_index(&self) -> Result<(), DomainError> {
        let dim = self.embedding_dimensions;
        let idx_ddl = format!(
            "DEFINE INDEX IF NOT EXISTS post_embedding_hnsw ON post \
             FIELDS embedding HNSW DIMENSION {dim} DIST COSINE TYPE F32 EFC 150 M 12;"
        );
        self.db
            .query(idx_ddl)
            .await
            .map_err(map_err)?
            .check()
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("Incorrect vector dimension") {
                    DomainError::Storage(format!(
                        "{msg} (hint: restart with --reindex or --auto-reindex to re-embed stored posts for the active model/dimensions)"
                    ))
                } else {
                    DomainError::Storage(msg)
                }
            })?;
        Ok(())
    }

    pub fn embedding_dimensions(&self) -> usize {
        self.embedding_dimensions
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn database(&self) -> &str {
        &self.database
    }

    /// Monotonically increasing write sequence number incremented on every successful mutation.
    /// Used by periodic backup replication to skip redundant exports when no writes occurred.
    pub fn mutation_seq(&self) -> u64 {
        self.mutation_seq.load(Ordering::Acquire)
    }

    fn mark_mutated(&self) {
        self.mutation_seq.fetch_add(1, Ordering::AcqRel);
    }

    /// Lightweight readiness probe verifying SurrealDB responds to queries.
    pub async fn ping(&self) -> Result<(), DomainError> {
        self.db
            .query("RETURN true;")
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        Ok(())
    }

    /// Returns `true` when all Overseer tables contain zero rows.
    /// Uses `LIMIT 1` lookups so emptiness checks remain O(1) regardless of table size.
    pub async fn is_empty(&self) -> Result<bool, DomainError> {
        let mut resp = self
            .db
            .query(
                "SELECT post_id FROM post LIMIT 1; \
                 SELECT name FROM approved_tag LIMIT 1; \
                 SELECT post_id FROM vote LIMIT 1; \
                 SELECT collision_id FROM collision LIMIT 1; \
                 SELECT conflict_id FROM conflict LIMIT 1;",
            )
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;

        for idx in 0..5 {
            let rows: Vec<serde_json::Value> = resp.take(idx).map_err(map_err)?;
            if !rows.is_empty() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Starts a transactionally consistent streaming SurrealQL export of the active database.
    pub async fn export_stream(&self) -> Result<SurrealBackup, DomainError> {
        self.db.export(()).await.map_err(map_err)
    }

    /// Imports a SurrealQL snapshot file (`.surql`) into the active database.
    ///
    /// Always clears `_schema_migration` prior to import so snapshots carrying their own
    /// migration history do not collide on unique version records, and then runs any pending
    /// migrations to bring older snapshots forward to the running binary's schema version.
    ///
    /// When `clear_existing` is `true`, existing Overseer data tables are removed first so a
    /// forced restore replaces stale state cleanly without colliding on unique indexes.
    pub async fn import_file(&self, path: &Path, clear_existing: bool) -> Result<(), DomainError> {
        let pre_import_cleanup = if clear_existing {
            format!(
                "REMOVE TABLE IF EXISTS post; \
                 REMOVE TABLE IF EXISTS approved_tag; \
                 REMOVE TABLE IF EXISTS vote; \
                 REMOVE TABLE IF EXISTS collision; \
                 REMOVE TABLE IF EXISTS conflict; \
                 REMOVE TABLE IF EXISTS {};",
                migrations::MIGRATION_TABLE
            )
        } else {
            format!("REMOVE TABLE IF EXISTS {};", migrations::MIGRATION_TABLE)
        };
        self.db
            .query(pre_import_cleanup)
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;

        self.db.import(path).await.map_err(map_err)?;
        // Run any pending migrations while preserving the snapshot's HNSW index definition.
        self.init_schema(false).await?;
        self.mark_mutated();
        Ok(())
    }

    // ---- Pre-Approved Tags ----

    pub async fn upsert_approved_tag(
        &self,
        name: String,
        description: String,
        created_by: String,
    ) -> Result<ApprovedTag, DomainError> {
        let now = Utc::now().to_rfc3339();
        let row = ApprovedTagRow {
            name: name.clone(),
            description,
            created_by,
            created_at: now,
        };
        let mut resp = self
            .db
            .query(
                "UPSERT type::record('approved_tag', $name) CONTENT $row \
                 RETURN name, description, created_by, created_at;",
            )
            .bind(("name", name))
            .bind(("row", row))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<ApprovedTagRow> = resp.take(0).map_err(map_err)?;
        let tag = rows
            .into_iter()
            .next()
            .map(ApprovedTag::from)
            .ok_or_else(|| DomainError::Storage("failed to upsert approved tag".into()))?;
        self.mark_mutated();
        Ok(tag)
    }

    pub async fn delete_approved_tag(&self, name: &str) -> Result<(), DomainError> {
        self.db
            .query("DELETE type::record('approved_tag', $name);")
            .bind(("name", name.to_string()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        self.mark_mutated();
        Ok(())
    }

    pub async fn list_approved_tags(&self) -> Result<Vec<ApprovedTag>, DomainError> {
        let mut resp = self
            .db
            .query("SELECT name, description, created_by, created_at FROM approved_tag ORDER BY name ASC;")
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<ApprovedTagRow> = resp.take(0).map_err(map_err)?;
        Ok(rows.into_iter().map(ApprovedTag::from).collect())
    }

    // ---- Posts ----

    pub async fn create_post(&self, input: NewPostRecord) -> Result<Post, DomainError> {
        let id = Ulid::new().to_string().to_ascii_lowercase();
        let now = Utc::now().to_rfc3339();
        let row = PostInsertRow {
            post_id: id.clone(),
            body: input.body,
            repo: input.repo,
            tags: input.tags,
            status: input.status.as_str().to_string(),
            author_id: input.author_id,
            author_name: input.author_name,
            author_email: input.author_email,
            author_is_agent: input.author_is_agent,
            approved_by: input.approved_by,
            approved_at: input.approved_at.map(|dt| dt.to_rfc3339()),
            supersedes: input.supersedes,
            superseded_by: None,
            supersede_reason: input.supersede_reason,
            impression_count: 0,
            applied_count: 0,
            collision_count: 0,
            upvotes: 0,
            downvotes: 0,
            vote_score: 0,
            embedding: input.embedding,
            embedding_provider: Some(input.embedding_provider),
            embedding_model: Some(input.embedding_model),
            embedding_dimensions: Some(input.embedding_dimensions as i64),
            created_at: now.clone(),
            updated_at: now,
            last_applied_at: None,
            last_collision_at: None,
        };

        let sql = format!("CREATE type::record('post', $id) CONTENT $row RETURN {POST_FIELDS};");
        let mut resp = self
            .db
            .query(sql)
            .bind(("id", id))
            .bind(("row", row))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<PostRow> = resp.take(0).map_err(map_err)?;
        let post = rows
            .into_iter()
            .next()
            .map(Post::from)
            .ok_or_else(|| DomainError::Storage("failed to create post".into()))?;
        self.mark_mutated();
        Ok(post)
    }

    pub async fn get_post(&self, post_id: &str) -> Result<Option<Post>, DomainError> {
        let sql = format!("SELECT {POST_FIELDS} FROM post WHERE post_id = $id LIMIT 1;");
        let mut resp = self
            .db
            .query(sql)
            .bind(("id", post_id.to_string()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<PostRow> = resp.take(0).map_err(map_err)?;
        Ok(rows.into_iter().next().map(Post::from))
    }

    pub async fn list_posts(
        &self,
        status_filter: Option<PostStatus>,
        limit: usize,
    ) -> Result<Vec<Post>, DomainError> {
        let mut resp = match status_filter {
            Some(status) => {
                let sql = format!(
                    "SELECT {POST_FIELDS} FROM post WHERE status = $status \
                     ORDER BY vote_score DESC, applied_count DESC, created_at DESC LIMIT $limit;"
                );
                self.db
                    .query(sql)
                    .bind(("status", status.as_str().to_string()))
                    .bind(("limit", limit as i64))
                    .await
                    .map_err(map_err)?
                    .check()
                    .map_err(map_err)?
            }
            None => {
                let sql = format!(
                    "SELECT {POST_FIELDS} FROM post \
                     ORDER BY vote_score DESC, applied_count DESC, created_at DESC LIMIT $limit;"
                );
                self.db
                    .query(sql)
                    .bind(("limit", limit as i64))
                    .await
                    .map_err(map_err)?
                    .check()
                    .map_err(map_err)?
            }
        };
        let rows: Vec<PostRow> = resp.take(0).map_err(map_err)?;
        Ok(rows.into_iter().map(Post::from).collect())
    }

    /// Returns all posts in creation order (used for full embedding re-indexing and
    /// startup provenance checks).
    pub async fn list_all_posts(&self) -> Result<Vec<Post>, DomainError> {
        let sql = format!("SELECT {POST_FIELDS} FROM post ORDER BY created_at ASC;");
        let mut resp = self
            .db
            .query(sql)
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<PostRow> = resp.take(0).map_err(map_err)?;
        Ok(rows.into_iter().map(Post::from).collect())
    }

    /// Drops the existing HNSW embedding index so post vectors can be updated safely
    /// even when switching to an embedding model with different vector dimensions.
    pub async fn drop_embedding_index(&self) -> Result<(), DomainError> {
        self.db
            .query("REMOVE INDEX IF EXISTS post_embedding_hnsw ON post;")
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        self.mark_mutated();
        Ok(())
    }

    /// Rebuilds the HNSW embedding index at `self.embedding_dimensions` across all posts.
    pub async fn rebuild_embedding_index(&self) -> Result<(), DomainError> {
        let dim = self.embedding_dimensions;
        let sql = format!(
            "DEFINE INDEX OVERWRITE post_embedding_hnsw ON post \
             FIELDS embedding HNSW DIMENSION {dim} DIST COSINE TYPE F32 EFC 150 M 12;"
        );
        self.db
            .query(sql)
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        self.mark_mutated();
        Ok(())
    }

    /// Replaces a post's stored embedding vector and provenance metadata without altering
    /// its status, votes, or telemetry counters.
    pub async fn update_post_embedding(
        &self,
        post_id: &str,
        embedding: Vec<f32>,
        provider: &str,
        model: &str,
        dimensions: usize,
    ) -> Result<(), DomainError> {
        self.db
            .query(
                "UPDATE post SET embedding = $embedding, \
                 embedding_provider = $provider, \
                 embedding_model = $model, \
                 embedding_dimensions = $dimensions \
                 WHERE post_id = $id;",
            )
            .bind(("id", post_id.to_string()))
            .bind(("embedding", embedding))
            .bind(("provider", provider.to_string()))
            .bind(("model", model.to_string()))
            .bind(("dimensions", dimensions as i64))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        self.mark_mutated();
        Ok(())
    }

    /// Performs HNSW vector KNN search with exact-cosine fallback (preserving 100% recall
    /// when `repo_filter` is set by including global (`repo = None`) + matching repo posts).
    pub async fn vector_search(
        &self,
        query_embedding: Vec<f32>,
        candidate_limit: usize,
        repo_filter: Option<&str>,
    ) -> Result<Vec<(Post, f64)>, DomainError> {
        let k = (candidate_limit.saturating_mul(4)).max(32);
        let ef = k.max(64);

        let hnsw_sql = format!(
            "SELECT {POST_FIELDS}, vector::distance::knn() AS dist \
             FROM post \
             WHERE embedding <|{k}, {ef}|> $vec;"
        );

        let hnsw_results = match self
            .db
            .query(hnsw_sql)
            .bind(("vec", query_embedding.clone()))
            .await
        {
            Ok(resp) => match resp.check() {
                Ok(mut checked) => checked
                    .take::<Vec<PostSearchRow>>(0)
                    .unwrap_or_default()
                    .into_iter()
                    .map(PostSearchRow::into_post_and_similarity)
                    .filter(|(p, _)| match repo_filter {
                        Some(r) => p.repo.is_none() || p.repo.as_deref() == Some(r),
                        None => true,
                    })
                    .collect::<Vec<_>>(),
                Err(_) => Vec::new(),
            },
            Err(_) => Vec::new(),
        };

        if hnsw_results.len() >= candidate_limit {
            return Ok(hnsw_results);
        }

        let mut resp = match repo_filter {
            Some(repo) => {
                let fallback_sql = format!(
                    "SELECT {POST_FIELDS}, (1.0 - vector::similarity::cosine(embedding, $vec)) AS dist \
                     FROM post \
                     WHERE repo = NONE OR repo = NULL OR repo = $repo \
                     ORDER BY dist ASC \
                     LIMIT $limit;"
                );
                self.db
                    .query(fallback_sql)
                    .bind(("vec", query_embedding))
                    .bind(("repo", repo.to_string()))
                    .bind(("limit", candidate_limit as i64))
                    .await
                    .map_err(map_err)?
                    .check()
                    .map_err(map_err)?
            }
            None => {
                let fallback_sql = format!(
                    "SELECT {POST_FIELDS}, (1.0 - vector::similarity::cosine(embedding, $vec)) AS dist \
                     FROM post \
                     ORDER BY dist ASC \
                     LIMIT $limit;"
                );
                self.db
                    .query(fallback_sql)
                    .bind(("vec", query_embedding))
                    .bind(("limit", candidate_limit as i64))
                    .await
                    .map_err(map_err)?
                    .check()
                    .map_err(map_err)?
            }
        };

        let rows: Vec<PostSearchRow> = resp.take(0).map_err(map_err)?;
        Ok(rows
            .into_iter()
            .map(PostSearchRow::into_post_and_similarity)
            .collect())
    }

    /// Increments passive `impression_count` for posts returned by `search`.
    pub async fn record_impressions(&self, post_ids: &[String]) -> Result<(), DomainError> {
        if post_ids.is_empty() {
            return Ok(());
        }
        self.db
            .query("UPDATE post SET impression_count += 1 WHERE post_id IN $ids;")
            .bind(("ids", post_ids.to_vec()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        self.mark_mutated();
        Ok(())
    }

    /// Increments `applied_count` and updates `last_applied_at` when agents acknowledge usage via `ack_applied`.
    pub async fn record_applied(&self, post_ids: &[String]) -> Result<(), DomainError> {
        if post_ids.is_empty() {
            return Ok(());
        }
        let now = Utc::now().to_rfc3339();
        self.db
            .query(
                "UPDATE post SET applied_count += 1, last_applied_at = $now WHERE post_id IN $ids;",
            )
            .bind(("now", now))
            .bind(("ids", post_ids.to_vec()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        self.mark_mutated();
        Ok(())
    }

    /// Records a repeat-correction collision against an already-approved principle.
    pub async fn record_collision(
        &self,
        post_id: &str,
        restated_body: String,
        actor_id: String,
        actor_name: String,
    ) -> Result<Post, DomainError> {
        let cid = Ulid::new().to_string().to_ascii_lowercase();
        let now = Utc::now().to_rfc3339();
        let row = CollisionRow {
            collision_id: cid.clone(),
            post_id: post_id.to_string(),
            restated_body,
            actor_id,
            actor_name,
            created_at: now.clone(),
        };

        let sql = format!(
            "CREATE type::record('collision', $cid) CONTENT $row; \
             UPDATE post SET collision_count += 1, last_collision_at = $now, updated_at = $now \
             WHERE post_id = $post_id RETURN {POST_FIELDS};"
        );
        let mut resp = self
            .db
            .query(sql)
            .bind(("cid", cid))
            .bind(("row", row))
            .bind(("now", now))
            .bind(("post_id", post_id.to_string()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;

        let rows: Vec<PostRow> = resp.take(1).map_err(map_err)?;
        let post = rows
            .into_iter()
            .next()
            .map(Post::from)
            .ok_or_else(|| DomainError::PostNotFound(post_id.to_string()))?;
        self.mark_mutated();
        Ok(post)
    }

    pub async fn list_recent_collisions(
        &self,
        limit: usize,
    ) -> Result<Vec<CollisionRecord>, DomainError> {
        let mut resp = self
            .db
            .query(
                "SELECT collision_id, post_id, restated_body, actor_id, actor_name, created_at \
                 FROM collision ORDER BY created_at DESC LIMIT $limit;",
            )
            .bind(("limit", limit as i64))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<CollisionRow> = resp.take(0).map_err(map_err)?;
        Ok(rows.into_iter().map(CollisionRecord::from).collect())
    }

    pub async fn mark_superseded(
        &self,
        old_post_id: &str,
        new_post_id: &str,
        reason: Option<String>,
    ) -> Result<Post, DomainError> {
        let now = Utc::now().to_rfc3339();
        let sql = format!(
            "UPDATE post SET status = 'superseded', superseded_by = $new_id, \
             supersede_reason = $reason, updated_at = $now \
             WHERE post_id = $old_id RETURN {POST_FIELDS};"
        );
        let mut resp = self
            .db
            .query(sql)
            .bind(("old_id", old_post_id.to_string()))
            .bind(("new_id", new_post_id.to_string()))
            .bind(("reason", reason))
            .bind(("now", now))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<PostRow> = resp.take(0).map_err(map_err)?;
        let post = rows
            .into_iter()
            .next()
            .map(Post::from)
            .ok_or_else(|| DomainError::PostNotFound(old_post_id.to_string()))?;
        self.mark_mutated();
        Ok(post)
    }

    pub async fn update_post_status(
        &self,
        post_id: &str,
        status: PostStatus,
        approved_by: Option<String>,
    ) -> Result<Post, DomainError> {
        let now = Utc::now().to_rfc3339();
        let approved_at = approved_by.as_ref().map(|_| now.clone());
        let sql = if approved_by.is_some() {
            format!(
                "UPDATE post SET status = $status, approved_by = $approved_by, approved_at = $approved_at, updated_at = $now \
                 WHERE post_id = $id RETURN {POST_FIELDS};"
            )
        } else {
            format!(
                "UPDATE post SET status = $status, updated_at = $now \
                 WHERE post_id = $id RETURN {POST_FIELDS};"
            )
        };
        let mut resp = self
            .db
            .query(sql)
            .bind(("id", post_id.to_string()))
            .bind(("status", status.as_str().to_string()))
            .bind(("approved_by", approved_by))
            .bind(("approved_at", approved_at))
            .bind(("now", now))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<PostRow> = resp.take(0).map_err(map_err)?;
        let post = rows
            .into_iter()
            .next()
            .map(Post::from)
            .ok_or_else(|| DomainError::PostNotFound(post_id.to_string()))?;
        self.mark_mutated();
        Ok(post)
    }

    // ---- Votes ----

    pub async fn cast_vote(
        &self,
        post_id: &str,
        user_id: &str,
        value: i8,
    ) -> Result<VoteResult, DomainError> {
        if !matches!(value, -1..=1) {
            return Err(DomainError::InvalidVote(value));
        }
        if self.get_post(post_id).await?.is_none() {
            return Err(DomainError::PostNotFound(post_id.to_string()));
        }

        let vote_key = format!("{post_id}__{user_id}");
        if value == 0 {
            self.db
                .query("DELETE type::record('vote', $vk);")
                .bind(("vk", vote_key))
                .await
                .map_err(map_err)?
                .check()
                .map_err(map_err)?;
        } else {
            let row = VoteRow {
                post_id: post_id.to_string(),
                user_id: user_id.to_string(),
                value: value as i64,
                updated_at: Utc::now().to_rfc3339(),
            };
            self.db
                .query("UPSERT type::record('vote', $vk) CONTENT $row;")
                .bind(("vk", vote_key))
                .bind(("row", row))
                .await
                .map_err(map_err)?
                .check()
                .map_err(map_err)?;
        }

        let mut resp = self
            .db
            .query("SELECT post_id, user_id, value, updated_at FROM vote WHERE post_id = $post_id;")
            .bind(("post_id", post_id.to_string()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let votes: Vec<VoteRow> = resp.take(0).map_err(map_err)?;
        let mut upvotes: u64 = 0;
        let mut downvotes: u64 = 0;
        for v in votes {
            if v.value > 0 {
                upvotes += 1;
            } else if v.value < 0 {
                downvotes += 1;
            }
        }
        let vote_score = (upvotes as i64) - (downvotes as i64);
        let now = Utc::now().to_rfc3339();

        self.db
            .query(
                "UPDATE post SET upvotes = $up, downvotes = $down, vote_score = $score, updated_at = $now WHERE post_id = $post_id;",
            )
            .bind(("up", upvotes as i64))
            .bind(("down", downvotes as i64))
            .bind(("score", vote_score))
            .bind(("now", now))
            .bind(("post_id", post_id.to_string()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;

        self.mark_mutated();
        Ok(VoteResult {
            post_id: post_id.to_string(),
            upvotes,
            downvotes,
            vote_score,
            your_vote: value,
        })
    }

    pub async fn list_user_votes(
        &self,
        user_id: &str,
    ) -> Result<std::collections::HashMap<String, i8>, DomainError> {
        let mut resp = self
            .db
            .query("SELECT post_id, user_id, value, updated_at FROM vote WHERE user_id = $uid;")
            .bind(("uid", user_id.to_string()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<VoteRow> = resp.take(0).map_err(map_err)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.post_id, r.value.clamp(-1, 1) as i8))
            .collect())
    }

    // ---- Conflicts (non-destructive open edges; never mutates approved post status) ----

    pub async fn find_open_conflict_between(
        &self,
        post_a_id: &str,
        post_b_id: &str,
    ) -> Result<Option<Conflict>, DomainError> {
        let sql = format!(
            "SELECT {CONFLICT_FIELDS} FROM conflict \
             WHERE status = 'open' AND ((post_a_id = $a AND post_b_id = $b) OR (post_a_id = $b AND post_b_id = $a)) \
             LIMIT 1;"
        );
        let mut resp = self
            .db
            .query(sql)
            .bind(("a", post_a_id.to_string()))
            .bind(("b", post_b_id.to_string()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<ConflictRow> = resp.take(0).map_err(map_err)?;
        Ok(rows.into_iter().next().map(Conflict::from))
    }

    pub async fn create_conflict(
        &self,
        post_a_id: String,
        post_b_id: String,
        reason: String,
        source: ConflictSource,
        reported_by_id: String,
        reported_by_name: String,
    ) -> Result<Conflict, DomainError> {
        if let Some(existing) = self
            .find_open_conflict_between(&post_a_id, &post_b_id)
            .await?
        {
            return Ok(existing);
        }

        let cid = Ulid::new().to_string().to_ascii_lowercase();
        let now = Utc::now().to_rfc3339();
        let row = ConflictRow {
            conflict_id: cid.clone(),
            post_a_id,
            post_b_id,
            reason,
            source: source.as_str().to_string(),
            status: ConflictStatus::Open.as_str().to_string(),
            reported_by_id,
            reported_by_name,
            resolution_note: None,
            winning_post_id: None,
            resolved_by: None,
            created_at: now,
            resolved_at: None,
        };

        let sql =
            format!("CREATE type::record('conflict', $cid) CONTENT $row RETURN {CONFLICT_FIELDS};");
        let mut resp = self
            .db
            .query(sql)
            .bind(("cid", cid))
            .bind(("row", row))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;

        let rows: Vec<ConflictRow> = resp.take(0).map_err(map_err)?;
        let conflict = rows
            .into_iter()
            .next()
            .map(Conflict::from)
            .ok_or_else(|| DomainError::Storage("failed to create conflict".into()))?;
        self.mark_mutated();
        Ok(conflict)
    }

    pub async fn get_conflict(&self, conflict_id: &str) -> Result<Option<Conflict>, DomainError> {
        let sql =
            format!("SELECT {CONFLICT_FIELDS} FROM conflict WHERE conflict_id = $id LIMIT 1;");
        let mut resp = self
            .db
            .query(sql)
            .bind(("id", conflict_id.to_string()))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<ConflictRow> = resp.take(0).map_err(map_err)?;
        Ok(rows.into_iter().next().map(Conflict::from))
    }

    pub async fn list_conflicts(
        &self,
        status: Option<ConflictStatus>,
    ) -> Result<Vec<Conflict>, DomainError> {
        let mut resp = match status {
            Some(st) => {
                let sql = format!(
                    "SELECT {CONFLICT_FIELDS} FROM conflict WHERE status = $status ORDER BY created_at DESC;"
                );
                self.db
                    .query(sql)
                    .bind(("status", st.as_str().to_string()))
                    .await
                    .map_err(map_err)?
                    .check()
                    .map_err(map_err)?
            }
            None => {
                let sql =
                    format!("SELECT {CONFLICT_FIELDS} FROM conflict ORDER BY created_at DESC;");
                self.db
                    .query(sql)
                    .await
                    .map_err(map_err)?
                    .check()
                    .map_err(map_err)?
            }
        };
        let rows: Vec<ConflictRow> = resp.take(0).map_err(map_err)?;
        Ok(rows.into_iter().map(Conflict::from).collect())
    }

    pub async fn resolve_conflict(
        &self,
        conflict_id: &str,
        winning_post_id: Option<String>,
        resolution_note: String,
        resolved_by: String,
    ) -> Result<Conflict, DomainError> {
        let now = Utc::now().to_rfc3339();
        let sql = format!(
            "UPDATE conflict SET status = 'resolved', winning_post_id = $win, \
             resolution_note = $note, resolved_by = $by, resolved_at = $now \
             WHERE conflict_id = $id RETURN {CONFLICT_FIELDS};"
        );
        let mut resp = self
            .db
            .query(sql)
            .bind(("id", conflict_id.to_string()))
            .bind(("win", winning_post_id))
            .bind(("note", resolution_note))
            .bind(("by", resolved_by))
            .bind(("now", now))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        let rows: Vec<ConflictRow> = resp.take(0).map_err(map_err)?;
        let conflict = rows
            .into_iter()
            .next()
            .map(Conflict::from)
            .ok_or_else(|| DomainError::ConflictNotFound(conflict_id.to_string()))?;
        self.mark_mutated();
        Ok(conflict)
    }

    /// Resolves any other open conflicts involving a post that was just rejected or superseded.
    pub async fn close_open_conflicts_for_retired_post(
        &self,
        retired_post_id: &str,
        note: &str,
        resolved_by: &str,
    ) -> Result<(), DomainError> {
        let now = Utc::now().to_rfc3339();
        self.db
            .query(
                "UPDATE conflict SET status = 'resolved', resolution_note = $note, \
                 resolved_by = $by, resolved_at = $now \
                 WHERE status = 'open' AND (post_a_id = $pid OR post_b_id = $pid);",
            )
            .bind(("pid", retired_post_id.to_string()))
            .bind(("note", note.to_string()))
            .bind(("by", resolved_by.to_string()))
            .bind(("now", now))
            .await
            .map_err(map_err)?
            .check()
            .map_err(map_err)?;
        self.mark_mutated();
        Ok(())
    }
}
