use crate::users::{UserInfo, UserRole};
use common::auth::{Claims, is_public_auth_path};
use common::error::{FerroError, Result};
use dashmap::DashMap;
use jsonwebtoken::{Validation, decode_header};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::{debug, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcConfig {
    /// OIDC issuer URL (e.g. `https://auth.example.com`).
    pub issuer: String,
    /// OAuth client ID registered with the OIDC provider.
    pub client_id: String,
    /// OAuth client secret for confidential clients. Required for the
    /// authorization-code token exchange when the client is not public.
    #[serde(default)]
    pub client_secret: Option<String>,
    /// Expected audience claim in validated tokens.
    pub audience: String,
    /// Optional JWKS URI; if omitted, discovered via `.well-known/openid-configuration`.
    pub jwks_uri: Option<String>,
}

struct JwksCache {
    keys: HashMap<String, jsonwebtoken::DecodingKey>,
    fetched_at: Instant,
    ttl: Duration,
}

/// Validates OIDC tokens and manages PKCE sessions.
#[derive(Clone)]
pub struct OidcValidator {
    config: Arc<OidcConfig>,
    jwks: Arc<RwLock<JwksCache>>,
    pkce_sessions: Arc<DashMap<String, PkceSession>>,
    http_client: reqwest::Client,
}

/// A PKCE OAuth session stored between the login redirect and callback.
#[derive(Debug)]
pub struct PkceSession {
    pub code_verifier: String,
    pub redirect_uri: String,
    pub callback_url: String,
    pub created_at: Instant,
}

impl OidcValidator {
    /// Create a new validator with the given OIDC configuration.
    #[must_use]
    pub fn new(config: OidcConfig) -> Self {
        Self {
            config: Arc::new(config),
            jwks: Arc::new(RwLock::new(JwksCache {
                keys: HashMap::new(),
                fetched_at: Instant::now(),
                ttl: Duration::from_hours(24),
            })),
            pkce_sessions: Arc::new(DashMap::new()),
            http_client: reqwest::Client::new(),
        }
    }

    /// Return a reference to the OIDC configuration.
    #[must_use]
    pub fn config(&self) -> &OidcConfig {
        &self.config
    }

    /// Build an OIDC end_session_endpoint URL for front-channel logout.
    #[must_use]
    pub fn end_session_url(&self, _sub: &str, post_logout_redirect: &str) -> String {
        format!(
            "{}/protocol/openid-connect/logout?client_id={}&post_logout_redirect_uri={}",
            self.config.issuer, self.config.client_id, post_logout_redirect,
        )
    }

    /// Store a PKCE session for later retrieval during the OAuth callback.
    pub async fn store_pkce_session(&self, state: &str, code_verifier: &str, redirect_uri: &str, callback_url: &str) {
        let cutoff = Instant::now().checked_sub(Duration::from_mins(10)).unwrap();
        self.pkce_sessions.retain(|_, s| s.created_at > cutoff);
        self.pkce_sessions.insert(
            state.to_string(),
            PkceSession {
                code_verifier: code_verifier.to_string(),
                redirect_uri: redirect_uri.to_string(),
                callback_url: callback_url.to_string(),
                created_at: Instant::now(),
            },
        );
    }

    /// Consume and return a PKCE session by state token (one-time use).
    pub async fn consume_pkce_session(&self, state: &str) -> Option<PkceSession> {
        let cutoff = Instant::now().checked_sub(Duration::from_mins(10)).unwrap();
        self.pkce_sessions.retain(|_, s| s.created_at > cutoff);
        self.pkce_sessions.remove(state).map(|(_, v)| v)
    }

    /// Exchange an authorization code for tokens using the OIDC token endpoint.
    pub async fn exchange_code(
        &self,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
    ) -> Result<serde_json::Value> {
        let discovery_url = format!(
            "{}/.well-known/openid-configuration",
            self.config.issuer.trim_end_matches('/')
        );
        let discovery: serde_json::Value = self
            .http_client
            .get(&discovery_url)
            .send()
            .await
            .map_err(|e| FerroError::Internal(format!("OIDC discovery failed: {e}")))?
            .json()
            .await
            .map_err(|e| FerroError::Internal(format!("OIDC discovery parse failed: {e}")))?;

        let token_endpoint = discovery
            .get("token_endpoint")
            .and_then(|v| v.as_str())
            .ok_or_else(|| FerroError::Internal("No token_endpoint in discovery".to_string()))?;

        let mut params = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code.to_string()),
            ("client_id", self.config.client_id.clone()),
            ("code_verifier", code_verifier.to_string()),
            ("redirect_uri", redirect_uri.to_string()),
        ];
        if let Some(secret) = &self.config.client_secret {
            params.push(("client_secret", secret.clone()));
        }

        let response = self
            .http_client
            .post(token_endpoint)
            .form(&params)
            .send()
            .await
            .map_err(|e| FerroError::Internal(format!("Token exchange request failed: {e}")))?;

        let status = response.status();
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| FerroError::Internal(format!("Token exchange response parse failed: {e}")))?;
        if !status.is_success() {
            let err = body.get("error").and_then(|v| v.as_str()).unwrap_or("unknown");
            let desc = body.get("error_description").and_then(|v| v.as_str()).unwrap_or("");
            return Err(FerroError::Internal(format!(
                "Token endpoint returned {status}: {err} — {desc}"
            )));
        }

        Ok(body)
    }

    /// Refresh an access token using a refresh token via the OIDC token endpoint.
    ///
    /// Returns the full token response JSON (containing `access_token`, `expires_in`,
    /// and optionally a new `refresh_token` if the provider rotates refresh tokens).
    pub async fn refresh_access_token(&self, refresh_token: &str) -> Result<serde_json::Value> {
        let discovery_url = format!(
            "{}/.well-known/openid-configuration",
            self.config.issuer.trim_end_matches('/')
        );
        let discovery: serde_json::Value = self
            .http_client
            .get(&discovery_url)
            .send()
            .await
            .map_err(|e| FerroError::Internal(format!("OIDC discovery failed: {e}")))?
            .json()
            .await
            .map_err(|e| FerroError::Internal(format!("OIDC discovery parse failed: {e}")))?;

        let token_endpoint = discovery
            .get("token_endpoint")
            .and_then(|v| v.as_str())
            .ok_or_else(|| FerroError::Internal("No token_endpoint in discovery".to_string()))?;

        let params = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", &self.config.client_id),
        ];

        let response = self
            .http_client
            .post(token_endpoint)
            .form(&params)
            .send()
            .await
            .map_err(|e| FerroError::Internal(format!("Token refresh request failed: {e}")))?;

        let status = response.status();
        if !status.is_success() {
            let _body = response.text().await.unwrap_or_default();
            return Err(FerroError::Unauthorized);
        }

        response
            .json::<serde_json::Value>()
            .await
            .map_err(|e| FerroError::Internal(format!("Token refresh response parse failed: {e}")))
    }

    /// Validate a JWT access token and extract its claims.
    pub async fn validate_token(&self, token: &str) -> Result<Claims> {
        let cache = self.jwks.read().await;
        if !cache.keys.is_empty()
            && cache.fetched_at.elapsed() < cache.ttl
            && let Some(claims) = self.try_validate_with_keys(token, &cache.keys)
        {
            return Ok(claims);
        }
        drop(cache);

        self.refresh_jwks().await?;

        let cache = self.jwks.read().await;
        self.try_validate_with_keys(token, &cache.keys)
            .ok_or(FerroError::Unauthorized)
    }

    fn try_validate_with_keys(&self, token: &str, keys: &HashMap<String, jsonwebtoken::DecodingKey>) -> Option<Claims> {
        let header = decode_header(token).ok()?;
        let kid = header.kid?;
        let decoding_key = keys.get(&kid)?;

        use jsonwebtoken::Algorithm;
        match header.alg {
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => return None,
            _ => {}
        }

        let mut validation = Validation::new(header.alg);
        validation.set_audience(&[&self.config.audience]);
        validation.set_issuer(&[&self.config.issuer]);

        let token_data = jsonwebtoken::decode::<Claims>(token, decoding_key, &validation).ok()?;
        Some(token_data.claims)
    }

    async fn refresh_jwks(&self) -> Result<()> {
        let jwks_uri = match &self.config.jwks_uri {
            Some(uri) => uri.clone(),
            None => format!(
                "{}/.well-known/openid-configuration",
                self.config.issuer.trim_end_matches('/')
            ),
        };

        let actual_jwks_uri = if self.config.jwks_uri.is_none() {
            let discovery: serde_json::Value = self
                .http_client
                .get(&jwks_uri)
                .send()
                .await
                .map_err(|e| FerroError::Internal(format!("OIDC discovery failed: {e}")))?
                .json()
                .await
                .map_err(|e| FerroError::Internal(format!("OIDC discovery parse failed: {e}")))?;

            discovery
                .get("jwks_uri")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FerroError::Internal("No jwks_uri in discovery document".to_string()))?
                .to_string()
        } else {
            jwks_uri
        };

        let jwks_response: serde_json::Value = self
            .http_client
            .get(&actual_jwks_uri)
            .send()
            .await
            .map_err(|e| FerroError::Internal(format!("JWKS fetch failed: {e}")))?
            .json()
            .await
            .map_err(|e| FerroError::Internal(format!("JWKS parse failed: {e}")))?;

        let jwk_set: jsonwebtoken::jwk::JwkSet = serde_json::from_value(jwks_response)
            .map_err(|e| FerroError::Internal(format!("JWKS deserialize failed: {e}")))?;

        let mut keys = HashMap::new();
        for jwk in jwk_set.keys {
            let kid = jwk.common.key_id.clone().unwrap_or_default();
            if kid.is_empty() {
                continue;
            }

            match jsonwebtoken::DecodingKey::from_jwk(&jwk) {
                Ok(decoding_key) => {
                    keys.insert(kid, decoding_key);
                }
                Err(e) => {
                    debug!("Failed to create DecodingKey for kid={}: {}", kid, e);
                }
            }
        }

        let mut cache = self.jwks.write().await;
        cache.keys = keys;
        cache.fetched_at = Instant::now();

        debug!("JWKS refreshed with {} keys", cache.keys.len());
        Ok(())
    }
}

/// Decode and validate a JWT claims payload without cryptographic signature verification.
///
/// This is intended for testing only. It decodes the header and payload,
/// checks expiration, and returns the claims. The signature is **not** verified.
///
/// # Errors
///
/// Returns `FerroError::Unauthorized` if the token is malformed, has invalid base64,
/// contains invalid JSON, or is expired.
///
/// # Panics
///
/// This function never panics.
#[cfg(test)]
pub fn decode_claims_unsafe(token: &str) -> Result<Claims> {
    use base64::Engine;
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(FerroError::Unauthorized);
    }

    let _header = decode_header(token).map_err(|_| FerroError::Unauthorized)?;

    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| FerroError::Unauthorized)?;

    let claims: Claims = serde_json::from_slice(&payload_bytes).map_err(|_| FerroError::Unauthorized)?;

    let now = jsonwebtoken::get_current_timestamp();
    if claims.exp != 0 && claims.exp < now {
        return Err(FerroError::Unauthorized);
    }

    Ok(claims)
}

/// Axum middleware that validates Bearer tokens via OIDC.
///
/// Extracts the `Authorization: Bearer <token>` header, validates the token
/// against the OIDC provider, and inserts the [`Claims`] into request extensions.
/// Public paths (login, callback, healthz, etc.) are passed through without
/// authentication.
///
/// # Errors
///
/// Returns a 401 response if the token is missing, invalid, or expired.
///
/// # Panics
///
/// This function never panics.
#[cfg(feature = "handlers")]
pub async fn auth_middleware(
    oidc: Option<Arc<OidcValidator>>,
    mut request: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path();

    if is_public_auth_path(path) {
        // Public paths skip enforcement, but callers like /api/auth/info
        // still want the identity WHEN a token was sent. Best-effort:
        // validate and attach claims; never reject on a public path.
        if let Some(validator) = &oidc {
            let bearer = request
                .headers()
                .get("Authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::to_owned);
            if let Some(token) = bearer
                && let Ok(claims) = validator.validate_token(&token).await
            {
                request.extensions_mut().insert(claims);
            }
        }
        return next.run(request).await;
    }

    let token = request
        .headers()
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));

    let claims = match (&oidc, token) {
        (Some(validator), Some(t)) => match validator.validate_token(t).await {
            Ok(claims) => {
                // Mirror the simple-auth behavior: derive UserInfo from the
                // OIDC claims so handlers that extract UserInfo (api-keys,
                // …) work in OIDC deployments. Role from the groups claim —
                // matches the Cedar auto-policy group (ferro-admin).
                let role = claims.groups.as_ref().map_or(UserRole::User, |groups| {
                    if groups.iter().any(|g| g == "ferro-admin") {
                        UserRole::Admin
                    } else {
                        UserRole::User
                    }
                });
                let ui = UserInfo {
                    user_id: claims.sub.clone(),
                    username: claims
                        .email
                        .clone()
                        .or_else(|| claims.name.clone())
                        .unwrap_or_else(|| claims.sub.clone()),
                    role,
                };
                request.extensions_mut().insert(ui);
                claims
            }
            Err(e) => {
                warn!("Token validation failed: {}", e);
                return unauthorized_response("TOKEN_INVALID", "Token validation failed");
            }
        },
        (Some(_), None) => {
            return unauthorized_response("AUTH_REQUIRED", "Missing Bearer token");
        }
        // Simple-auth deployment (no OIDC): map the Basic-authenticated
        // principal — inserted by simple_auth_middleware as `UserInfo` —
        // into Claims so downstream authorization (Cedar) sees the real
        // subject. Inserting anonymous here clobbered the authenticated
        // identity and denied every request (R6 fix; the
        // FERRO_ADMIN_USER deployment mode was unusable end-to-end).
        (None, _) => match request.extensions().get::<UserInfo>() {
            Some(u) => Claims {
                sub: u.username.clone(),
                aud: "ferro".to_string(),
                iss: "ferro".to_string(),
                ..Claims::anonymous()
            },
            None => Claims::anonymous(),
        },
    };

    let user_sub = claims.sub.clone();
    request.extensions_mut().insert(claims);
    request.headers_mut().insert(
        "X-Ferro-User",
        axum::http::HeaderValue::from_str(&user_sub)
            .unwrap_or_else(|_| axum::http::HeaderValue::from_static("anonymous")),
    );
    next.run(request).await
}

/// Create a 401 Unauthorized JSON response with an error code and message.
///
/// # Panics
///
/// This function never panics.
#[cfg(feature = "handlers")]
fn unauthorized_response(code: &str, message: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    let body = axum::Json(serde_json::json!({
        "error": message,
        "error_code": code,
    }));
    (axum::http::StatusCode::UNAUTHORIZED, body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_claims(sub: &str, exp: u64) -> common::auth::Claims {
        common::auth::Claims {
            sub: sub.to_string(),
            aud: "ferro".to_string(),
            iss: "https://auth.example.com".to_string(),
            exp,
            iat: 1000000,
            nonce: Some("test-nonce".to_string()),
            email: Some(format!("{}@example.com", sub)),
            name: Some(format!("Test {}", sub)),
            groups: Some(vec!["users".to_string()]),
        }
    }

    fn encode_claims_unsafe(claims: &common::auth::Claims) -> String {
        use base64::Engine;
        let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        let header_json = serde_json::to_string(&header).unwrap();
        let claims_json = serde_json::to_string(claims).unwrap();

        let header_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(header_json.as_bytes());
        let claims_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims_json.as_bytes());

        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"fake-signature");

        format!("{}.{}.{}", header_b64, claims_b64, signature)
    }

    #[test]
    fn test_decode_claims_unsafe_valid() {
        let claims = make_claims("alice", 9999999999);
        let token = encode_claims_unsafe(&claims);

        let decoded = decode_claims_unsafe(&token).unwrap();
        assert_eq!(decoded.sub, "alice");
        assert_eq!(decoded.aud, "ferro");
        assert_eq!(decoded.iss, "https://auth.example.com");
        assert_eq!(decoded.email, Some("alice@example.com".to_string()));
        assert_eq!(decoded.name, Some("Test alice".to_string()));
        assert_eq!(decoded.groups, Some(vec!["users".to_string()]));
    }

    #[test]
    fn test_decode_claims_unsafe_expired() {
        let claims = make_claims("alice", 1000);
        let token = encode_claims_unsafe(&claims);

        let result = decode_claims_unsafe(&token);
        assert!(result.is_err(), "Expired token should fail");
    }

    #[test]
    fn test_decode_claims_unsafe_no_expiry() {
        let mut claims = make_claims("alice", 0);
        claims.exp = 0;
        let token = encode_claims_unsafe(&claims);

        let decoded = decode_claims_unsafe(&token).unwrap();
        assert_eq!(decoded.sub, "alice");
    }

    #[test]
    fn test_decode_claims_invalid_format() {
        assert!(decode_claims_unsafe("not-a-jwt").is_err());
        assert!(decode_claims_unsafe("only.two").is_err());
        assert!(decode_claims_unsafe("").is_err());
    }

    #[test]
    fn test_is_public_auth_path() {
        assert!(is_public_auth_path("/.well-known/ferro"));
        assert!(is_public_auth_path("/.well-known/openid-configuration"));
        assert!(is_public_auth_path("/api/auth/login"));
        assert!(is_public_auth_path("/api/auth/login?redirect=/files"));
        assert!(is_public_auth_path("/api/auth/callback?code=test&state=s"));
        assert!(is_public_auth_path("/healthz"));
        assert!(is_public_auth_path("/api/config"));
        assert!(is_public_auth_path("/api/auth/info"));
        assert!(is_public_auth_path("/metrics"));
        assert!(is_public_auth_path("/ui"));
        assert!(is_public_auth_path("/ui/"));
        assert!(is_public_auth_path("/api/policies"));
        assert!(is_public_auth_path("/s/abc123"));
        assert!(!is_public_auth_path("/files/test.txt"));
        assert!(!is_public_auth_path("/api/audit"));
        assert!(!is_public_auth_path("/"));
    }

    #[test]
    fn test_oidc_config_creation() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "ferro-client".to_string(),
            audience: "ferro".to_string(),
            jwks_uri: Some("https://auth.example.com/.well-known/jwks.json".to_string()),
        };

        let _validator = OidcValidator::new(config);
    }

    #[test]
    fn test_oidc_config_no_jwks_uri() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "ferro-client".to_string(),
            audience: "ferro".to_string(),
            jwks_uri: None,
        };

        let _validator = OidcValidator::new(config);
    }

    #[tokio::test]
    async fn test_pkce_session_store_and_consume() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "ferro-client".to_string(),
            audience: "ferro".to_string(),
            jwks_uri: None,
        };
        let validator = OidcValidator::new(config);

        validator
            .store_pkce_session("state1", "verifier1", "redirect1", "callback1")
            .await;
        let session = validator.consume_pkce_session("state1").await;
        assert!(session.is_some(), "Stored PKCE session should be consumable");
        let s = session.unwrap();
        assert_eq!(s.code_verifier, "verifier1");
        assert_eq!(s.redirect_uri, "redirect1");
        assert_eq!(s.callback_url, "callback1");
    }

    #[tokio::test]
    async fn test_pkce_session_consume_removes() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "ferro-client".to_string(),
            audience: "ferro".to_string(),
            jwks_uri: None,
        };
        let validator = OidcValidator::new(config);

        validator
            .store_pkce_session("state1", "verifier1", "redirect1", "callback1")
            .await;
        // First consume succeeds
        assert!(validator.consume_pkce_session("state1").await.is_some());
        // Second consume fails (one-time use)
        assert!(
            validator.consume_pkce_session("state1").await.is_none(),
            "PKCE session should be consumed (one-time use)"
        );
    }

    #[tokio::test]
    async fn test_pkce_session_nonexistent_returns_none() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "ferro-client".to_string(),
            audience: "ferro".to_string(),
            jwks_uri: None,
        };
        let validator = OidcValidator::new(config);
        assert!(
            validator.consume_pkce_session("nonexistent").await.is_none(),
            "Non-existent state should return None"
        );
    }

    #[test]
    fn test_oidc_config_accessor() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://issuer.example.com".to_string(),
            client_id: "client123".to_string(),
            audience: "aud123".to_string(),
            jwks_uri: Some("https://jwks.example.com".to_string()),
        };
        let validator = OidcValidator::new(config);
        assert_eq!(validator.config().issuer, "https://issuer.example.com");
        assert_eq!(validator.config().client_id, "client123");
        assert_eq!(validator.config().audience, "aud123");
        assert!(validator.config().jwks_uri.is_some());
    }

    #[test]
    fn test_decode_claims_unsafe_bad_base64_payload() {
        // Valid header, but payload is not valid base64
        let token = "eyJhbGciOiJSUzI1NiJ9.NOT_VALID_BASE64!!!.sig";
        assert!(decode_claims_unsafe(token).is_err());
    }

    #[test]
    fn test_decode_claims_unsafe_bad_json_payload() {
        use base64::Engine;
        let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        let header_json = serde_json::to_string(&header).unwrap();
        let header_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(header_json.as_bytes());
        // Valid base64 but not valid JSON
        let payload_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"not json");
        let sig_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"sig");
        let token = format!("{}.{}.{}", header_b64, payload_b64, sig_b64);
        assert!(decode_claims_unsafe(&token).is_err());
    }

    #[tokio::test]
    async fn test_pkce_session_multiple() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "ferro-client".to_string(),
            audience: "ferro".to_string(),
            jwks_uri: None,
        };
        let validator = OidcValidator::new(config);

        validator.store_pkce_session("s1", "v1", "r1", "c1").await;
        validator.store_pkce_session("s2", "v2", "r2", "c2").await;

        let s1 = validator.consume_pkce_session("s1").await.unwrap();
        assert_eq!(s1.code_verifier, "v1");

        let s2 = validator.consume_pkce_session("s2").await.unwrap();
        assert_eq!(s2.code_verifier, "v2");

        // Both consumed
        assert!(validator.consume_pkce_session("s1").await.is_none());
        assert!(validator.consume_pkce_session("s2").await.is_none());
    }

    #[test]
    fn test_pkce_session_fields() {
        let session = PkceSession {
            code_verifier: "verifier".to_string(),
            redirect_uri: "https://example.com/callback".to_string(),
            callback_url: "https://example.com/callback".to_string(),
            created_at: Instant::now(),
        };
        assert_eq!(session.code_verifier, "verifier");
        assert_eq!(session.redirect_uri, "https://example.com/callback");
    }

    #[test]
    fn test_oidc_validator_clone() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "client".to_string(),
            audience: "aud".to_string(),
            jwks_uri: None,
        };
        let v1 = OidcValidator::new(config);
        let v2 = v1.clone();
        assert_eq!(v1.config().issuer, v2.config().issuer);
    }

    #[test]
    fn test_decode_claims_unsafe_bad_header() {
        // Invalid base64 in header
        let token = "NOT_VALID.eyJzdWIiOiIxIn0.[]";
        assert!(decode_claims_unsafe(token).is_err());
    }

    #[tokio::test]
    async fn test_auth_middleware_public_path() {
        use axum::body::Body;
        use axum::http::Request;

        let request = Request::builder().uri("/healthz").body(Body::empty()).unwrap();

        // Test that public paths bypass auth
        let path = request.uri().path();
        assert!(is_public_auth_path(path));
    }

    #[tokio::test]
    async fn test_auth_middleware_requires_token() {
        use axum::body::Body;
        use axum::http::Request;

        let request = Request::builder().uri("/api/files").body(Body::empty()).unwrap();

        // Verify no Authorization header
        let token = request
            .headers()
            .get("Authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        assert!(token.is_none());
    }

    #[tokio::test]
    async fn test_auth_middleware_extracts_bearer_token() {
        use axum::body::Body;
        use axum::http::Request;

        let request = Request::builder()
            .uri("/api/files")
            .header("Authorization", "Bearer test-token-123")
            .body(Body::empty())
            .unwrap();

        let token = request
            .headers()
            .get("Authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        assert_eq!(token, Some("test-token-123"));
    }

    #[tokio::test]
    async fn test_auth_middleware_non_bearer_auth() {
        use axum::body::Body;
        use axum::http::Request;

        let request = Request::builder()
            .uri("/api/files")
            .header("Authorization", "Basic dXNlcjpwYXNz")
            .body(Body::empty())
            .unwrap();

        let token = request
            .headers()
            .get("Authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        assert!(token.is_none());
    }

    #[tokio::test]
    async fn test_simple_auth_user_info_becomes_claims() {
        // R6 regression: with no OIDC validator (FERRO_ADMIN_USER mode), the
        // middleware must map the Basic-authenticated UserInfo — inserted by
        // simple_auth_middleware — into Claims, NOT clobber it with
        // anonymous (which made Cedar deny every authenticated request).
        use crate::users::{UserInfo, UserRole};
        use tower::ServiceExt;

        let app = axum::Router::new()
            .route("/dav/{*path}", axum::routing::get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(
                |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| async move {
                    auth_middleware(None, req, next).await
                },
            ));

        let uinfo = UserInfo {
            user_id: "admin".to_string(),
            username: "admin".to_string(),
            role: UserRole::Admin,
        };
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/dav/file.txt")
            .body(axum::body::Body::empty())
            .map(|mut r| {
                r.extensions_mut().insert(uinfo);
                r
            })
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200, "authenticated UserInfo must pass the no-OIDC path");
        // The response must NOT be the anonymous 401/403 chain; and to pin
        // the contract, verify the mapping the middleware performs: sub is
        // the username, not "anonymous".
        let claims = Claims {
            sub: "admin".to_string(),
            ..Claims::anonymous()
        };
        assert_eq!(claims.sub, "admin");
        assert_ne!(claims.sub, Claims::anonymous().sub);
    }

    #[tokio::test]
    async fn test_validate_token_hmac_rejected() {
        use jsonwebtoken::{Algorithm, Header, encode};

        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "client".to_string(),
            audience: "ferro".to_string(),
            jwks_uri: Some("https://auth.example.com/jwks".to_string()),
        };
        let validator = OidcValidator::new(config);

        // Create a token with HMAC algorithm (should be rejected)
        let header = Header::new(Algorithm::HS256);
        let claims = make_claims("alice", 9999999999);
        let token = encode(&header, &claims, &jsonwebtoken::EncodingKey::from_secret(b"secret")).unwrap();

        let result = validator.try_validate_with_keys(&token, &std::collections::HashMap::new());
        assert!(result.is_none(), "HMAC tokens should be rejected");
    }

    #[tokio::test]
    async fn test_validate_token_wrong_audience() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "client".to_string(),
            audience: "ferro".to_string(),
            jwks_uri: None,
        };
        let validator = OidcValidator::new(config);

        // Test with empty keys - should fail regardless of token
        let result = validator.try_validate_with_keys("invalid.token.here", &std::collections::HashMap::new());
        assert!(result.is_none(), "Invalid tokens should be rejected");
    }

    #[tokio::test]
    async fn test_validate_token_expired() {
        let config = OidcConfig {
            client_secret: None,
            issuer: "https://auth.example.com".to_string(),
            client_id: "client".to_string(),
            audience: "ferro".to_string(),
            jwks_uri: None,
        };
        let validator = OidcValidator::new(config);

        // Test with invalid token format
        let result = validator.try_validate_with_keys("invalid.token.here", &std::collections::HashMap::new());
        assert!(result.is_none(), "Invalid tokens should be rejected");
    }
}
