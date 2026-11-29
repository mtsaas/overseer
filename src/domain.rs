use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const MAX_POST_BODY_CHARS: usize = 250;
pub const MAX_TAGS_PER_POST: usize = 5;
pub const MAX_REASON_CHARS: usize = 500;
pub const MAX_REPO_CHARS: usize = 160;

#[derive(Debug, Error)]
pub enum DomainError {
    #[error("post body cannot be empty")]
    EmptyBody,

    #[error("post body is {actual} characters; maximum is {max} characters")]
    BodyTooLong { actual: usize, max: usize },

    #[error("at least one pre-approved hashtag is required")]
    NoTags,

    #[error("too many tags ({actual}); maximum is {max}")]
    TooManyTags { actual: usize, max: usize },

    #[error("invalid hashtag '{0}': must be 1-40 lowercase letters, digits, '-' or '_'")]
    InvalidTagFormat(String),

    #[error("invalid git repository '{0}': expected e.g. 'org/repo' or a git remote URL")]
    InvalidRepoFormat(String),

    #[error("unapproved hashtag(s): {unapproved:?}. Approved tags: {approved:?}")]
    UnapprovedTags {
        unapproved: Vec<String>,
        approved: Vec<String>,
    },

    #[error("post '{0}' not found")]
    PostNotFound(String),

    #[error("conflict '{0}' not found")]
    ConflictNotFound(String),

    #[error("conflict '{0}' is already resolved")]
    ConflictAlreadyResolved(String),

    #[error("cannot report a conflict between a post and itself ('{0}')")]
    SelfConflict(String),

    #[error("reason/context is {actual} characters; maximum is {max} characters")]
    TextTooLong { actual: usize, max: usize },

    #[error("reason/query cannot be empty")]
    EmptyReason,

    #[error("forbidden: {0}")]
    Forbidden(String),

    #[error("invalid state transition: {0}")]
    InvalidState(String),

    #[error("invalid vote value {0}: must be 1 (upvote), -1 (downvote), or 0 (remove vote)")]
    InvalidVote(i8),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("embedding error: {0}")]
    Embedding(String),

    #[error("decision model error: {0}")]
    Decision(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostStatus {
    /// Active, human-approved engineering principle served to agents.
    Authoritative,
    /// Suggested by a contributor/agent; awaits human review before being served.
    Proposed,
    /// Retired in favor of a newer principle.
    Superseded,
    /// Rejected during human review.
    Rejected,
}

impl PostStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            PostStatus::Authoritative => "authoritative",
            PostStatus::Proposed => "proposed",
            PostStatus::Superseded => "superseded",
            PostStatus::Rejected => "rejected",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "authoritative" => Some(PostStatus::Authoritative),
            "proposed" => Some(PostStatus::Proposed),
            "superseded" => Some(PostStatus::Superseded),
            "rejected" => Some(PostStatus::Rejected),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovedTag {
    pub name: String,
    pub description: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Post {
    pub id: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub tags: Vec<String>,
    pub status: PostStatus,
    pub author_id: String,
    pub author_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_email: Option<String>,
    pub author_is_agent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersede_reason: Option<String>,
    /// Passive search impressions (observability only; does not boost search rank).
    pub impression_count: u64,
    /// Explicit agent acknowledgements via `ack_applied` (boosts search rank).
    pub applied_count: u64,
    /// Number of times a subsequent submission restated this already-approved principle.
    pub collision_count: u64,
    pub upvotes: u64,
    pub downvotes: u64,
    pub vote_score: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_applied_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_collision_at: Option<DateTime<Utc>>,
    /// Embedding provider used to generate this post's vector (e.g. `openai`, `anthropic`, `local`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_provider: Option<String>,
    /// Embedding model identifier used to generate this post's vector (e.g. `text-embedding-3-small`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
    /// Vector dimensions of this post's stored embedding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_dimensions: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollisionRecord {
    pub id: String,
    pub post_id: String,
    pub restated_body: String,
    pub actor_id: String,
    pub actor_name: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictStatus {
    Open,
    Resolved,
}

impl ConflictStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConflictStatus::Open => "open",
            ConflictStatus::Resolved => "resolved",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(ConflictStatus::Open),
            "resolved" => Some(ConflictStatus::Resolved),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictSource {
    ServerAuto,
    AgentReported,
}

impl ConflictSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConflictSource::ServerAuto => "server_auto",
            ConflictSource::AgentReported => "agent_reported",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "server_auto" => Some(ConflictSource::ServerAuto),
            "agent_reported" => Some(ConflictSource::AgentReported),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conflict {
    pub id: String,
    pub post_a_id: String,
    pub post_b_id: String,
    pub reason: String,
    pub source: ConflictSource,
    pub status: ConflictStatus,
    pub reported_by_id: String,
    pub reported_by_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winning_post_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreBreakdown {
    pub total: f64,
    pub similarity: f64,
    pub vote_boost: f64,
    pub applied_boost: f64,
    pub status_multiplier: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedPost {
    pub post: Post,
    pub score: ScoreBreakdown,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_conflicts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoteResult {
    pub post_id: String,
    pub upvotes: u64,
    pub downvotes: u64,
    pub vote_score: i64,
    pub your_vote: i8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PublishOutcome {
    Created {
        post: Post,
        auto_tagged: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        detected_conflicts: Vec<Conflict>,
    },
    /// The incoming submission duplicated an already-approved principle; recorded as a
    /// repeat-correction collision rather than creating a duplicate post.
    Collision {
        existing_post: Post,
        collision_count: u64,
        message: String,
    },
}

// ---- Validation & Normalization Helpers ----

pub fn validate_post_body(raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DomainError::EmptyBody);
    }
    let char_count = trimmed.chars().count();
    if char_count > MAX_POST_BODY_CHARS {
        return Err(DomainError::BodyTooLong {
            actual: char_count,
            max: MAX_POST_BODY_CHARS,
        });
    }
    Ok(trimmed.to_string())
}

pub fn normalize_tag(raw: &str) -> Result<String, DomainError> {
    let stripped = raw.trim().trim_start_matches('#').to_ascii_lowercase();
    let valid = !stripped.is_empty()
        && stripped.len() <= 40
        && stripped
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !valid {
        return Err(DomainError::InvalidTagFormat(raw.to_string()));
    }
    Ok(stripped)
}

pub fn normalize_tags(raw_tags: &[String]) -> Result<Vec<String>, DomainError> {
    if raw_tags.is_empty() {
        return Err(DomainError::NoTags);
    }
    let mut out = Vec::with_capacity(raw_tags.len());
    for raw in raw_tags {
        let tag = normalize_tag(raw)?;
        if !out.contains(&tag) {
            out.push(tag);
        }
    }
    if out.len() > MAX_TAGS_PER_POST {
        return Err(DomainError::TooManyTags {
            actual: out.len(),
            max: MAX_TAGS_PER_POST,
        });
    }
    Ok(out)
}

/// Normalizes an optional git repository identifier or remote URL into a canonical lowercase path
/// (e.g. `git@github.com:Acme/Payments-Api.git`, `https://github.com/acme/payments-api`, and
/// `acme/payments-api` all normalize to `Some("acme/payments-api")`).
pub fn normalize_repo(raw: Option<&str>) -> Result<Option<String>, DomainError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut s = trimmed.to_string();

    // Strip URL scheme + authority (e.g. https://github.com/org/repo, ssh://git@host/org/repo)
    if let Some(scheme_pos) = s.find("://") {
        let after_scheme = &s[scheme_pos + 3..];
        let Some(slash_pos) = after_scheme.find('/') else {
            return Err(DomainError::InvalidRepoFormat(trimmed.to_string()));
        };
        s = after_scheme[slash_pos + 1..].to_string();
    } else if let Some(at_pos) = s.find('@') {
        // SCP-like SSH syntax: git@github.com:org/repo.git
        let after_at = &s[at_pos + 1..];
        if let Some(colon_pos) = after_at.find(':') {
            s = after_at[colon_pos + 1..].to_string();
        } else if let Some(slash_pos) = after_at.find('/') {
            s = after_at[slash_pos + 1..].to_string();
        } else {
            return Err(DomainError::InvalidRepoFormat(trimmed.to_string()));
        }
    }

    // Strip query string / fragment if present
    if let Some(q) = s.find(['?', '#']) {
        s.truncate(q);
    }

    let mut normalized = s
        .trim()
        .trim_matches('/')
        .to_ascii_lowercase();

    if let Some(without_git) = normalized.strip_suffix(".git") {
        normalized = without_git.trim_end_matches('/').to_string();
    }

    // Collapse Azure DevOps `/_git/` segment cleanly (org/project/_git/repo -> org/project/repo)
    normalized = normalized.replace("/_git/", "/");

    let valid = !normalized.is_empty()
        && normalized.len() <= MAX_REPO_CHARS
        && !normalized.contains("..")
        && !normalized.contains("//")
        && normalized.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '/' | '-' | '_' | '.')
        });

    if !valid {
        return Err(DomainError::InvalidRepoFormat(trimmed.to_string()));
    }

    Ok(Some(normalized))
}

pub fn validate_reason(raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DomainError::EmptyReason);
    }
    let count = trimmed.chars().count();
    if count > MAX_REASON_CHARS {
        return Err(DomainError::TextTooLong {
            actual: count,
            max: MAX_REASON_CHARS,
        });
    }
    Ok(trimmed.to_string())
}

/// Composes the canonical text embedded into the vector index for a principle.
pub fn compose_embedding_text(body: &str, tags: &[String]) -> String {
    let mut text = String::with_capacity(body.len() + 64);
    text.push_str(body);
    if !tags.is_empty() {
        text.push_str("\nTags: ");
        for (i, t) in tags.iter().enumerate() {
            if i > 0 {
                text.push(' ');
            }
            text.push('#');
            text.push_str(t);
        }
    }
    text
}

/// Returns which of two authoritative posts stays live during `search` when they have an open conflict.
/// Higher `vote_score` wins; ties break in favor of the newer post (then lexicographical ID).
pub fn authoritative_conflict_loser<'a>(a: &'a Post, b: &'a Post) -> &'a str {
    let a_key = (a.vote_score, a.created_at, a.id.as_str());
    let b_key = (b.vote_score, b.created_at, b.id.as_str());
    if a_key >= b_key {
        &b.id
    } else {
        &a.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_250_char_post_limit() {
        let exact = "a".repeat(250);
        assert!(validate_post_body(&exact).is_ok());

        let too_long = "a".repeat(251);
        assert!(matches!(
            validate_post_body(&too_long),
            Err(DomainError::BodyTooLong {
                actual: 251,
                max: 250
            })
        ));
    }

    #[test]
    fn normalizes_and_dedups_hashtags() {
        let tags = normalize_tags(&[
            "#Rust".into(),
            "rust".into(),
            " #API-Design ".into(),
            "gotcha".into(),
        ])
        .unwrap();
        assert_eq!(tags, vec!["rust", "api-design", "gotcha"]);
    }

    #[test]
    fn normalizes_git_repository_identifiers() {
        assert_eq!(normalize_repo(None).unwrap(), None);
        assert_eq!(normalize_repo(Some("   ")).unwrap(), None);
        assert_eq!(
            normalize_repo(Some("Acme/Payments-Api")).unwrap(),
            Some("acme/payments-api".into())
        );
        assert_eq!(
            normalize_repo(Some("https://github.com/Acme/Payments-Api.git")).unwrap(),
            Some("acme/payments-api".into())
        );
        assert_eq!(
            normalize_repo(Some("git@github.com:Acme/Payments-Api.git")).unwrap(),
            Some("acme/payments-api".into())
        );
        assert_eq!(
            normalize_repo(Some("ssh://git@github.com/Acme/Payments-Api.git")).unwrap(),
            Some("acme/payments-api".into())
        );
        assert_eq!(
            normalize_repo(Some("https://dev.azure.com/contoso/Core/_git/Billing")).unwrap(),
            Some("contoso/core/billing".into())
        );
        assert_eq!(
            normalize_repo(Some("local-service")).unwrap(),
            Some("local-service".into())
        );
        assert!(normalize_repo(Some("bad repo with spaces")).is_err());
    }
}
