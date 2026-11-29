use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::auth::{
    AuthError, AuthProvider, AuthorityLevel, OAuthProtectedResourceMetadata,
    OAuthUpstreamEndpoints, Principal,
};

/// Configuration for Microsoft Entra ID (Azure AD) OAuth 2.1 / OIDC authentication.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntraConfig {
    /// Entra Tenant ID (GUID) or tenant domain.
    pub tenant_id: String,
    /// Application (client) ID registered in Entra ID.
    pub client_id: String,
    /// Optional explicit API audience (defaults to accepting both `{client_id}` and `api://{client_id}`).
    #[serde(default)]
    pub audience: Option<String>,
    /// Optional custom authority base URL (defaults to `https://login.microsoftonline.com`).
    #[serde(default = "default_authority_host")]
    pub authority_host: String,
    /// Optional explicit JWKS URL override (bypasses OIDC discovery if set).
    #[serde(default)]
    pub jwks_uri: Option<String>,
    /// Entra App Roles granted `Admin` authority (default: `["Overseer.Admin"]`).
    #[serde(default = "default_admin_roles")]
    pub admin_roles: Vec<String>,
    /// Entra App Roles granted `Authoritative` authority (default: `["Overseer.Authoritative"]`).
    #[serde(default = "default_authoritative_roles")]
    pub authoritative_roles: Vec<String>,
    /// Entra Security Group Object IDs granted `Admin` authority.
    #[serde(default)]
    pub admin_groups: Vec<String>,
    /// Entra Security Group Object IDs granted `Authoritative` authority.
    #[serde(default)]
    pub authoritative_groups: Vec<String>,
    /// Explicit UPNs / emails / OIDs granted `Authoritative` authority.
    #[serde(default)]
    pub authoritative_users: Vec<String>,
    /// Explicit UPNs / emails / OIDs granted `Admin` authority.
    #[serde(default)]
    pub admin_users: Vec<String>,
    /// OAuth scopes advertised in RFC 9728 metadata (defaults to `["api://{client_id}/overseer.access"]`).
    #[serde(default)]
    pub scopes: Vec<String>,
    /// JWKS cache TTL in seconds (default: 3600).
    #[serde(default = "default_jwks_ttl_secs")]
    pub jwks_cache_ttl_secs: u64,
}

fn default_authority_host() -> String {
    "https://login.microsoftonline.com".to_string()
}

fn default_admin_roles() -> Vec<String> {
    vec!["Overseer.Admin".to_string()]
}

fn default_authoritative_roles() -> Vec<String> {
    vec!["Overseer.Authoritative".to_string()]
}

fn default_jwks_ttl_secs() -> u64 {
    3600
}

#[derive(Debug, Deserialize)]
struct OidcDiscoveryDocument {
    jwks_uri: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct JwkSet {
    pub keys: Vec<Jwk>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Jwk {
    pub kid: Option<String>,
    pub kty: String,
    #[serde(rename = "use")]
    pub key_use: Option<String>,
    pub n: Option<String>,
    pub e: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EntraClaims {
    sub: String,
    #[serde(default)]
    oid: Option<String>,
    #[serde(default)]
    tid: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    upn: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    groups: Vec<String>,
    /// `"app"` for client-credentials / autonomous app tokens, `"user"` for delegated tokens.
    #[serde(default)]
    idtyp: Option<String>,
    #[serde(default)]
    iss: Option<String>,
}

struct CachedJwks {
    keys: HashMap<String, DecodingKey>,
    fetched_at: Instant,
    jwks_uri: Option<String>,
    static_only: bool,
}

/// Microsoft Entra ID implementation of [`AuthProvider`].
///
/// Validates RS256 access/ID tokens issued by Entra ID using OIDC discovery and
/// cached JWKS keys (with automatic key-rotation refresh on unseen `kid`).
pub struct EntraAuthProvider {
    config: EntraConfig,
    http: reqwest::Client,
    cache: Arc<RwLock<CachedJwks>>,
}

impl EntraAuthProvider {
    pub fn new(config: EntraConfig) -> Result<Self, AuthError> {
        if config.tenant_id.trim().is_empty() {
            return Err(AuthError::Configuration(
                "entra.tenant_id must not be empty".into(),
            ));
        }
        if config.client_id.trim().is_empty() {
            return Err(AuthError::Configuration(
                "entra.client_id must not be empty".into(),
            ));
        }

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| AuthError::Configuration(format!("failed to build HTTP client: {e}")))?;

        Ok(Self {
            cache: Arc::new(RwLock::new(CachedJwks {
                keys: HashMap::new(),
                fetched_at: Instant::now() - Duration::from_secs(86_400),
                jwks_uri: config.jwks_uri.clone(),
                static_only: false,
            })),
            config,
            http,
        })
    }

    /// Creates an `EntraAuthProvider` pinned to a static JWKS key set (useful for air-gapped deployments and tests).
    pub fn with_static_jwks(config: EntraConfig, jwks: JwkSet) -> Result<Self, AuthError> {
        let provider = Self::new(config)?;
        let keys = parse_jwks(&jwks)?;
        *provider.cache.blocking_write() = CachedJwks {
            keys,
            fetched_at: Instant::now(),
            jwks_uri: None,
            static_only: true,
        };
        Ok(provider)
    }

    /// Async variant of [`with_static_jwks`] safe to call inside a Tokio runtime.
    pub async fn with_static_jwks_async(
        config: EntraConfig,
        jwks: JwkSet,
    ) -> Result<Self, AuthError> {
        let provider = Self::new(config)?;
        let keys = parse_jwks(&jwks)?;
        let mut guard = provider.cache.write().await;
        guard.keys = keys;
        guard.fetched_at = Instant::now();
        guard.static_only = true;
        drop(guard);
        Ok(provider)
    }

    fn issuer_v2(&self) -> String {
        format!(
            "{}/{}/v2.0",
            self.config.authority_host.trim_end_matches('/'),
            self.config.tenant_id
        )
    }

    fn issuer_v1(&self) -> String {
        format!("https://sts.windows.net/{}/", self.config.tenant_id)
    }

    fn discovery_url(&self) -> String {
        format!("{}/.well-known/openid-configuration", self.issuer_v2())
    }

    async fn get_decoding_key(&self, kid: &str) -> Result<DecodingKey, AuthError> {
        let ttl = Duration::from_secs(self.config.jwks_cache_ttl_secs);
        {
            let guard = self.cache.read().await;
            let fresh = guard.static_only || guard.fetched_at.elapsed() < ttl;
            if fresh && let Some(key) = guard.keys.get(kid) {
                return Ok(key.clone());
            }
            if guard.static_only {
                return Err(AuthError::InvalidToken(format!(
                    "unknown signing key id '{kid}'"
                )));
            }
        }

        // Cache miss or expired: refresh JWKS from Entra ID
        self.refresh_jwks().await?;

        let guard = self.cache.read().await;
        guard
            .keys
            .get(kid)
            .cloned()
            .ok_or_else(|| AuthError::InvalidToken(format!("unknown signing key id '{kid}'")))
    }

    async fn refresh_jwks(&self) -> Result<(), AuthError> {
        let jwks_uri = {
            let guard = self.cache.read().await;
            guard.jwks_uri.clone()
        };

        let resolved_uri = match jwks_uri {
            Some(uri) => uri,
            None => {
                let disc_url = self.discovery_url();
                let doc: OidcDiscoveryDocument = self
                    .http
                    .get(&disc_url)
                    .send()
                    .await
                    .map_err(|e| {
                        AuthError::Upstream(format!(
                            "OIDC discovery failed: {}",
                            crate::format_error_chain(&e)
                        ))
                    })?
                    .error_for_status()
                    .map_err(|e| {
                        AuthError::Upstream(format!(
                            "OIDC discovery HTTP error: {}",
                            crate::format_error_chain(&e)
                        ))
                    })?
                    .json()
                    .await
                    .map_err(|e| {
                        AuthError::Upstream(format!(
                            "invalid OIDC discovery JSON: {}",
                            crate::format_error_chain(&e)
                        ))
                    })?;
                doc.jwks_uri
            }
        };

        let jwks: JwkSet = self
            .http
            .get(&resolved_uri)
            .send()
            .await
            .map_err(|e| {
                AuthError::Upstream(format!(
                    "JWKS fetch failed: {}",
                    crate::format_error_chain(&e)
                ))
            })?
            .error_for_status()
            .map_err(|e| {
                AuthError::Upstream(format!(
                    "JWKS HTTP error: {}",
                    crate::format_error_chain(&e)
                ))
            })?
            .json()
            .await
            .map_err(|e| {
                AuthError::Upstream(format!(
                    "invalid JWKS JSON: {}",
                    crate::format_error_chain(&e)
                ))
            })?;

        let keys = parse_jwks(&jwks)?;
        let mut guard = self.cache.write().await;
        guard.keys = keys;
        guard.fetched_at = Instant::now();
        guard.jwks_uri = Some(resolved_uri);
        Ok(())
    }

    fn resolve_authority(
        &self,
        subject_id: &str,
        email: Option<&str>,
        roles: &[String],
        groups: &[String],
    ) -> AuthorityLevel {
        let email_lower = email.map(|e| e.to_ascii_lowercase());

        let is_admin = roles.iter().any(|r| self.config.admin_roles.contains(r))
            || groups.iter().any(|g| self.config.admin_groups.contains(g))
            || self.config.admin_users.iter().any(|u| {
                u.eq_ignore_ascii_case(subject_id)
                    || email_lower
                        .as_deref()
                        .is_some_and(|e| u.eq_ignore_ascii_case(e))
            });

        if is_admin {
            return AuthorityLevel::Admin;
        }

        let is_authoritative = roles
            .iter()
            .any(|r| self.config.authoritative_roles.contains(r))
            || groups
                .iter()
                .any(|g| self.config.authoritative_groups.contains(g))
            || self.config.authoritative_users.iter().any(|u| {
                u.eq_ignore_ascii_case(subject_id)
                    || email_lower
                        .as_deref()
                        .is_some_and(|e| u.eq_ignore_ascii_case(e))
            });

        if is_authoritative {
            AuthorityLevel::Authoritative
        } else {
            AuthorityLevel::Contributor
        }
    }
}

fn parse_jwks(jwks: &JwkSet) -> Result<HashMap<String, DecodingKey>, AuthError> {
    let mut keys = HashMap::new();
    for jwk in &jwks.keys {
        if jwk.kty != "RSA" {
            continue;
        }
        if let (Some(kid), Some(n), Some(e)) = (&jwk.kid, &jwk.n, &jwk.e) {
            let key = DecodingKey::from_rsa_components(n, e)
                .map_err(|err| AuthError::Upstream(format!("invalid RSA JWK '{kid}': {err}")))?;
            keys.insert(kid.clone(), key);
        }
    }
    Ok(keys)
}

#[async_trait]
impl AuthProvider for EntraAuthProvider {
    fn name(&self) -> &'static str {
        "entra"
    }

    async fn authenticate(&self, bearer_token: &str) -> Result<Principal, AuthError> {
        let token = bearer_token.trim();
        if token.is_empty() {
            return Err(AuthError::MissingToken);
        }

        let header = decode_header(token)
            .map_err(|e| AuthError::InvalidToken(format!("malformed JWT header: {e}")))?;

        if header.alg != Algorithm::RS256 {
            return Err(AuthError::InvalidToken(format!(
                "unsupported JWT algorithm {:?}; Entra ID tokens must use RS256",
                header.alg
            )));
        }

        let kid = header
            .kid
            .ok_or_else(|| AuthError::InvalidToken("JWT header missing 'kid'".into()))?;

        let decoding_key = self.get_decoding_key(&kid).await?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.validate_exp = true;
        validation.validate_nbf = true;
        validation.leeway = 60;

        let mut audiences = vec![
            self.config.client_id.clone(),
            format!("api://{}", self.config.client_id),
        ];
        if let Some(ref explicit_aud) = self.config.audience
            && !audiences.contains(explicit_aud)
        {
            audiences.push(explicit_aud.clone());
        }
        validation.set_audience(&audiences);

        let allowed_issuers = [self.issuer_v2(), self.issuer_v1()];
        validation.set_issuer(&allowed_issuers);

        let token_data = decode::<EntraClaims>(token, &decoding_key, &validation).map_err(|e| {
            match e.kind() {
                jsonwebtoken::errors::ErrorKind::ExpiredSignature => AuthError::Expired,
                _ => AuthError::InvalidToken(e.to_string()),
            }
        })?;

        let claims = token_data.claims;

        // Verify tenant claim matches configured tenant when present.
        if let Some(ref tid) = claims.tid
            && !tid.eq_ignore_ascii_case(&self.config.tenant_id)
        {
            return Err(AuthError::InvalidToken(format!(
                "token tenant '{tid}' does not match configured tenant"
            )));
        }
        let _ = claims.iss; // already validated by jsonwebtoken

        let subject_id = claims.oid.unwrap_or(claims.sub);
        let email = claims
            .email
            .or(claims.preferred_username)
            .or(claims.upn);
        let display_name = claims
            .name
            .or_else(|| email.clone())
            .unwrap_or_else(|| subject_id.clone());

        let is_agent = claims
            .idtyp
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("app"));

        let authority = self.resolve_authority(
            &subject_id,
            email.as_deref(),
            &claims.roles,
            &claims.groups,
        );

        Ok(Principal {
            id: subject_id,
            display_name,
            email,
            tenant_id: claims.tid.or_else(|| Some(self.config.tenant_id.clone())),
            roles: claims.roles,
            groups: claims.groups,
            authority,
            is_agent,
        })
    }

    fn oauth_metadata(&self, resource_url: &str) -> OAuthProtectedResourceMetadata {
        let scopes = if self.config.scopes.is_empty() {
            vec![format!("api://{}/overseer.access", self.config.client_id)]
        } else {
            self.config.scopes.clone()
        };

        OAuthProtectedResourceMetadata {
            resource: resource_url.trim_end_matches('/').to_string(),
            authorization_servers: vec![self.issuer_v2()],
            scopes_supported: scopes,
            bearer_methods_supported: vec!["header".to_string()],
        }
    }

    fn oauth_upstream(&self) -> Option<OAuthUpstreamEndpoints> {
        let base = format!(
            "{}/{}/oauth2/v2.0",
            self.config.authority_host.trim_end_matches('/'),
            self.config.tenant_id
        );
        Some(OAuthUpstreamEndpoints {
            authorize_url: format!("{base}/authorize"),
            token_url: format!("{base}/token"),
        })
    }
}
