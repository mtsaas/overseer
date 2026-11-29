use async_trait::async_trait;

use crate::auth::{
    AuthError, AuthProvider, AuthorityLevel, OAuthProtectedResourceMetadata, Principal,
};

/// Opt-in local development [`AuthProvider`] for running Overseer locally without
/// provisioning a Microsoft Entra ID tenant.
///
/// Accepts bearer tokens formatted as:
///   `dev:<username>:<role>[:agent]`
/// where `<role>` is `admin`, `authoritative`, or `contributor`.
///
/// Example tokens:
/// - `dev:alice:admin`
/// - `dev:bob:authoritative`
/// - `dev:carol:contributor`
/// - `dev:ci-bot:contributor:agent`
#[derive(Debug, Default)]
pub struct DevAuthProvider;

impl DevAuthProvider {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl AuthProvider for DevAuthProvider {
    fn name(&self) -> &'static str {
        "dev"
    }

    async fn authenticate(&self, bearer_token: &str) -> Result<Principal, AuthError> {
        let token = bearer_token.trim();
        if token.is_empty() {
            return Err(AuthError::MissingToken);
        }

        let parts: Vec<&str> = token.split(':').collect();
        if parts.len() < 3 || parts[0] != "dev" || parts[1].is_empty() {
            return Err(AuthError::InvalidToken(
                "dev token must match 'dev:<username>:<admin|authoritative|contributor>[:agent]'"
                    .into(),
            ));
        }

        let username = parts[1];
        let authority = match parts[2] {
            "admin" => AuthorityLevel::Admin,
            "authoritative" | "auth" => AuthorityLevel::Authoritative,
            "contributor" | "user" => AuthorityLevel::Contributor,
            other => {
                return Err(AuthError::InvalidToken(format!(
                    "unknown dev role '{other}'; expected admin, authoritative, or contributor"
                )));
            }
        };

        let is_agent = parts.get(3).is_some_and(|flag| *flag == "agent");

        Ok(Principal {
            id: format!("dev-{username}"),
            display_name: username.to_string(),
            email: Some(format!("{username}@local.dev")),
            tenant_id: Some("local-dev".to_string()),
            roles: vec![format!("{authority:?}")],
            groups: vec![],
            authority,
            is_agent,
        })
    }

    fn oauth_metadata(&self, resource_url: &str) -> OAuthProtectedResourceMetadata {
        OAuthProtectedResourceMetadata {
            resource: resource_url.trim_end_matches('/').to_string(),
            authorization_servers: vec![],
            scopes_supported: vec!["overseer.dev".to_string()],
            bearer_methods_supported: vec!["header".to_string()],
        }
    }
}
