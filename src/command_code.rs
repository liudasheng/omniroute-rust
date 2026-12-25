//! Command Code's request identity: CLI version headers and per-conversation
//! session id.
//!
//! The Provider API requires `CommandCode-Session-Id` on `/chat/completions`,
//! `/responses` and `/messages` from 2026-12-23, and answers a request without
//! it with 400 `session_id_required`. The value names one conversation so the
//! upstream can reuse its prompt cache; one value per conversation, reused on
//! every turn of it.
//!
//! First-party endpoints also identify the official CLI by version; sharing
//! this pair keeps inference, probes, sync and quota requests consistent.

use sha2::Digest as _;

/// Version of the official Command Code CLI the gateway identifies as.
pub const CLI_VERSION: &str = "1.100.3";
/// User-Agent the official CLI sends to first-party endpoints.
pub const USER_AGENT: &str = "cli";
/// Header carrying the CLI version on first-party requests.
pub const VERSION_HEADER: &str = "x-command-code-version";
/// The official CLI identity headers shared by every first-party request.
pub const IDENTITY_HEADERS: [(&str, &str); 2] = [
    ("user-agent", USER_AGENT),
    (VERSION_HEADER, CLI_VERSION),
];

/// The header the Provider API reads. Any printable ASCII string up to 256
/// characters works; the gateway sends 32 hex characters.
pub const SESSION_HEADER: &str = "CommandCode-Session-Id";

/// The conversation anchor carried by the body, in priority order.
///
/// A caller-supplied `prompt_cache_key` is the explicit answer to "which
/// conversation is this". Otherwise the first user message names it: the only
/// part of the request that stays put while the history grows. A Responses
/// caller that chains `previous_response_id` without a cache key has no stable
/// anchor, so each turn gets a fresh id — that costs prompt-cache reuse, never
/// correctness.
fn conversation_anchor(body: &serde_json::Value) -> String {
    if let Some(key) = body.get("prompt_cache_key").and_then(|v| v.as_str()) {
        if !key.is_empty() {
            return key.to_string();
        }
    }
    let seed = crate::opencode_free::conversation_seed(body);
    if !seed.is_empty() {
        return seed;
    }
    // Responses-shaped callers may send `input` as one plain string, a shape
    // the free lane's reader does not walk.
    body.get("input")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// The session id for one conversation, stable across its turns and distinct
/// between conversations.
///
/// The anchor comes from [`conversation_anchor`]; it is hashed with a salt
/// naming the tenant so two callers with the same opening message are not
/// handed one upstream session.
pub fn session_id(salt: &str, body: &serde_json::Value) -> String {
    let anchor = conversation_anchor(body);
    let digest = sha2::Sha256::digest(format!("command-code\u{0}{salt}\u{0}{anchor}").as_bytes());
    digest[..16].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Add the session header unless the caller's own headers already carry it.
pub fn apply_session_header(
    headers: &mut Vec<(String, String)>,
    salt: &str,
    body: &serde_json::Value,
) {
    if headers
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case(SESSION_HEADER))
    {
        return;
    }
    headers.push((SESSION_HEADER.into(), session_id(salt, body)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(first: &str) -> serde_json::Value {
        json!({"messages": [
            {"role": "system", "content": "you are a helper"},
            {"role": "user", "content": first},
            {"role": "assistant", "content": "ok"}
        ]})
    }

    #[test]
    fn one_conversation_keeps_one_id_as_it_grows() {
        let mut later = body("hello");
        later["messages"].as_array_mut().unwrap().push(json!({"role": "user", "content": "next"}));
        assert_eq!(session_id("conn-1", &body("hello")), session_id("conn-1", &later));
    }

    #[test]
    fn different_openings_get_different_ids() {
        assert_ne!(session_id("conn-1", &body("hello")), session_id("conn-1", &body("goodbye")));
    }

    #[test]
    fn tenants_do_not_share_an_id() {
        assert_ne!(session_id("conn-1", &body("hello")), session_id("conn-2", &body("hello")));
    }

    #[test]
    fn a_cache_key_names_the_conversation() {
        let with_key = |key: &str, text: &str| {
            json!({
                "prompt_cache_key": key,
                "messages": [{"role": "user", "content": text}]
            })
        };
        assert_eq!(
            session_id("req", &with_key("conv-a", "one")),
            session_id("req", &with_key("conv-a", "two")),
            "the same cache key keeps one id as the messages change"
        );
        assert_ne!(
            session_id("req", &with_key("conv-a", "one")),
            session_id("req", &with_key("conv-b", "one"))
        );
    }

    #[test]
    fn a_plain_string_input_names_the_conversation() {
        let request = json!({"input": "hello", "model": "m"});
        assert_eq!(session_id("req", &request), session_id("req", &request));
        assert_ne!(session_id("req", &request), session_id("req", &json!({"input": "bye"})));
    }

    #[test]
    fn the_value_is_printable_and_within_the_upstream_limit() {
        let id = session_id("conn-1", &body("hello"));
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_graphic()), "{id}");
    }

    #[test]
    fn an_existing_header_is_never_overwritten() {
        let mut headers = vec![("commandcode-session-id".to_string(), "caller-value".to_string())];
        apply_session_header(&mut headers, "conn-1", &body("hello"));
        assert_eq!(headers, vec![("commandcode-session-id".to_string(), "caller-value".to_string())]);
    }

    #[test]
    fn identity_headers_match_the_official_cli_shape() {
        assert_eq!(
            IDENTITY_HEADERS,
            [
                ("user-agent", "cli"),
                ("x-command-code-version", "1.100.3"),
            ]
        );
    }
}
