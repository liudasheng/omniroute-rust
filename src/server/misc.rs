//! Misc handlers: catch-all 404 (JSON, never HTML) and combo test replay.

use crate::errors::ApiError;
use crate::router::combo;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use serde_json::{json, Value};
use std::sync::Arc;

/// Catch-all: unknown /v1/* & /api/* → OpenAI-shaped JSON 404
/// (parity: catch-all `route.ts`, `unknown_route`).
pub async fn not_found(uri: axum::http::Uri) -> axum::response::Response {
    ApiError::not_found_unknown_route(uri.path()).into()
}

/// `POST /v1/combos/test` — resolve a combo candidate chain. With
/// `{"execute":true}` it also sends a one-token probe to every model in the
/// resolved combo (the dashboard's Test button); without it this remains a
/// cheap dry-run used by auto-combo duplication.
pub async fn combos_test(
    State(state): State<Arc<AppState>>,
    _headers: HeaderMap,
    bytes: Bytes,
) -> axum::response::Response {
    // This endpoint is a dashboard dry-run, not an inference request. The
    // original dashboard calls it with its management session; keep master
    // and admin API keys valid through the same management policy.
    if let Err(e) = crate::server::auth::require_management(&state, &_headers) {
        return e.into();
    }
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(e) => return ApiError::new(400, format!("invalid JSON body: {e}")).into(),
    };
    let Some(model) = body.get("model").and_then(|m| m.as_str()) else {
        return ApiError::new(400, "missing required field: model").into();
    };
    let execute = body.get("execute").and_then(|v| v.as_bool()).unwrap_or(false);
    let candidates = combo::resolve_candidates(&state, model);
    let mut chain: Vec<Value> = candidates
        .iter()
        .map(|c| {
            json!({
                "provider": c.provider,
                "model": c.model,
                "combo": c.combo,
                "position": c.position,
                "available": state.circuits.is_available(&c.provider),
                "modelBanned": state.circuits.is_model_banned(&c.provider, &c.model),
            })
        })
        .collect();
    if execute {
        // A provider can hold several connections (one per account), and each
        // account carries its own upstream budget. Probing only the first one
        // reports an exhausted account as a broken provider while a sibling
        // still serves, so every enabled connection is tried and the first
        // success speaks for the provider.
        let connections = state.provider_connections.all_unmasked();
        for (candidate, result) in candidates.iter().zip(chain.iter_mut()) {
            let mut siblings: Vec<_> = connections
                .iter()
                .filter(|c| c.enabled && c.provider == candidate.provider)
                .cloned()
                .collect();
            // How many accounts the operator actually configured: the synthetic
            // fallback below is a single probe, not an account to rotate over.
            let accounts = siblings.len();
            if siblings.is_empty() {
                siblings.push(crate::server::providers_admin::ProviderConnection {
                    oauth: Default::default(),
                    id: format!("probe-{}", candidate.provider),
                    provider: candidate.provider.clone(),
                    name: candidate.provider.clone(),
                    api_key: None,
                    base_url: None,
                    api_type: None,
                    proxy_url: None,
                    model_list: vec![candidate.model.clone()],
                    synced_models: Vec::new(),
                    model_metadata: std::collections::HashMap::new(),
                    synced_at_ms: 0,
                    hidden_models: Vec::new(),
                    enabled: true,
                    created_at_ms: 0,
                });
            }
            // Moving to a sibling mirrors routing's own retry rule; anything
            // else fails the same way on every account and stops the walk.
            let mut attempts: Vec<Value> = Vec::with_capacity(siblings.len());
            let mut winner: Option<(String, u64, String)> = None;
            for connection in &siblings {
                let (ok, latency, detail) = crate::server::admin::probe_connection_with_model(
                    &state,
                    connection,
                    Some(candidate.model.clone()),
                )
                .await;
                attempts.push(json!({
                    "connectionId": connection.id,
                    "connection": connection.name,
                    "ok": ok,
                    "latency_ms": latency,
                    "detail": detail,
                }));
                if ok {
                    winner = Some((connection.name.clone(), latency, detail));
                    break;
                }
                if !probe_failure_is_account_scoped(&candidate.provider, &candidate.model, &detail) {
                    break;
                }
            }
            result["tested"] = json!(true);
            result["ok"] = json!(winner.is_some());
            result["accountsAvailable"] = json!(accounts);
            match winner {
                Some((served_by, latency, detail)) => {
                    result["latency_ms"] = json!(latency);
                    result["detail"] = json!(detail);
                    result["servedBy"] = json!(served_by);
                }
                None => {
                    // Every account that was tried refused. Report the answer
                    // of the last one, which is the verdict that stopped the
                    // walk, and keep the per-account trail so an exhausted
                    // sibling reads differently from a misconfigured provider.
                    let last = attempts.last().cloned().unwrap_or(Value::Null);
                    result["latency_ms"] = last.get("latency_ms").cloned().unwrap_or(json!(0));
                    result["detail"] = last.get("detail").cloned().unwrap_or(json!("probe failed"));
                    result["accountsTried"] = json!(attempts.len());
                }
            }
            result["attempts"] = json!(attempts);
        }
    }
    let tested = chain.iter().filter(|c| c["tested"].as_bool().unwrap_or(false)).count();
    let passed = chain.iter().filter(|c| c["ok"].as_bool().unwrap_or(false)).count();
    (
        axum::http::StatusCode::OK,
        axum::Json(json!({
            "model": model,
            "executed": execute,
            "candidates": chain,
            "summary": if execute { json!({"total": tested, "passed": passed, "failed": tested - passed}) } else { Value::Null },
        })),
    )
        .into_response()
}

/// Does a failed probe answer belong to the credential rather than to the
/// request? Mirrors routing's own retry rule: the same candidate is answered on
/// a sibling account only for a subscription provider's 401/403/429, or for the
/// paid Go tier's 429. Everything else — a bad request, a broken model, a
/// transport failure — moves to the next candidate, so the probe must not walk
/// accounts that will repeat the answer.
fn probe_failure_is_account_scoped(provider: &str, model: &str, detail: &str) -> bool {
    let Some(rest) = detail.strip_prefix("HTTP ") else {
        return false;
    };
    let code: u16 = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if code != 429 {
        return matches!(code, 401 | 403) && crate::oauth::is_subscription_provider(provider);
    }
    crate::oauth::is_subscription_provider(provider)
        || (provider == "opencode-go" && !crate::router::combo::is_free_model(provider, model))
}

#[cfg(test)]
mod tests {
    use super::probe_failure_is_account_scoped;

    #[test]
    fn account_scoped_refusals_walk_to_a_sibling() {
        // The paid Go tier's 429 answers the account, so the next one is worth
        // a probe.
        assert!(probe_failure_is_account_scoped(
            "opencode-go",
            "deepseek-v4.1-flash",
            "HTTP 429: OpenCode Go usage limit reached (monthly, resets in 7d 5h)."
        ));
        // A subscription provider rotates its accounts on auth and quota alike.
        for detail in ["HTTP 401: expired token", "HTTP 403: forbidden", "HTTP 429: limit"] {
            assert!(
                probe_failure_is_account_scoped("codex", "gpt-5.6", detail),
                "a sibling may still answer: {detail}"
            );
        }
    }

    #[test]
    fn request_scoped_refusals_stop_the_walk() {
        for detail in [
            "HTTP 400: model not supported",
            "HTTP 404: no such route",
            "HTTP 422: bad parameters",
            "HTTP 500: upstream boom",
            "HTTP 503: unavailable",
            "connection ok",
            // What a real transport failure looks like: `UpstreamError`'s
            // Display, and the subscription probe's own message.
            "error sending request for url (https://opencode.ai/zen/go/v1/chat/completions)",
            "Subscription upstream network error",
        ] {
            assert!(
                !probe_failure_is_account_scoped("opencode-go", "deepseek-v4.1-flash", detail),
                "every account repeats this: {detail}"
            );
        }
        // A keyed provider's 429 answers the model, not another account.
        assert!(!probe_failure_is_account_scoped("openrouter", "some-model", "HTTP 429: too many"));
        // The free Go tier is a shared lane, not a per-account subscription.
        assert!(!probe_failure_is_account_scoped("opencode-go", "beam-free", "HTTP 429: limit"));
    }
}
