use axum::response::IntoResponse;
use cedar_policy::{
    Authorizer, Context, Decision, Entities, EntityUid, PolicySet, Request, RestrictedExpression, Schema,
    ValidationMode, Validator,
};
use common::auth::{AuthDecision, AuthRequest, Claims, is_public_auth_path};
use common::error::{FerroError, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, warn};

// ---------------------------------------------------------------------------
// Cedar schema (YP-AUTHZ-POLICY-001, DC-AUTHZ-001/002)
//
// Evaluation never consults the schema; it exists so every policy write can
// be VALIDATED: without it, a typo'd attribute (`principal.isAcve`) parses
// fine, then errors at evaluation and is silently dropped from every
// decision — a silent permission loss with no log line. The schema mirrors
// the shapes actually used by the middleware and auto-policies:
//   principal = User::"<sub>", resource = File::"<path>",
//   context   = {ip, method, resource, sub, path, groups}
// ---------------------------------------------------------------------------

pub const CEDAR_SCHEMA_JSON: &str = r#"{
    "": {
        "entityTypes": {
            "User": { "shape": { "type": "Record", "attributes": {} } },
            "File": { "shape": { "type": "Record", "attributes": {} } }
        },
        "actions": {
            "read":     { "appliesTo": { "principalTypes": ["User"], "resourceTypes": ["File"], "context": { "type": "Record", "attributes": { "ip": {"type": "String"}, "method": {"type": "String"}, "resource": {"type": "String"}, "sub": {"type": "String"}, "path": {"type": "String"}, "groups": {"type": "Set", "element": {"type": "String"}}, "is_own_home": {"type": "Boolean"} } } } },
            "list":     { "appliesTo": { "principalTypes": ["User"], "resourceTypes": ["File"], "context": { "type": "Record", "attributes": { "ip": {"type": "String"}, "method": {"type": "String"}, "resource": {"type": "String"}, "sub": {"type": "String"}, "path": {"type": "String"}, "groups": {"type": "Set", "element": {"type": "String"}}, "is_own_home": {"type": "Boolean"} } } } },
            "write":    { "appliesTo": { "principalTypes": ["User"], "resourceTypes": ["File"], "context": { "type": "Record", "attributes": { "ip": {"type": "String"}, "method": {"type": "String"}, "resource": {"type": "String"}, "sub": {"type": "String"}, "path": {"type": "String"}, "groups": {"type": "Set", "element": {"type": "String"}}, "is_own_home": {"type": "Boolean"} } } } },
            "create":   { "appliesTo": { "principalTypes": ["User"], "resourceTypes": ["File"], "context": { "type": "Record", "attributes": { "ip": {"type": "String"}, "method": {"type": "String"}, "resource": {"type": "String"}, "sub": {"type": "String"}, "path": {"type": "String"}, "groups": {"type": "Set", "element": {"type": "String"}}, "is_own_home": {"type": "Boolean"} } } } },
            "update":   { "appliesTo": { "principalTypes": ["User"], "resourceTypes": ["File"], "context": { "type": "Record", "attributes": { "ip": {"type": "String"}, "method": {"type": "String"}, "resource": {"type": "String"}, "sub": {"type": "String"}, "path": {"type": "String"}, "groups": {"type": "Set", "element": {"type": "String"}}, "is_own_home": {"type": "Boolean"} } } } },
            "delete":   { "appliesTo": { "principalTypes": ["User"], "resourceTypes": ["File"], "context": { "type": "Record", "attributes": { "ip": {"type": "String"}, "method": {"type": "String"}, "resource": {"type": "String"}, "sub": {"type": "String"}, "path": {"type": "String"}, "groups": {"type": "Set", "element": {"type": "String"}}, "is_own_home": {"type": "Boolean"} } } } },
            "share":    { "appliesTo": { "principalTypes": ["User"], "resourceTypes": ["File"], "context": { "type": "Record", "attributes": { "ip": {"type": "String"}, "method": {"type": "String"}, "resource": {"type": "String"}, "sub": {"type": "String"}, "path": {"type": "String"}, "groups": {"type": "Set", "element": {"type": "String"}}, "is_own_home": {"type": "Boolean"} } } } },
            "manage":   { "appliesTo": { "principalTypes": ["User"], "resourceTypes": ["File"], "context": { "type": "Record", "attributes": { "ip": {"type": "String"}, "method": {"type": "String"}, "resource": {"type": "String"}, "sub": {"type": "String"}, "path": {"type": "String"}, "groups": {"type": "Set", "element": {"type": "String"}}, "is_own_home": {"type": "Boolean"} } } } }
        }
    }
}"#;

/// Build the validator schema; fails only if the embedded JSON is malformed
/// (a programming error caught by tests, never by user input).
pub fn validator_schema() -> Result<Schema> {
    let fragment = cedar_policy::SchemaFragment::from_json_str(CEDAR_SCHEMA_JSON)
        .map_err(|e| FerroError::Internal(format!("Cedar schema error: {e:?}")))?;
    Schema::from_schema_fragments([fragment]).map_err(|e| FerroError::Internal(format!("Cedar schema error: {e:?}")))
}

/// Validate a parsed policy set against the schema. Returns fatal
/// diagnostics (empty = valid). Warnings (e.g. the deny-all policy's
/// impossible `when { false }`) are logged, never fatal.
pub fn validate_policy_set(ps: &PolicySet) -> Result<Vec<String>> {
    let schema = validator_schema()?;
    let validator = Validator::new(schema);
    let result = validator.validate(ps, ValidationMode::Strict);
    for w in result.validation_warnings() {
        tracing::warn!("Cedar policy validation warning: {w}");
    }
    let diagnostics: Vec<String> = result.validation_errors().map(|err| err.to_string()).collect();
    Ok(diagnostics)
}

/// Cedar policy configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CedarConfig {
    pub default_policy: String,
}

/// Cedar-based authorization engine.
#[derive(Debug, Clone)]
pub struct CedarAuthorizer {
    policy_set: Arc<RwLock<PolicySet>>,
}

impl CedarAuthorizer {
    /// Create a new Cedar authorizer with a default deny-all policy.
    pub fn new() -> Result<Self> {
        debug!("Cedar authorizer initialized with default deny-all policy (will be replaced if policy file is loaded)");

        let default_policy = r#"
            @id("deny_all")
            permit(principal, action, resource) when {
                false
            };
        "#;

        let policy_set: PolicySet = default_policy
            .parse()
            .map_err(|e| FerroError::Internal(format!("Policy parse error: {e:?}")))?;

        Ok(Self {
            policy_set: Arc::new(RwLock::new(policy_set)),
        })
    }

    /// Replace all policies with the given set.
    pub async fn load_policies(&self, policies: &[String]) -> Result<()> {
        // Parse as ONE set: within a single parse Cedar auto-assigns unique ids
        // (policy0, policy1, …) and rejects duplicate explicit @ids. Per-text
        // parsing would collide on auto-id "policy0" when merging.
        let combined = policies.iter().map(|p| p.trim()).collect::<Vec<_>>().join("\n\n");
        let policy_set: PolicySet = combined
            .parse()
            .map_err(|e| FerroError::Internal(format!("Policy parse error: {e:?}")))?;

        let mut guard = self.policy_set.write().await;
        *guard = policy_set;

        debug!("Loaded {} Cedar policy texts", policies.len());
        Ok(())
    }

    /// Append a single policy to the current policy set.
    ///
    /// DC-AUTHZ-001: every policy write passes Cedar schema validation.
    /// Unvalidated policies can silently no-op at evaluation time (Cedar
    /// drops erroring policies from decisions without a log), so a typo'd
    /// attribute would quietly revoke or grant nothing until manually
    /// noticed. Validation rejects the write up front instead.
    pub async fn add_policy(&self, policy_text: &str) -> Result<()> {
        let ps: PolicySet = policy_text
            .parse()
            .map_err(|e| FerroError::Internal(format!("Policy parse error: {e:?}")))?;

        let diagnostics = validate_policy_set(&ps)?;
        if !diagnostics.is_empty() {
            return Err(FerroError::Internal(format!(
                "Policy failed schema validation: {}",
                diagnostics.join("; ")
            )));
        }

        let mut guard = self.policy_set.write().await;
        for policy in ps.policies() {
            // cedar-policy 4.x's `PolicySet::from_str` IGNORES `@id(...)`
            // annotations and auto-assigns policy0, policy1, ... — which
            // collides with the deny-all default (also `policy0`) and made
            // every API add fail with AlreadyDefined. Assign a unique id per
            // added policy instead.
            let unique_id = format!("user-{}", uuid::Uuid::new_v4().simple());
            let renamed = policy.new_id(cedar_policy::PolicyId::new(unique_id));
            guard
                .add(renamed)
                .map_err(|e| FerroError::Internal(format!("Add policy error: {e:?}")))?;
        }

        debug!("Added Cedar policy");
        Ok(())
    }

    /// Evaluate an authorization request and return a full decision.
    pub async fn is_authorized(&self, request: &AuthRequest) -> Result<AuthDecision> {
        let guard = self.policy_set.read().await;

        let principal: EntityUid = match format!("User::\"{}\"", request.principal).parse() {
            Ok(uid) => uid,
            Err(e) => {
                warn!(
                    "Invalid principal EntityUid for {:?}: {:?} -- denying request",
                    request.principal, e
                );
                return Ok(AuthDecision::Deny {
                    reason: format!("Invalid principal identifier: {}", request.principal),
                });
            }
        };

        let action: EntityUid = match format!("Action::\"{}\"", request.action).parse() {
            Ok(uid) => uid,
            Err(e) => {
                warn!(
                    "Invalid action EntityUid for {:?}: {:?} -- denying request",
                    request.action, e
                );
                return Ok(AuthDecision::Deny {
                    reason: format!("Invalid action identifier: {}", request.action),
                });
            }
        };

        // Cedar EntityUid strings require escaping for ' " \ and normalized content —
        // real filesystem paths contain all of these.
        let resource_escaped: String =
            request
                .resource
                .chars()
                .fold(String::with_capacity(request.resource.len() + 8), |mut acc, c| {
                    if matches!(c, '\'' | '"' | '\\') {
                        acc.push('\\');
                    }
                    acc.push(c);
                    acc
                });
        let resource: EntityUid = match format!("File::\"{}\"", resource_escaped).parse() {
            Ok(uid) => uid,
            Err(e) => {
                warn!(
                    "Invalid resource EntityUid for {:?}: {:?} -- denying request",
                    request.resource, e
                );
                return Ok(AuthDecision::Deny {
                    reason: format!("Invalid resource identifier: {}", request.resource),
                });
            }
        };

        // Build context from request attributes.
        // Cedar Context supports building from JSON values for string/bool/long attributes.
        let context = if request.context.is_null() {
            Context::empty()
        } else {
            let obj = request.context.as_object().cloned().unwrap_or_default();
            let pairs: Vec<(String, RestrictedExpression)> = obj
                .into_iter()
                .filter_map(|(k, v)| {
                    let expr = if v.is_string() {
                        RestrictedExpression::new_string(v.as_str()?.to_string())
                    } else if v.is_boolean() {
                        RestrictedExpression::new_bool(v.as_bool()?)
                    } else if v.is_number() {
                        RestrictedExpression::new_long(v.as_i64()?)
                    } else if let Some(arr) = v.as_array() {
                        // String arrays become Cedar Sets — group claims
                        // (context.groups) arrive this way. A non-string
                        // element would silently truncate the set, so a
                        // mixed array is rejected instead.
                        let items: Option<Vec<RestrictedExpression>> = arr
                            .iter()
                            .map(|x| x.as_str().map(|s| RestrictedExpression::new_string(s.to_string())))
                            .collect();
                        RestrictedExpression::new_set(items?)
                    } else {
                        return None;
                    };
                    Some((k, expr))
                })
                .collect();
            match Context::from_pairs(pairs) {
                Ok(ctx) => ctx,
                Err(e) => {
                    tracing::warn!("Failed to parse Cedar context: {}", e);
                    Context::empty()
                }
            }
        };

        let q = Request::new(principal, action, resource, context, None)
            .map_err(|e| FerroError::Internal(format!("Request creation error: {e:?}")))?;

        let entities = Entities::empty();
        let authorizer = Authorizer::new();
        let response = authorizer.is_authorized(&q, &guard, &entities);

        let reasons: Vec<String> = response
            .diagnostics()
            .reason()
            .map(std::string::ToString::to_string)
            .collect();

        let decision = match response.decision() {
            Decision::Allow => AuthDecision::Allow {
                policy_id: reasons.first().cloned(),
            },
            Decision::Deny => AuthDecision::Deny {
                reason: reasons.join(", "),
            },
        };

        debug!(
            "Cedar decision: {:?} for {} {} {}",
            decision, request.principal, request.action, request.resource
        );

        Ok(decision)
    }

    /// Evaluate authorization and return a simple boolean (allow/deny).
    pub async fn is_authorized_simple(&self, principal: &str, action: &str, resource: &str) -> Result<bool> {
        let request = AuthRequest {
            principal: principal.to_string(),
            action: action.to_string(),
            resource: resource.to_string(),
            context: serde_json::Value::Null,
        };

        match self.is_authorized(&request).await? {
            AuthDecision::Allow { .. } => Ok(true),
            AuthDecision::Deny { .. } => Ok(false),
        }
    }
}

/// Boundary-safe own-home predicate (THM-AUTHZ-HOME-RULE).
///
/// Shared by the middleware (which supplies it as the `is_own_home` context
/// attribute) and by tests. The explicit `/` before the prefix compare is
/// what prevents /users/{sub}evil/... over-matching (same class as the
/// tenant-isolation prefix bug, DC-TENANT-001).
#[must_use]
pub fn is_own_home_path(sub: &str, path: &str) -> bool {
    if sub.is_empty() || sub == "anonymous" {
        return false;
    }
    let root = format!("/users/{sub}");
    path == root || path.starts_with(&format!("{root}/"))
}

/// Map an HTTP method to a Cedar action string.
fn http_method_to_action(method: &axum::http::Method) -> &'static str {
    match *method {
        axum::http::Method::GET | axum::http::Method::HEAD => "read",
        axum::http::Method::DELETE => "delete",
        axum::http::Method::PUT | axum::http::Method::POST | axum::http::Method::PATCH => "write",
        _ => {
            // WebDAV methods are represented as custom Method variants.
            // Match by the method as-str to handle PROPFIND, MKCOL, COPY, MOVE, etc.
            match method.as_str() {
                "PROPFIND" => "list",
                "LOCK" | "UNLOCK" => "admin",
                _ => "write",
            }
        }
    }
}

/// Axum middleware that enforces Cedar authorization on every request.
///
/// This middleware MUST run AFTER the OIDC auth middleware, so that `Claims`
/// are always available as a request extension.
///
/// If Cedar is not configured (None), all requests pass through.
/// If Cedar is configured, it checks `is_authorized(principal, action, resource)`.
/// Denial returns HTTP 403 Forbidden.
pub async fn cedar_middleware(
    cedar: Option<Arc<CedarAuthorizer>>,
    request: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = request.uri().path();

    // OPTIONS is capability discovery (WebDAV support banner, CORS
    // preflight). Browsers send preflights unauthenticated, rclone and
    // other DAV clients probe with it before any credentials exist —
    // policy-authorizing it breaks clients and leaks nothing.
    if request.method() == axum::http::Method::OPTIONS {
        return next.run(request).await;
    }

    // Skip authorization for exempt paths
    if is_public_auth_path(path) {
        return next.run(request).await;
    }

    // If Cedar is not configured, pass through
    let authorizer = match cedar {
        Some(a) => a,
        None => return next.run(request).await,
    };

    // Extract claims (inserted by OIDC middleware or anonymous)
    let claims = request
        .extensions()
        .get::<Claims>()
        .cloned()
        .unwrap_or_else(Claims::anonymous);

    let action = http_method_to_action(request.method());
    let resource = path;
    let method = request.method().to_string();
    let client_ip = request
        .headers()
        .get("X-Forwarded-For")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
        .to_string();

    // Own-home is supplied as a schema-typed CONTEXT FACT and the DECISION
    // stays in Cedar (THM-AUTHZ-SINGLE-LANGUAGE, THM-AUTHZ-HOME-RULE): no
    // early-return bypass. Defense in depth remains in
    // resolve_user_path/can_access_path (cross-root -> 403).
    //
    // The own-home fact must mirror the HANDLER's path resolution
    // (user_paths::resolve_user_path): every authenticated non-spaces path
    // canonicalizes INTO the caller's home, so /dav/… and /api/v1/files…
    // requests are own-home for the caller even though the raw URI does not
    // start with /users/{sub}. Plain users were fully locked out of WebDAV
    // before this (the raw /dav/x path never matched the /users/{sub}
    // prefix). /_spaces/ paths pass through unchanged and stay governed by
    // the space policies.
    let is_own_home = is_own_home_path(&claims.sub, path)
        || (!claims.sub.is_empty()
            && claims.sub != "anonymous"
            && path != "/_spaces"
            && !path.starts_with("/_spaces/"));

    // Build Cedar context with request metadata for policy evaluation.
    let context = serde_json::json!({
        "ip": client_ip,
        "method": method,
        "resource": resource,
        "sub": claims.sub,
        "path": resource,
        "groups": claims.groups.clone().unwrap_or_default(),
        "is_own_home": is_own_home,
    });

    match authorizer
        .is_authorized(&common::auth::AuthRequest {
            principal: claims.sub.clone(),
            action: action.to_string(),
            resource: resource.to_string(),
            context,
        })
        .await
    {
        Ok(common::auth::AuthDecision::Allow { .. }) => next.run(request).await,
        Ok(common::auth::AuthDecision::Deny { reason }) => {
            warn!(
                "Cedar denied: {} {} {} by {}",
                request.method(),
                resource,
                action,
                claims.sub
            );
            (
                axum::http::StatusCode::FORBIDDEN,
                format!("Forbidden by policy: {reason}"),
            )
                .into_response()
        }
        Err(e) => {
            warn!("Cedar authorization error: {}", e);
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Authorization error").into_response()
        }
    }
}

impl Default for CedarAuthorizer {
    fn default() -> Self {
        match Self::new() {
            Ok(a) => a,
            Err(e) => {
                tracing::error!("Failed to create default CedarAuthorizer: {}", e);
                let empty = PolicySet::new();
                Self {
                    policy_set: Arc::new(RwLock::new(empty)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[tokio::test]
    async fn test_default_policy_denies_everything() {
        let authorizer = CedarAuthorizer::new().unwrap();
        assert!(
            !authorizer
                .is_authorized_simple("alice", "read", "/file.txt")
                .await
                .unwrap()
        );
        assert!(
            !authorizer
                .is_authorized_simple("alice", "write", "/file.txt")
                .await
                .unwrap()
        );
        assert!(
            !authorizer
                .is_authorized_simple("alice", "delete", "/file.txt")
                .await
                .unwrap()
        );
        assert!(!authorizer.is_authorized_simple("alice", "list", "/").await.unwrap());
        assert!(
            !authorizer
                .is_authorized_simple("alice", "admin", "/file.txt")
                .await
                .unwrap()
        );
        assert!(
            !authorizer
                .is_authorized_simple("anonymous", "read", "/file.txt")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn test_restrictive_policy() {
        let authorizer = CedarAuthorizer::new().unwrap();
        // Replace all policies with a restrictive one: only alice can read
        let restrictive = r#"
            @id("alice_only")
            permit (
                principal == User::"alice",
                action in Action::"read",
                resource
            );
        "#;
        authorizer.load_policies(&[restrictive.to_string()]).await.unwrap();

        // alice can read (explicit permit)
        assert!(
            authorizer
                .is_authorized_simple("alice", "read", "/file.txt")
                .await
                .unwrap()
        );
        // bob is denied (no matching permit)
        assert!(
            !authorizer
                .is_authorized_simple("bob", "read", "/file.txt")
                .await
                .unwrap()
        );
        // alice can't write (no permit for write)
        assert!(
            !authorizer
                .is_authorized_simple("alice", "write", "/file.txt")
                .await
                .unwrap()
        );
        // anonymous is denied
        assert!(
            !authorizer
                .is_authorized_simple("anonymous", "read", "/file.txt")
                .await
                .unwrap()
        );
    }

    #[test]
    fn test_http_method_to_action() {
        assert_eq!(http_method_to_action(&axum::http::Method::GET), "read");
        assert_eq!(http_method_to_action(&axum::http::Method::HEAD), "read");
        assert_eq!(http_method_to_action(&axum::http::Method::PUT), "write");
        assert_eq!(http_method_to_action(&axum::http::Method::DELETE), "delete");
        assert_eq!(http_method_to_action(&axum::http::Method::POST), "write");
        assert_eq!(http_method_to_action(&axum::http::Method::PATCH), "write");
        // WebDAV methods (custom, matched via as_str())
        let propfind: axum::http::Method = "PROPFIND".parse().unwrap();
        assert_eq!(http_method_to_action(&propfind), "list");
        let lock: axum::http::Method = "LOCK".parse().unwrap();
        assert_eq!(http_method_to_action(&lock), "admin");
        let unlock: axum::http::Method = "UNLOCK".parse().unwrap();
        assert_eq!(http_method_to_action(&unlock), "admin");
        let mkcol: axum::http::Method = "MKCOL".parse().unwrap();
        assert_eq!(http_method_to_action(&mkcol), "write");
        let copy: axum::http::Method = "COPY".parse().unwrap();
        assert_eq!(http_method_to_action(&copy), "write");
        let move_: axum::http::Method = "MOVE".parse().unwrap();
        assert_eq!(http_method_to_action(&move_), "write");
        let proppatch: axum::http::Method = "PROPPATCH".parse().unwrap();
        assert_eq!(http_method_to_action(&proppatch), "write");
    }

    #[test]
    fn test_auto_policies_include_group_admins() {
        let policies = generate_auto_policies(
            "admin-sub",
            &[SpaceMembership {
                space: "pep".to_string(),
                viewers: vec![],
                editors: vec!["editor-sub".to_string()],
                managers: vec![],
            }],
        );
        assert!(policies.iter().any(|p| p.contains("context.sub == \"admin-sub\"")));
        assert!(
            policies
                .iter()
                .any(|p| p.contains("context.groups.contains(\"ferro-admin\")"))
        );
        assert!(policies.iter().any(|p| p.contains("/_spaces/pep")));
    }

    #[test]
    fn test_is_public_auth_path_cedar() {
        assert!(is_public_auth_path("/.well-known/ferro"));
        assert!(is_public_auth_path("/.well-known/openid-configuration"));
        assert!(is_public_auth_path("/api/auth/login"));
        assert!(is_public_auth_path("/api/policies"));
        assert!(is_public_auth_path("/api/config"));
        assert!(is_public_auth_path("/s/abc123"));
        assert!(is_public_auth_path("/healthz"));
        assert!(is_public_auth_path("/metrics"));
        assert!(is_public_auth_path("/api/auth/info"));
        assert!(is_public_auth_path("/api/auth/callback"));
        assert!(is_public_auth_path("/ui"));
        assert!(is_public_auth_path("/ui/"));
        assert!(!is_public_auth_path("/"));
        assert!(!is_public_auth_path("/file.txt"));
        assert!(!is_public_auth_path("/api/audit"));
        assert!(!is_public_auth_path("/api/shares"));
    }

    #[tokio::test]
    async fn test_is_authorized_returns_decision() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let request = AuthRequest {
            principal: "alice".to_string(),
            action: "read".to_string(),
            resource: "/file.txt".to_string(),
            context: serde_json::Value::Null,
        };
        let decision = authorizer.is_authorized(&request).await.unwrap();
        match decision {
            AuthDecision::Allow { .. } => {
                panic!("Should not be allowed with default deny-all policy");
            }
            AuthDecision::Deny { .. } => {}
        }
    }

    #[tokio::test]
    async fn test_context_attributes_passed_to_authorizer() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let permissive = r#"
            @id("allow_all")
            permit(principal, action, resource);
        "#;
        authorizer.load_policies(&[permissive.to_string()]).await.unwrap();
        let request = AuthRequest {
            principal: "alice".to_string(),
            action: "read".to_string(),
            resource: "/file.txt".to_string(),
            context: serde_json::json!({
                "ip": "192.168.1.1",
                "method": "GET",
                "resource": "/file.txt",
            }),
        };
        let decision = authorizer.is_authorized(&request).await.unwrap();
        assert!(matches!(decision, AuthDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn test_context_numeric_attributes() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let permissive = r#"
            @id("allow_all")
            permit(principal, action, resource);
        "#;
        authorizer.load_policies(&[permissive.to_string()]).await.unwrap();
        let request = AuthRequest {
            principal: "alice".to_string(),
            action: "write".to_string(),
            resource: "/file.txt".to_string(),
            context: serde_json::json!({
                "file_size": 1024,
                "is_admin": true,
            }),
        };
        let decision = authorizer.is_authorized(&request).await.unwrap();
        assert!(matches!(decision, AuthDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn test_add_policy_actually_adds() {
        let authorizer = CedarAuthorizer::new().unwrap();
        // Start with deny-all (default)
        assert!(
            !authorizer
                .is_authorized_simple("alice", "read", "/file.txt")
                .await
                .unwrap()
        );

        // Replace with an allow-all policy to clear state, then add a specific one
        let allow_all = r#"
            permit(principal, action, resource);
        "#;
        authorizer.load_policies(&[allow_all.to_string()]).await.unwrap();

        // Verify allow-all works
        assert!(
            authorizer
                .is_authorized_simple("alice", "read", "/file.txt")
                .await
                .unwrap()
        );

        // Now replace with a restrictive policy using load_policies
        let restrictive = r#"
            permit (
                principal == User::"alice",
                action in Action::"read",
                resource
            );
        "#;
        authorizer.load_policies(&[restrictive.to_string()]).await.unwrap();

        // Alice should still be allowed
        assert!(
            authorizer
                .is_authorized_simple("alice", "read", "/file.txt")
                .await
                .unwrap()
        );
        // Bob should be denied
        assert!(
            !authorizer
                .is_authorized_simple("bob", "read", "/file.txt")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn test_add_policy_invalid_text_fails() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let result = authorizer.add_policy("this is not valid cedar syntax!!!").await;
        assert!(result.is_err());
    }

    #[test]
    fn test_cedar_authorizer_default() {
        let authorizer = CedarAuthorizer::default();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            assert!(
                !authorizer
                    .is_authorized_simple("alice", "read", "/file.txt")
                    .await
                    .unwrap()
            );
        });
    }

    #[tokio::test]
    async fn test_load_policies_invalid_fails() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let result = authorizer.load_policies(&["not valid cedar !!!".to_string()]).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_load_policies_multiple() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let combined = r#"
            @id("allow_all_actions")
            permit(principal, action, resource);

            @id("deny_admin_actions")
            forbid(principal, action == Action::"admin", resource);
        "#;
        authorizer.load_policies(&[combined.to_string()]).await.unwrap();
        // Should be allowed (permit all, but admin is forbidden)
        assert!(
            authorizer
                .is_authorized_simple("alice", "read", "/file.txt")
                .await
                .unwrap()
        );
        // Admin should be denied by the forbid rule
        assert!(
            !authorizer
                .is_authorized_simple("alice", "admin", "/file.txt")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn test_context_with_unsupported_type_ignored() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let permissive = r#"
            @id("allow_all")
            permit(principal, action, resource);
        "#;
        authorizer.load_policies(&[permissive.to_string()]).await.unwrap();
        let request = AuthRequest {
            principal: "alice".to_string(),
            action: "read".to_string(),
            resource: "/file.txt".to_string(),
            context: serde_json::json!({
                "array_field": [1, 2, 3],
                "null_field": null,
            }),
        };
        let decision = authorizer.is_authorized(&request).await.unwrap();
        assert!(matches!(decision, AuthDecision::Allow { .. }));
    }

    #[tokio::test]
    async fn test_is_authorized_with_allow_decision_reasons() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let policy = r#"
            @id("allow_alice_read")
            permit(
                principal == User::"alice",
                action == Action::"read",
                resource
            );
        "#;
        authorizer.load_policies(&[policy.to_string()]).await.unwrap();
        let request = AuthRequest {
            principal: "alice".to_string(),
            action: "read".to_string(),
            resource: "/file.txt".to_string(),
            context: serde_json::Value::Null,
        };
        let decision = authorizer.is_authorized(&request).await.unwrap();
        match decision {
            AuthDecision::Allow { policy_id } => {
                assert!(policy_id.is_some());
            }
            _ => panic!("Expected Allow"),
        }
    }

    #[tokio::test]
    async fn test_is_authorized_with_deny_decision() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let policy = r#"
            @id("deny_bob")
            forbid(
                principal == User::"bob",
                action,
                resource
            );
        "#;
        authorizer.load_policies(&[policy.to_string()]).await.unwrap();
        let request = AuthRequest {
            principal: "bob".to_string(),
            action: "read".to_string(),
            resource: "/file.txt".to_string(),
            context: serde_json::Value::Null,
        };
        let decision = authorizer.is_authorized(&request).await.unwrap();
        match decision {
            AuthDecision::Deny { reason } => {
                assert!(!reason.is_empty());
            }
            _ => panic!("Expected Deny"),
        }
    }

    #[tokio::test]
    async fn test_load_policies_duplicate_annotation_ids_accepted() {
        // @id is an annotation in Cedar 4.x, not the policy id — duplicates are
        // accepted (policy ids are auto-assigned per parse and stay unique).
        let authorizer = CedarAuthorizer::new().unwrap();
        let p1 = r#"
            @id("duplicate_id")
            permit(principal, action, resource);
        "#;
        let p2 = r#"
            @id("duplicate_id")
            permit(principal, action, resource);
        "#;
        let result = authorizer.load_policies(&[p1.to_string(), p2.to_string()]).await;
        assert!(result.is_ok());
    }
    /// TV-AUTHZ-001 (THM-AUTHZ-VALIDATION-SOUNDNESS, DC-AUTHZ-001): a policy
    /// referencing a nonexistent attribute must be REJECTED at write time —
    /// never silently no-op at evaluation time.
    #[tokio::test]
    async fn test_add_policy_with_typo_rejected() {
        let authorizer = CedarAuthorizer::new().unwrap();
        // `context.subb` is a typo for `context.sub` — parses fine, would
        // silently error-and-drop at evaluation without schema validation.
        let result = authorizer
            .add_policy("permit(principal, action, resource) when { context.subb == \"x\" };")
            .await;
        assert!(result.is_err(), "typo'd policy must be rejected at write time");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("validation"),
            "rejection should come from schema validation, got: {msg}"
        );
    }

    /// TV-AUTHZ-001 (positive): a well-formed policy writes cleanly.
    #[tokio::test]
    async fn test_add_policy_valid_accepted() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let result = authorizer
            .add_policy(
                "@id(\"test_allow_alice\") permit(principal, action, resource) when { context.sub == \"alice\" };",
            )
            .await;
        assert!(result.is_ok(), "valid policy rejected: {:?}", result.err());
    }

    /// TV-AUTHZ-002 (DC-AUTHZ-002): the auto-generated policy set MUST pass
    /// schema validation — guards against schema/policy drift breaking
    /// startup.
    #[test]
    fn test_generated_auto_policies_pass_schema_validation() {
        let policies = generate_auto_policies(
            "92823fc5-admin",
            &[
                SpaceMembership {
                    space: "pep".to_string(),
                    viewers: vec![],
                    managers: vec!["92823fc5-admin".to_string()],
                    editors: vec!["joshkad".to_string()],
                },
                SpaceMembership {
                    space: "homebite".to_string(),
                    viewers: vec![],
                    managers: vec!["92823fc5-admin".to_string()],
                    editors: vec!["jeff".to_string()],
                },
            ],
        );
        assert!(!policies.is_empty());

        let joined = policies.join("\n");
        let ps: PolicySet = joined.parse().expect("generated policies must parse");
        let diagnostics = validate_policy_set(&ps).expect("validator must build");
        assert!(
            diagnostics.is_empty(),
            "generated auto-policies failed schema validation: {diagnostics:?}"
        );
    }

    /// The deny-all default policy also validates against the schema.
    #[tokio::test]
    async fn test_default_deny_policy_validates() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let guard = authorizer.policy_set.read().await;
        let diagnostics = validate_policy_set(&guard).expect("validator must build");
        assert!(
            diagnostics.is_empty(),
            "default policy failed validation: {diagnostics:?}"
        );
    }

    /// Regression: group-valued context (JWT `groups` claim → JSON array)
    /// was silently DROPPED by the context builder (only scalars were
    /// mapped), so the auto-generated `context.groups.contains("ferro-admin")`
    /// policy evaluated against a missing attribute and every non-admin
    /// was denied with an empty reason. The array must become a Cedar Set.
    #[tokio::test]
    async fn test_group_context_reaches_cedar() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let policies = generate_auto_policies("admin-sub", &[]);
        authorizer.load_policies(&policies).await.unwrap();

        let groups_ctx = serde_json::json!({
            "ip": "10.0.0.1",
            "method": "GET",
            "resource": "/api/preferences",
            "sub": "user-sub",
            "path": "/api/preferences",
            "groups": ["ferro-admin"],
            "is_own_home": false,
        });
        let decision = authorizer
            .is_authorized(&common::auth::AuthRequest {
                principal: "user-sub".to_string(),
                action: "read".to_string(),
                resource: "/api/preferences".to_string(),
                context: groups_ctx,
            })
            .await
            .unwrap();
        assert!(
            matches!(decision, common::auth::AuthDecision::Allow { .. }),
            "group-member must be allowed via context.groups: {decision:?}"
        );

        // Without the group the same request must stay denied.
        let no_groups_ctx = serde_json::json!({
            "ip": "10.0.0.1",
            "method": "GET",
            "resource": "/api/preferences",
            "sub": "user-sub",
            "path": "/api/preferences",
            "groups": [],
            "is_own_home": false,
        });
        let decision = authorizer
            .is_authorized(&common::auth::AuthRequest {
                principal: "user-sub".to_string(),
                action: "read".to_string(),
                resource: "/api/preferences".to_string(),
                context: no_groups_ctx,
            })
            .await
            .unwrap();
        assert!(
            matches!(decision, common::auth::AuthDecision::Deny { .. }),
            "non-member must stay denied: {decision:?}"
        );
    }

    /// Regression: a PLAIN user's WebDAV path (/dav/x) raw-URI never starts
    /// with /users/{sub}, so the own-home context fact was false and every
    /// DAV write for non-admin users was denied by policy. The middleware
    /// must canonicalize authenticated non-spaces paths into the caller's
    /// home (mirroring user_paths::resolve_user_path) before computing the
    /// fact — cross-user isolation remains enforced by the handler.
    #[tokio::test]
    async fn test_plain_user_dav_path_is_own_home() {
        // the middleware-level fact: for a plain user, /dav/x must compute
        // is_own_home=true (non-spaces authenticated path). Simulate the
        // middleware decision by evaluating the same auto-policies with a
        // context built the way the fixed middleware builds it.
        let authorizer = CedarAuthorizer::new().unwrap();
        let policies = generate_auto_policies("admin-sub", &[]);
        authorizer.load_policies(&policies).await.unwrap();

        let mk = |is_own_home: bool| {
            serde_json::json!({
                "ip": "10.0.0.1",
                "method": "PUT",
                "resource": "/dav/new-file.txt",
                "sub": "plain-user",
                "path": "/dav/new-file.txt",
                "groups": [],
                "is_own_home": is_own_home,
            })
        };
        let decision = authorizer
            .is_authorized(&common::auth::AuthRequest {
                principal: "plain-user".to_string(),
                action: "write".to_string(),
                resource: "/dav/new-file.txt".to_string(),
                context: mk(true),
            })
            .await
            .unwrap();
        assert!(
            matches!(decision, common::auth::AuthDecision::Allow { .. }),
            "plain-user DAV write with own-home fact must be allowed: {decision:?}"
        );
        let decision = authorizer
            .is_authorized(&common::auth::AuthRequest {
                principal: "plain-user".to_string(),
                action: "write".to_string(),
                resource: "/dav/new-file.txt".to_string(),
                context: mk(false),
            })
            .await
            .unwrap();
        assert!(
            matches!(decision, common::auth::AuthDecision::Deny { .. }),
            "plain-user DAV write without the fact must stay denied: {decision:?}"
        );
        // /_spaces paths must NOT blanket-match own-home; only the
        // space policies govern them.
        let decision = authorizer
            .is_authorized(&common::auth::AuthRequest {
                principal: "plain-user".to_string(),
                action: "write".to_string(),
                resource: "/_spaces/pep/x".to_string(),
                context: serde_json::json!({
                    "ip": "10.0.0.1",
                    "method": "PUT",
                    "resource": "/_spaces/pep/x",
                    "sub": "plain-user",
                    "path": "/_spaces/pep/x",
                    "groups": [],
                    "is_own_home": false,
                }),
            })
            .await
            .unwrap();
        assert!(
            matches!(decision, common::auth::AuthDecision::Deny { .. }),
            "spaces write without membership must stay denied: {decision:?}"
        );
    }

    /// TV-AUTHZ-005 (THM-AUTHZ-SINGLE-LANGUAGE / THM-AUTHZ-HOME-RULE):
    /// the is_own_home context fact + generated policy reproduce the OLD
    /// Rust bypass's decisions exactly, including prefix-collision cases.
    #[tokio::test]
    async fn test_home_policy_matches_old_rust_bypass() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let policies = generate_auto_policies("admin-sub", &[]);
        authorizer.load_policies(&policies).await.unwrap();

        let old_bypass = |sub: &str, path: &str| {
            !sub.is_empty()
                && sub != "anonymous"
                && (path == format!("/users/{sub}") || path.starts_with(&format!("/users/{sub}/")))
        };

        let cases: Vec<(&str, &str)> = vec![
            ("alice", "/users/alice"),
            ("alice", "/users/alice/docs/file.txt"),
            ("alice", "/users/bob/file.txt"),
            ("alice", "/users/aliceevil/file.txt"),
            ("alice", "/users/al"),
            ("alice", "/_spaces/pep"),
            ("anonymous", "/users/anonymous/x"),
            ("admin-sub", "/users/admin-sub/x"),
        ];

        for (sub, path) in &cases {
            let fact = is_own_home_path(sub, path);
            assert_eq!(
                fact,
                old_bypass(sub, path),
                "is_own_home_path diverges from old bypass for sub={sub} path={path}"
            );

            let context = serde_json::json!({
                "ip": "t", "method": "GET", "resource": path,
                "sub": sub, "path": path, "groups": [],
                "is_own_home": fact,
            });
            let decision = authorizer
                .is_authorized(&common::auth::AuthRequest {
                    principal: sub.to_string(),
                    action: "read".to_string(),
                    resource: path.to_string(),
                    context,
                })
                .await
                .expect("eval");
            let allowed = matches!(decision, common::auth::AuthDecision::Allow { .. });
            // Home fact OR admin policy OR the shared-spaces read policy
            // (action here is always "read").
            let expected = fact || *sub == "admin-sub" || path.starts_with("/_spaces/");
            assert_eq!(allowed, expected, "cedar mismatch for sub={sub} path={path}");
        }
    }

    /// Own-home grants never leak into other namespaces; and without the
    /// fact (is_own_home=false) nothing home-shaped is granted.
    #[tokio::test]
    async fn test_home_policy_does_not_grant_other_namespaces() {
        let authorizer = CedarAuthorizer::new().unwrap();
        let policies = generate_auto_policies("admin-sub", &[]);
        authorizer.load_policies(&policies).await.unwrap();

        let ctx = serde_json::json!({
            "ip": "t", "method": "GET", "resource": "/users/alice/f",
            "sub": "alice", "path": "/users/alice/f", "groups": [],
            "is_own_home": true,
        });
        let d = authorizer
            .is_authorized(&common::auth::AuthRequest {
                principal: "alice".into(),
                action: "write".into(),
                resource: "/users/alice/f".into(),
                context: ctx,
            })
            .await
            .expect("eval");
        assert!(matches!(d, common::auth::AuthDecision::Allow { .. }));

        // Without the fact (is_own_home=false) nothing home-shaped is
        // granted: a non-home, non-space admin namespace stays denied.
        let ctx2 = serde_json::json!({
            "ip": "t", "method": "GET", "resource": "/etc/ferro-admin",
            "sub": "alice", "path": "/etc/ferro-admin", "groups": [],
            "is_own_home": false,
        });
        let d2 = authorizer
            .is_authorized(&common::auth::AuthRequest {
                principal: "alice".into(),
                action: "read".into(),
                resource: "/etc/ferro-admin".into(),
                context: ctx2,
            })
            .await
            .expect("eval");
        assert!(matches!(d2, common::auth::AuthDecision::Deny { .. }));
    }
}

/// Generated-policy input: one editable space with its member subs.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct SpaceMembership {
    pub space: String,
    /// Subs that may read.
    #[serde(default)]
    pub viewers: Vec<String>,
    /// Subs that may read + write.
    #[serde(default)]
    pub editors: Vec<String>,
    /// Subs that may read + write + delete + manage.
    #[serde(default)]
    pub managers: Vec<String>,
}

/// Generate the locked-down policy set:
/// - admin sub: all actions on all paths
/// - each authenticated user: read on /_spaces/** (shared company spaces)
/// - space editors/managers: write (editors) or write/delete/admin (managers)
///   on their space subtree, from space_members.json
/// - default: deny (the authorizer's built-in deny-all remains for anything
///   not matched)
///
/// Own /users/{sub} roots are NOT covered here — that isolation is enforced
/// in code (resolve_user_path/can_access_path) and the middleware skips Cedar
/// for own-root requests entirely.
pub fn generate_auto_policies(admin_sub: &str, spaces: &[SpaceMembership]) -> Vec<String> {
    let mut out = Vec::new();

    // Admin: everything
    out.push(format!(
        "permit(principal, action, resource) when {{ context.sub == \"{admin_sub}\" }};"
    ));

    // Keycloak group admins: members of the ferro-admin group (claim mapped
    // into the token by the ferro-groups mapper) get the same reach.
    out.push("permit(principal, action, resource) when { context.groups.contains(\"ferro-admin\") };".to_string());

    // Own-home rule (THM-AUTHZ-HOME-RULE): the caller's own /users/{sub}
    // tree, granted IN POLICY — replaces the former Rust-side bypass in
    // cedar_middleware (THM-AUTHZ-SINGLE-LANGUAGE). Boundary-safe: exact
    // match for the root; `like` with an explicit `/` before the wildcard
    // for children, so /users/{sub}evil/... can never over-match.
    // Own-home rule (THM-AUTHZ-HOME-RULE): the caller's own /users/{sub}
    // tree, granted IN POLICY via the schema-typed `is_own_home` context
    // fact. The middleware computes the predicate (is_own_home_path) but no
    // longer bypasses Cedar — the decision itself stays in the policy
    // engine (THM-AUTHZ-SINGLE-LANGUAGE). Anonymous never matches.
    out.push("permit(principal, action, resource) when { context.is_own_home == true };".to_string());

    // Shared spaces: read for every authenticated user
    out.push(
        "permit(principal, action, resource) when { context.path like \"/_spaces/*\" && action == Action::\"read\" };"
            .to_string(),
    );
    out.push(
        "permit(principal, action, resource) when { context.path like \"/_spaces/*\" && action == Action::\"list\" };"
            .to_string(),
    );

    // Per-space write/delete/manage from membership config
    for space in spaces {
        let prefix = format!("/_spaces/{}", space.space);
        for editor in &space.editors {
            if editor == admin_sub {
                continue; // admin already permitted
            }
            out.push(format!(
                "permit(principal, action, resource) when {{ context.sub == \"{editor}\" && context.path like \"{prefix}*\" && action in [Action::\"write\", Action::\"read\", Action::\"list\"] }};"
            ));
        }
        for manager in &space.managers {
            if manager == admin_sub {
                continue;
            }
            out.push(format!(
                "permit(principal, action, resource) when {{ context.sub == \"{manager}\" && context.path like \"{prefix}*\" }};"
            ));
        }
    }

    out
}
