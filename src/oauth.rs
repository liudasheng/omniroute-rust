//! Managed OAuth credentials and serialized refresh for subscription providers.
//! Protocols ported from OmniRoute's tokenRefresh/providers/codex.ts and
//! src/lib/oauth/providers/antigravity.ts. Never open the npm data directory.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use crate::errors::ApiError;
use crate::state::AppState;
use std::sync::Arc;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "accessToken")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "refreshToken")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "idToken")]
    pub id_token: Option<String>,
    /// Unix epoch milliseconds (not a relative duration).
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "expiresAt")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "projectId")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "providerSpecificData")]
    pub provider_specific_data: Option<Value>,
}

// Debug must never disclose bearer tokens, refresh tokens or arbitrary metadata.
impl std::fmt::Debug for OAuthCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthCredentials")
            .field("has_access_token", &self.access_token.is_some())
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("expires_at", &self.expires_at).finish_non_exhaustive()
    }
}

impl OAuthCredentials {
    pub fn redact(&mut self) {
        self.access_token = self.access_token.as_ref().map(|_| "[redacted]".into());
        self.refresh_token = self.refresh_token.as_ref().map(|_| "[redacted]".into());
        self.id_token = self.id_token.as_ref().map(|_| "[redacted]".into());
        self.provider_specific_data = None;
    }

    pub fn metadata_str(&self, key: &str) -> Option<&str> {
        self.provider_specific_data.as_ref()?.get(key)?.as_str().filter(|s| !s.trim().is_empty())
    }
}

pub fn is_subscription_provider(provider: &str) -> bool {
    matches!(provider, "codex" | "antigravity")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_millis() as u64
}

/// A lock belongs to an account, not a provider: Codex refresh tokens are
/// single-use. Re-read the persisted token *after* acquiring the lock.
#[derive(Default)]
pub struct OAuthClientConfig {
    pub codex_client_id: Option<String>,
    pub antigravity_client_id: Option<String>,
    pub antigravity_client_secret: Option<String>,
}

impl OAuthClientConfig {
    pub fn from_env() -> Self {
        fn value(name: &str) -> Option<String> {
            std::env::var(name).ok().filter(|s| !s.trim().is_empty())
        }
        Self {
            codex_client_id: value("CODEX_OAUTH_CLIENT_ID"),
            antigravity_client_id: value("ANTIGRAVITY_OAUTH_CLIENT_ID"),
            antigravity_client_secret: value("ANTIGRAVITY_OAUTH_CLIENT_SECRET"),
        }
    }

    pub fn validate_provider(&self, provider: &str) -> Result<(), ApiError> {
        let required = match provider {
            "codex" => vec![("CODEX_OAUTH_CLIENT_ID", &self.codex_client_id)],
            "antigravity" => vec![
                ("ANTIGRAVITY_OAUTH_CLIENT_ID", &self.antigravity_client_id),
                ("ANTIGRAVITY_OAUTH_CLIENT_SECRET", &self.antigravity_client_secret),
            ],
            _ => return Ok(()),
        };
        let missing: Vec<&str> = required.into_iter()
            .filter(|(_, value)| value.as_ref().is_none_or(|v| v.trim().is_empty()))
            .map(|(name, _)| name).collect();
        if missing.is_empty() { return Ok(()); }
        Err(ApiError::new(422, format!(
            "Missing OAuth environment variables for {provider}: {}. Register your own authorized OAuth client; see docs/subscription-providers.md#oauth-client-registration. No built-in client credentials are supplied.",
            missing.join(", ")
        )))
    }
}

#[derive(Default)]
pub struct OAuthRuntime {
    locks: dashmap::DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    clients: OAuthClientConfig,
}

impl OAuthRuntime {
    /// Explicit injection keeps tests independent of process-wide environment.
    pub fn with_clients(clients: OAuthClientConfig) -> Self {
        Self { clients, ..Self::default() }
    }

    pub fn validate_provider(&self, provider: &str) -> Result<(), ApiError> {
        self.clients.validate_provider(provider)
    }

    pub async fn credentials(
        &self, state: &Arc<AppState>, id: &str, rejected_token: Option<&str>,
    ) -> Result<OAuthCredentials, ApiError> {
        let lock = self.locks.entry(id.to_string()).or_default().clone();
        let _guard = lock.lock().await;
        let conn = state.provider_connections.get(id)
            .ok_or_else(|| ApiError::new(401, "OAuth connection no longer exists"))?;
        self.validate_provider(&conn.provider)?;
        let mut oauth = conn.oauth.clone();
        let token = oauth.access_token.as_deref().filter(|s| !s.is_empty());
        let rejected = rejected_token.is_some() && rejected_token == token;
        let expired = oauth.expires_at.is_some_and(|expiry| expiry <= now_ms().saturating_add(60_000));
        if token.is_some() && !expired && !rejected { return Ok(oauth); }
        let refresh = oauth.refresh_token.as_deref().filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::new(401, "OAuth token expired; reconnect this account"))?;
        let mut form = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh.to_string()),
        ];
        let endpoint = match conn.provider.as_str() {
            "codex" => {
                form.push(("client_id", self.clients.codex_client_id.clone().unwrap_or_default()));
                "https://auth.openai.com/oauth/token"
            }
            "antigravity" => {
                let client_id = self.clients.antigravity_client_id.clone().unwrap_or_default();
                let client_secret = self.clients.antigravity_client_secret.clone().unwrap_or_default();
                form.push(("client_id", client_id));
                form.push(("client_secret", client_secret));
                "https://oauth2.googleapis.com/token"
            }
            _ => return Err(ApiError::new(400, "Provider does not support OAuth refresh")),
        };
        // Only explicitly configured account metadata can replace a token URL;
        // request bodies cannot redirect refresh credentials.
        let endpoint = oauth.metadata_str("tokenUrl").unwrap_or(endpoint);
        let response = state.upstream.oauth_client(conn.proxy_url.as_deref())?
            .post(endpoint).header("accept", "application/json").form(&form).send().await
            .map_err(|_| ApiError::new(502, "OAuth token endpoint unavailable"))?;
        let status = response.status();
        if !status.is_success() {
            // Do not surface the server body: it may echo refresh credentials.
            return Err(ApiError::new(if status.as_u16() == 429 { 429 } else if status.is_server_error() { 502 } else { 401 },
                "OAuth refresh rejected; reconnect the account if the problem persists"));
        }
        let tokens: Value = response.json().await
            .map_err(|_| ApiError::new(502, "Invalid OAuth token response"))?;
        oauth.access_token = Some(tokens.get("access_token").and_then(Value::as_str)
            .filter(|s| !s.is_empty()).ok_or_else(|| ApiError::new(502, "OAuth response missing access token"))?.to_string());
        if let Some(refresh) = tokens.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            oauth.refresh_token = Some(refresh.to_string());
        }
        if let Some(id_token) = tokens.get("id_token").and_then(Value::as_str) { oauth.id_token = Some(id_token.to_string()); }
        oauth.expires_at = Some(now_ms().saturating_add(tokens.get("expires_in").and_then(Value::as_u64).unwrap_or(3600).saturating_mul(1000)));
        if !state.provider_connections.update_oauth(id, oauth.clone()) {
            return Err(ApiError::new(500, "Cannot persist rotated OAuth credentials"));
        }
        Ok(oauth)
    }
}
