//! Token estimation (parity: `open-sse/services/compression/stats.ts`).

/// Estimate a string the same way JavaScript's `Math.ceil(text.length / 4)`
/// does. `text.length` counts UTF-16 code units, not Unicode scalar values.
pub fn estimate_tokens(text: &str) -> i64 {
    if text.is_empty() {
        return 0;
    }
    ((text.encode_utf16().count() as f64) / 4.0).ceil() as i64
}

/// Estimate a structured request as compact JSON followed by the same
/// character heuristic used by the original compression stats.
pub fn estimate_value_tokens(value: &serde_json::Value) -> i64 {
    if value.is_null() {
        return 0;
    }
    serde_json::to_string(value)
        .map(|serialized| estimate_tokens(&serialized))
        .unwrap_or(0)
}

/// Estimate a string with DeepSeek's published conversion: one English
/// character is about 0.3 token and one Chinese character about 0.6.
///
/// The ratios are the vendor's own, so this is the estimate to judge a request
/// against a DeepSeek model's window with. Counting UTF-16 code units per four
/// undercounts CJK by more than half, which let requests that cannot fit pass
/// the fit test.
pub fn estimate_tokens_official(text: &str) -> i64 {
    let mut ascii: i64 = 0;
    let mut wide: i64 = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            wide += 1;
        }
    }
    // Rounded up per class so each term stays an upper bound of its own share.
    (ascii * 3 + 9) / 10 + (wide * 6 + 9) / 10
}

/// What one embedded binary payload costs: the upstream bills an image by its
/// pixels, never by the length of its base64 text.
pub const IMAGE_TOKEN_COST: i64 = 1600;

/// Estimate a request body with the official ratios, charging embedded binary
/// payloads per item instead of per encoded character.
///
/// A base64 image is thousands of characters of text but a few dozen tokens of
/// input, so counting its length inflates any request carrying one by two
/// orders of magnitude and prunes candidates that would have served it.
pub fn estimate_value_tokens_official(value: &serde_json::Value) -> i64 {
    if value.is_null() {
        return 0;
    }
    let mut images: i64 = 0;
    let stripped = strip_binary_payloads(value, &mut images);
    let text = serde_json::to_string(&stripped)
        .map(|serialized| estimate_tokens_official(&serialized))
        .unwrap_or(0);
    text + images * IMAGE_TOKEN_COST
}

/// Replace embedded binary payloads with a short placeholder, counting them.
fn strip_binary_payloads(value: &serde_json::Value, images: &mut i64) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| strip_binary_payloads(item, images))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                // These keys hold media in every wire format the gateway
                // accepts: a data URL, a fetched image, a base64 file. Prose
                // never lives there, so charging the encoded length as text is
                // what made an image-bearing request look a hundred times its
                // real size.
                let binary = matches!(key.as_str(), "url" | "data" | "file_data" | "file_data_url")
                    && item
                        .as_str()
                        .is_some_and(|s| s.starts_with("data:") || s.len() > 1024);
                if binary {
                    *images += 1;
                    out.insert(key.clone(), Value::String("<binary>".into()));
                } else {
                    out.insert(key.clone(), strip_binary_payloads(item, images));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chars_per_four() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("ab"), 1);
        assert_eq!(estimate_tokens("abcdefgh"), 2); // 8/4
        assert_eq!(estimate_tokens("abcdefghi"), 3); // 9/4 → ceil 3
    }

    #[test]
    fn structured_values_include_json_shape() {
        let value = serde_json::json!({"messages": [{"role": "user", "content": "hello"}]});
        assert_eq!(estimate_value_tokens(&value), estimate_tokens(&serde_json::to_string(&value).unwrap()));
        assert!(estimate_value_tokens(&value) > estimate_tokens("hello"));
    }

    #[test]
    fn unicode_uses_utf16_code_units() {
        assert_eq!(estimate_tokens("😀😀"), 1);
    }

    #[test]
    fn official_estimate_matches_deepseek_ratios() {
        assert_eq!(estimate_tokens_official(""), 0);
        // 0.3 per English character, 0.6 per Chinese one.
        assert_eq!(estimate_tokens_official(&"a".repeat(100)), 30);
        assert_eq!(estimate_tokens_official(&"汉".repeat(100)), 60);
        // A ratio that is not a whole number rounds up, never down.
        assert_eq!(estimate_tokens_official("a"), 1);
        assert_eq!(estimate_tokens_official("汉"), 1);
    }

    #[test]
    fn binary_payloads_are_counted_per_item() {
        // `images` payloads of `n` base64 characters each, beside fixed text.
        let body = |images: usize, n: usize| {
            let mut content = vec![serde_json::json!({"type": "text", "text": "what is this?"})];
            for _ in 0..images {
                content.push(serde_json::json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:image/png;base64,{}", "A".repeat(n))},
                }));
            }
            serde_json::json!({"messages": [{"role": "user", "content": content}]})
        };
        assert_eq!(
            estimate_value_tokens_official(&body(1, 1_000)),
            estimate_value_tokens_official(&body(1, 50_000)),
            "the encoded length must not reach the estimate"
        );
        // One image costs its constant plus the few tokens of its own JSON
        // shape, never a share of its base64 text.
        let one = estimate_value_tokens_official(&body(1, 50_000))
            - estimate_value_tokens_official(&body(0, 0));
        assert!(
            (IMAGE_TOKEN_COST..IMAGE_TOKEN_COST + 100).contains(&one),
            "one image cost {one}"
        );
    }
}
