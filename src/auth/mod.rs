pub mod dev;
pub mod entra;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("missing bearer token")]
    MissingToken,

    #[error("invalid token: {0}")]
    InvalidToken(String),

    #[error("token expired")]
    Expired,

    #[error("auth provider upstream error: {0}")]
    Upstream(String),

    #[error("misconfigured auth provider: {0}")]
    Configuration(String),
}

/// Permission tier mapped from the identity provider's roles, groups, or allowlists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityLevel {
    /// Can search, retrieve, reinforce, report conflicts, and submit *proposed*
    /// posts/supersedes that require approval before becoming authoritative.
    Contributor,
    /// Can publish and supersede *authoritative* posts directly, approve/reject
    /// proposals, and resolve conflicts.
    Authoritative,
    /// All authoritative permissions plus board and pre-approved hashtag administration.
    Admin,
}

/// Authenticated identity resolved from an auth provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Principal {
    pub id: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    pub roles: Vec<String>,
    pub groups: Vec<String>,
    pub authority: AuthorityLevel,
    /// True when the token represents an autonomous/app-only agent rather than a human.
    pub is_agent: bool,
}

impl Principal {
    /// Whether this principal (or an agent acting on their behalf) creates authoritative posts directly.
    pub fn can_publish_authoritative(&self) -> bool {
        self.authority >= AuthorityLevel::Authoritative
    }

    /// Whether this principal can approve/reject proposed posts and resolve conflicts.
    pub fn can_approve(&self) -> bool {
        self.authority >= AuthorityLevel::Authoritative
    }

    /// Whether this principal can create boards and manage pre-approved hashtags.
    pub fn can_manage_boards(&self) -> bool {
        self.authority >= AuthorityLevel::Admin
    }

    /// Human upvotes/downvotes are the highest-weight ranking signal and require a human identity.
    pub fn can_cast_human_vote(&self) -> bool {
        !self.is_agent
    }
}

/// RFC 9728 OAuth 2.0 Protected Resource Metadata served for MCP clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthProtectedResourceMetadata {
    pub resource: String,
    pub authorization_servers: Vec<String>,
    pub scopes_supported: Vec<String>,
    pub bearer_methods_supported: Vec<String>,
}

/// Upstream OAuth 2.0 endpoints used by Overseer's stateless OAuth proxy
/// (strips MCP's RFC 8707 `resource` parameter for providers like Entra ID that
/// otherwise reject localhost/internal URLs with `AADSTS9010010`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthUpstreamEndpoints {
    pub authorize_url: String,
    pub token_url: String,
}

/// Pluggable authentication provider trait.
///
/// Implement this trait to integrate any OIDC / OAuth 2.1 identity provider.
/// Currently implemented for Microsoft Entra ID (`entra::EntraAuthProvider`)
/// and an explicit opt-in local development provider (`dev::DevAuthProvider`).
#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// Human-readable provider identifier (e.g., `"entra"`).
    fn name(&self) -> &'static str;

    /// Validates a raw bearer token (without the `"Bearer "` prefix) and maps claims to a `Principal`.
    async fn authenticate(&self, bearer_token: &str) -> Result<Principal, AuthError>;

    /// Returns RFC 9728 metadata so MCP clients can automatically discover OAuth sign-in endpoints.
    fn oauth_metadata(&self, resource_url: &str) -> OAuthProtectedResourceMetadata;

    /// Optional upstream OAuth authorize/token URLs when Overseer should expose a stateless
    /// `/oauth/authorize` + `/oauth/token` facade to normalize RFC 8707 `resource` parameters.
    fn oauth_upstream(&self) -> Option<OAuthUpstreamEndpoints> {
        None
    }
}
