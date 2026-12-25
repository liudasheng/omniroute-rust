//! OpenCode **subscription quota discovery** (`/zen/go/v1/usage`).
//!
//! The DSH community quota plugins (`dsh-plugin-balance`, `dsh-quota-panel`,
//! `dsh-quota`, `dsh-hub-oauth-gateway`, `dsh-cost-meter`, Tokdash, EchoBird,
//! `dsh-opencode-go`) all read the same public endpoint:
//!
//! ```text
//! GET https://opencode.ai/zen/go/v1/usage          (alias: /inference/go/v1/usage)
//! Authorization: Bearer <OPENCODE_GO_API_KEY>
//! -> {"usage":{"rolling":{...},"weekly":{...},"monthly":{...}}}
//! ```
//!
//! Each window is `{status: "ok"|"rate-limited", percent: <used 0..100>,
//! resetsAt: <ISO-8601>}`; several plugins also accept the relative
//! `resetInSec`/`resetsInSeconds` spellings. The anonymous **Zen free lane has
//! no quota endpoint at all** — three independent sources state it explicitly
//! (EchoBird `usage_providers/opencode.rs:1`, Tokdash
//! `docs/reference/QUOTA.md:158-159`, `dsh-usage-stats lib/balance.js:7-9`) —
//! so the free lane's budget is only observable through 429/403 feedback,
//! which [`crate::opencode_free`] learns from. This module covers the tier that
//! *does* publish a reading, and turns an exhausted window into a bounded
//! routing gate so the combo falls through to a provider that still has budget.

use serde_json::Value;
use std::sync::{Arc, OnceLock, RwLock};

/// Relative paths tried in order (the second is the newer alias).
pub const USAGE_PATHS: [&str; 2] = ["/usage", "/usage?source=omniroute"];

/// How long a reading stays actionable for routing.
pub const FRESH_MS: u128 = 900_000;
/// Upper bound of the routing gate, even if the reset is further out.
pub const MAX_GATE_MS: u128 = 6 * 3_600_000;
/// Default gate when a window reports exhaustion without a reset time.
pub const DEFAULT_GATE_MS: u128 = 120_000;
/// How far behind "now" a reset must be before it reads as a unit change
/// rather than a deadline that just passed.
const STALE_RESET_MS: u128 = 6 * 3_600_000;

/// One rolling/weekly/monthly quota window.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Window {
    pub status: String,
    /// Percentage **already used** (0–100), as the upstream reports it.
    pub used_percent: f64,
    pub resets_at_ms: Option<u128>,
}

impl Window {
    pub fn exhausted(&self) -> bool {
        self.status.eq_ignore_ascii_case("rate-limited") || self.used_percent >= 100.0
    }

    pub fn remaining_percent(&self) -> f64 {
        (100.0 - self.used_percent).clamp(0.0, 100.0)
    }
}

/// Last known usage, plus where it came from.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Usage {
    pub provider: String,
    pub url: String,
    pub fetched_at_ms: u128,
    pub error: String,
    /// Prepaid balance reported by providers that work this way (OpenRouter,
    /// DeepSeek, Moonshot, SiliconFlow). `None` for windowed subscriptions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rolling: Option<Window>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly: Option<Window>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monthly: Option<Window>,
}

impl Usage {
    pub fn fresh(&self, now_ms: u128) -> bool {
        self.fetched_at_ms > 0 && now_ms.saturating_sub(self.fetched_at_ms) <= FRESH_MS
    }

    /// The tightest exhausted window, if any.
    pub fn exhausted_window(&self) -> Option<&Window> {
        [self.monthly.as_ref(), self.weekly.as_ref(), self.rolling.as_ref()]
            .into_iter()
            .flatten()
            .find(|window| window.exhausted())
    }
}

/// The reading for one credential, if a refresh has stored one.
pub fn reading_for(credential: &str) -> Option<Arc<Usage>> {
    per_credential().read().ok()?.get(credential).cloned()
}

/// The reading for an API key (hashed the same way the refresher keys it).
pub fn reading_for_key(key: &str) -> Option<Arc<Usage>> {
    reading_for(&crate::usage_probe::credential_id(key))
}

/// How long this key is still blocked by an exhausted window, if it is.
///
/// The caller uses it to leave the account out of the pool; it is not a
/// cooldown and writes nothing. An exhausted window without a usable reset
/// yields a short default rather than an unbounded block.
pub fn exhausted_wait_ms(key: &str, now: u128) -> Option<u128> {
    let reading = reading_for_key(key)?;
    if !reading.fresh(now) {
        return None;
    }
    let window = reading.exhausted_window()?;
    Some(match window.resets_at_ms {
        // A reset far behind "now" is not a deadline that just passed: the
        // upstream sends milliseconds, so this means the units changed. Read as
        // an expiry it would silently disable the check, so it is reported and
        // handled as unknown instead.
        Some(reset) if reset < now.saturating_sub(STALE_RESET_MS) => {
            tracing::warn!(reset, now, "quota reset looks stale; treating it as unknown");
            DEFAULT_GATE_MS
        }
        // Past its reset the window is no longer evidence: the next refresh
        // will tell the truth, and blocking on a spent deadline would only
        // park a healthy account.
        Some(reset) if reset <= now => return None,
        Some(reset) => reset - now,
        // Exhausted with no deadline: a short block, not an unbounded one.
        None => DEFAULT_GATE_MS,
    })
}

fn shared() -> &'static RwLock<Option<Arc<Usage>>> {
    static SHARED: OnceLock<RwLock<Option<Arc<Usage>>>> = OnceLock::new();
    SHARED.get_or_init(|| RwLock::new(None))
}

/// Readings per *credential*, keyed by [`crate::usage_probe::credential_id`].
///
/// A subscription belongs to a key, not to a provider id: the same key
/// registered under two provider names reports one quota. The dashboard groups
/// by this id so those registrations collapse into a single row, and one
/// upstream request per key is enough.
fn per_credential() -> &'static RwLock<std::collections::BTreeMap<String, Arc<Usage>>> {
    static PER_CREDENTIAL: OnceLock<RwLock<std::collections::BTreeMap<String, Arc<Usage>>>> =
        OnceLock::new();
    PER_CREDENTIAL.get_or_init(|| RwLock::new(std::collections::BTreeMap::new()))
}

/// Record a reading against the credential that produced it.
pub fn install_for(credential: &str, mut usage: Usage) {
    if usage.fetched_at_ms == 0 {
        usage.fetched_at_ms = now_ms();
    }
    let usage = Arc::new(usage);
    per_credential()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(credential.to_string(), usage);
}

/// Every credential reading taken so far, in stable key order.
pub fn snapshot_all() -> std::collections::BTreeMap<String, Arc<Usage>> {
    per_credential()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// The reading for one credential, if any.
pub fn snapshot_for(credential: &str) -> Option<Arc<Usage>> {
    per_credential()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(credential)
        .cloned()
}

/// Forget every per-credential reading (tests, re-keying).
pub fn clear_per_credential() {
    per_credential()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Current reading, if one was ever taken.
pub fn snapshot() -> Option<Arc<Usage>> {
    shared().read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Install a reading (also used by tests and the manual refresh endpoint).
pub fn install(mut usage: Usage) {
    if usage.fetched_at_ms == 0 {
        usage.fetched_at_ms = now_ms();
    }
    *shared().write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(usage));
}

/// Forget the reading (tests, and a manual reset after re-keying).
pub fn clear() {
    *shared().write().unwrap_or_else(|e| e.into_inner()) = None;
    clear_per_credential();
}

/// Serializes the tests that install the process-wide reading.
///
/// Shared across modules: the routing gate in `chat_core` reads the same
/// snapshot, so its tests must not race this module's own.
#[cfg(test)]
pub(crate) fn serial_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Build the usage URL from a provider base (`https://opencode.ai/zen/go/v1`).
pub fn usage_url(base: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), USAGE_PATHS[0])
}

fn parse_window(value: &Value) -> Option<Window> {
    let object = value.as_object()?;
    let status = object
        .get("status")
        .and_then(|s| s.as_str())
        .unwrap_or("ok")
        .to_string();
    let used_percent = object
        .get("percent")
        .or_else(|| object.get("usedPercent"))
        .or_else(|| object.get("used_percent"))
        .and_then(|p| p.as_f64())
        .unwrap_or(0.0)
        .clamp(0.0, 100.0);
    let resets_at_ms = object
        .get("resetsAt")
        .or_else(|| object.get("resets_at"))
        .and_then(|v| v.as_str())
        .and_then(parse_iso_ms)
        .or_else(|| {
            // Relative fallbacks used by some clients.
            object
                .get("resetInSec")
                .or_else(|| object.get("resetsInSeconds"))
                .or_else(|| object.get("reset_in_sec"))
                .and_then(|v| v.as_f64())
                .map(|secs| now_ms().saturating_add((secs.max(0.0) * 1000.0) as u128))
        });
    Some(Window { status, used_percent, resets_at_ms })
}

/// Parse the `usage` envelope; `None` when the payload carries no window at all.
pub fn parse_usage(provider: &str, url: &str, body: &Value) -> Option<Usage> {
    let usage = body.get("usage").unwrap_or(body);
    let rolling = usage.get("rolling").and_then(parse_window);
    let weekly = usage.get("weekly").and_then(parse_window);
    let monthly = usage.get("monthly").and_then(parse_window);
    if rolling.is_none() && weekly.is_none() && monthly.is_none() {
        return None;
    }
    Some(Usage {
        provider: provider.to_string(),
        url: url.to_string(),
        fetched_at_ms: now_ms(),
        error: String::new(),
        balance: None,
        currency: None,
        rolling,
        weekly,
        monthly,
    })
}

/// Parse a balance-style payload into a [`Usage`].
///
/// Vendors disagree on both the shape and the field names, so this accepts the
/// documented spellings rather than one exact path:
///
///  * OpenRouter `{"data":{"total_credits":10,"total_usage":9.57}}` → difference
///  * DeepSeek  `{"balance_infos":[{"total_balance":"12.34","currency":"CNY"}]}`
///  * Moonshot  `{"data":{"available_balance":12.34}}`
///  * SiliconFlow `{"data":{"balance":"12.34"}}`
///
/// A payload that yields no number returns `None`, so an unexpected vendor page
/// (an HTML error, a schema change) surfaces as "not fetched" instead of `0`.
pub fn parse_balance(provider: &str, url: &str, body: &Value) -> Option<Usage> {
    let num = |v: Option<&Value>| -> Option<f64> {
        match v? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
    };
    let data = body.get("data").unwrap_or(body);

    // Money left: try explicit balances first.
    let direct = num(data.get("balance"))
        .or_else(|| num(data.get("available_balance")))
        .or_else(|| num(data.get("total_balance")))
        .or_else(|| num(body.get("balance")))
        .or_else(|| {
            // DeepSeek keeps balances in an array of currency entries.
            body.get("balance_infos")
                .and_then(|b| b.as_array())
                .and_then(|a| a.iter().find_map(|e| num(e.get("total_balance"))))
        });

    // Grant minus spend (OpenRouter).
    let granted = num(data.get("total_credits"));
    let spent = num(data.get("total_usage"));
    let from_grant = match (granted, spent) {
        (Some(g), Some(s)) => Some(g - s),
        _ => None,
    };

    let balance = direct.or(from_grant)?;
    let currency = body
        .get("balance_infos")
        .and_then(|b| b.as_array())
        .and_then(|a| a.first())
        .and_then(|e| e.get("currency"))
        .and_then(|c| c.as_str())
        .map(str::to_string)
        .or_else(|| data.get("currency").and_then(|c| c.as_str()).map(str::to_string))
        .or_else(|| {
            // OpenRouter credits are USD by definition.
            (granted.is_some() || spent.is_some()).then(|| "USD".to_string())
        });

    Some(Usage {
        provider: provider.to_string(),
        url: url.to_string(),
        fetched_at_ms: now_ms(),
        error: String::new(),
        balance: Some(balance),
        currency,
        rolling: None,
        weekly: None,
        monthly: None,
    })
}

/// GET builder carrying the official CLI identity for Command Code routes.
fn command_code_request(
    client: &reqwest::Client,
    url: &str,
    key: &str,
) -> reqwest::RequestBuilder {
    let mut request = client
        .get(url)
        .header("authorization", format!("Bearer {key}"))
        .header("accept", "application/json");
    for (name, value) in crate::command_code::IDENTITY_HEADERS {
        request = request.header(name, value);
    }
    request
}

/// Fetch usage for an arbitrary probe target (windowed or balance).
///
/// The OpenCode path keeps its dedicated request (the lane is
/// fingerprint-sensitive); everything else goes through this generic form.
pub async fn fetch_probe(
    client: &reqwest::Client,
    probe: &dyn crate::usage_probe::UsageProbe,
    provider: &str,
    base: &str,
    key: &str,
) -> Result<Usage, String> {
    let url = probe.usage_url(base);
    let request = if provider == "command-code" {
        command_code_request(client, &url, key)
    } else {
        client
            .get(&url)
            .header("authorization", format!("Bearer {key}"))
            .header("accept", "application/json")
            .header("user-agent", "omniroute-rust")
    };
    let response = request
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(format!(
            "usage endpoint returned HTTP {status}: {}",
            text.chars().take(200).collect::<String>()
        ));
    }
    let body: Value = serde_json::from_str(&text).map_err(|e| format!("invalid JSON: {e}"))?;
    match probe.shape() {
        crate::usage_probe::UsageShape::Windowed => {
            let parsed = if provider == "command-code" {
                let mut usage = parse_command_code_credits(&url, &body);
                if let Some(usage) = usage.as_mut() {
                    // The credits payload has no monthly window, only what is
                    // left; the period spend comes from the summary endpoint.
                    // Together they give the same used/cap picture the other
                    // providers report directly.
                    let monthly_pool = body
                        .get("credits")
                        .and_then(|c| c.get("monthlyCredits"))
                        .and_then(Value::as_f64);
                    usage.monthly = command_code_monthly(client, base, key, monthly_pool).await;
                }
                usage
            } else {
                parse_usage(provider, &url, &body)
            };
            parsed.ok_or_else(|| "usage payload carried no window".to_string())
        }
        crate::usage_probe::UsageShape::Balance => {
            parse_balance(provider, &url, &body).ok_or_else(|| "payload carried no balance".to_string())
        }
    }
}

/// Minimal RFC 3339 → epoch ms (the upstream always sends `...Z`).
pub fn parse_iso_ms(value: &str) -> Option<u128> {
    let bytes = value.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[10] != b'T' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| value.get(range)?.parse::<i64>().ok();
    let year = num(0..4)?;
    let month = num(5..7)?;
    let day = num(8..10)?;
    let hour = num(11..13)?;
    let minute = num(14..16)?;
    let second = num(17..19)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // days since epoch (civil-from-days, Howard Hinnant's algorithm)
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds = days * 86_400 + hour * 3_600 + minute * 60 + second;
    Some((seconds.max(0) as u128) * 1000)
}

/// GET the usage endpoint with a bearer key.
pub async fn fetch(client: &reqwest::Client, provider: &str, base: &str, key: &str) -> Result<Usage, String> {
    let url = usage_url(base);
    let response = client
        .get(&url)
        .header("authorization", format!("Bearer {key}"))
        .header("accept", "application/json")
        .header("user-agent", crate::opencode_free::OFFICIAL_USER_AGENT)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        // 401/403 mean "no subscription for this key" — a neutral state, not a
        // gateway error (parity with `dsh-cost-meter`'s soft handling).
        return Err(format!("usage endpoint returned HTTP {status}: {}", text.chars().take(200).collect::<String>()));
    }
    let body: Value = serde_json::from_str(&text).map_err(|e| format!("invalid JSON: {e}"))?;
    parse_usage(provider, &url, &body).ok_or_else(|| "usage payload carried no window".to_string())
}

/// The monthly window, reconstructed from the period spend and what is left.
///
/// Neither number alone is the window: the summary reports credits consumed in
/// the billing period and the credits payload reports what is left of the
/// monthly pool, so their sum is the period's ceiling. Only the monthly pool
/// counts -- purchased and free credits are separate pools and would make the
/// window look larger than it is. Best effort: any failure just leaves the
/// window out rather than failing the whole reading.
async fn command_code_monthly(
    client: &reqwest::Client,
    base: &str,
    key: &str,
    remaining: Option<f64>,
) -> Option<Window> {
    let remaining = remaining?;
    let url = format!("{}/alpha/usage/summary", command_code_origin(base));
    let response = command_code_request(client, &url, key)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response.json().await.ok()?;
    let spent = body.get("totalMonthlyCredits").and_then(Value::as_f64)?;
    let cap = spent + remaining;
    if cap <= 0.0 {
        return None;
    }
    let used_percent = ((spent / cap) * 100.0).clamp(0.0, 100.0);
    Some(Window {
        status: if used_percent >= 100.0 { "rate-limited".into() } else { "ok".into() },
        used_percent,
        // The period end is the window's real reset: without it an exhausted
        // month would only block for the short default and be retried every
        // couple of minutes until the next refresh.
        resets_at_ms: command_code_period_end(client, base, key).await,
    })
}

/// End of the current billing period, when the subscription reports one.
async fn command_code_period_end(
    client: &reqwest::Client,
    base: &str,
    key: &str,
) -> Option<u128> {
    let url = format!("{}/alpha/billing/subscriptions", command_code_origin(base));
    let response = command_code_request(client, &url, key)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: Value = response.json().await.ok()?;
    let end = body.get("data")?.get("currentPeriodEnd")?.as_str()?;
    parse_iso_ms(end)
}

/// The host root of a Command Code base URL (`.../provider/v1` → `...`).
pub fn command_code_origin(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    let without_scheme = trimmed.split_once("://");
    match without_scheme {
        Some((scheme, rest)) => {
            let host = rest.split('/').next().unwrap_or(rest);
            format!("{scheme}://{host}")
        }
        None => trimmed.split('/').next().unwrap_or(trimmed).to_string(),
    }
}

/// Map `/alpha/billing/credits` onto the shared shape.
fn parse_command_code_credits(url: &str, body: &Value) -> Option<Usage> {
    let limits = body.get("windowLimits");
    let window = |name: &str| -> Option<Window> {
        let w = limits?.get(name)?;
        let used = w.get("used").and_then(Value::as_f64)?;
        let declared_exceeded = w.get("exceeded").and_then(Value::as_bool).unwrap_or(false);
        // An unknown cap is not a known-empty window: reporting 0% would make an
        // exhausted window look idle and could let it win as the widest reading.
        // Full is the safe reading when the upstream already says exceeded.
        let used_percent = match w.get("cap").and_then(Value::as_f64).filter(|c| *c > 0.0) {
            Some(cap) => ((used / cap) * 100.0).clamp(0.0, 100.0),
            None if declared_exceeded => 100.0,
            None => return None,
        };
        let exceeded = declared_exceeded || used_percent >= 100.0;
        Some(Window {
            status: if exceeded { "rate-limited".into() } else { "ok".into() },
            used_percent,
            // Milliseconds, as the upstream sends it.
            resets_at_ms: w.get("resetAt").and_then(Value::as_u64).map(u128::from),
        })
    };
    let rolling = window("fiveHour");
    let weekly = window("weekly");
    if rolling.is_none() && weekly.is_none() {
        return None;
    }
    // The live payload splits the pool into these three (verified against the
    // endpoint); anything else is a shape change, so it simply yields no balance.
    let credits = body.get("credits");
    let balance = credits.and_then(|c| {
        let parts = ["monthlyCredits", "purchasedCredits", "freeCredits"]
            .iter()
            .filter_map(|k| c.get(*k).and_then(Value::as_f64))
            .collect::<Vec<_>>();
        (!parts.is_empty()).then(|| parts.iter().sum())
    });
    Some(Usage {
        provider: "command-code".into(),
        url: url.to_string(),
        fetched_at_ms: now_ms(),
        error: String::new(),
        balance,
        currency: balance.map(|_| "USD".to_string()),
        rolling,
        weekly,
        monthly: None,
    })
}

/// One refresh round for `opencode-go`; records the reading or the error.
pub async fn refresh(client: &reqwest::Client, provider: &str, base: &str, key: Option<String>) -> Result<Usage, String> {
    let Some(key) = key.filter(|k| !k.trim().is_empty()) else {
        let error = "no credential for the subscription tier".to_string();
        install(Usage {
            provider: provider.to_string(),
            url: usage_url(base),
            fetched_at_ms: now_ms(),
            error: error.clone(),
            ..Default::default()
        });
        return Err(error);
    };
    match fetch(client, provider, base, &key).await {
        Ok(usage) => {
            install(usage.clone());
            Ok(usage)
        }
        Err(error) => {
            install(Usage {
                provider: provider.to_string(),
                url: usage_url(base),
                fetched_at_ms: now_ms(),
                error: error.clone(),
                ..Default::default()
            });
            Err(error)
        }
    }
}

/// Routing gate: when a fresh reading shows an exhausted window, hand back the
/// instant the gate should lift (the window reset, bounded). `None` means
/// "no quota evidence — dispatch normally", which is also what a stale reading
/// returns, so a broken probe can never black-hole a provider.
pub fn gate_until_ms(now: u128) -> Option<u128> {
    let usage = snapshot()?;
    if !usage.fresh(now) {
        return None;
    }
    let window = usage.exhausted_window()?;
    let until = window
        .resets_at_ms
        .filter(|reset| *reset > now)
        .unwrap_or_else(|| now.saturating_add(DEFAULT_GATE_MS));
    Some(until.min(now.saturating_add(MAX_GATE_MS)))
}

/// Is the subscription tier currently gated by its own quota reading?
pub fn gated(now: u128) -> Option<u128> {
    gate_until_ms(now).map(|until| until.saturating_sub(now))
}

/// Whether the gate's recovery time is *known* (the window published a future
/// `resetsAt`).
///
/// The pass-1 half-open probe exists to escape cooldowns whose recovery is
/// unknown — without it one transient failure would hard-fail the whole window.
/// A published reset is the opposite case: the tier cannot serve before it, so
/// probing only burns a guaranteed 429 on every request until then. Callers use
/// this to skip such a candidate outright.
pub fn gate_has_known_reset(now: u128) -> bool {
    snapshot()
        .filter(|usage| usage.fresh(now))
        .and_then(|usage| usage.exhausted_window().and_then(|window| window.resets_at_ms))
        .is_some_and(|reset| reset > now)
}

/// Background refresher: immediate reading, then the steady cadence.
pub fn spawn_background(state: Arc<crate::state::AppState>, ttl_seconds: u64) {
    tokio::spawn(async move {
        let client = match reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!("opencode quota: http client failed: {error}");
                return;
            }
        };
        let ttl = ttl_seconds.max(60);
        loop {
            refresh_all_credentials(&state, &client).await;
            tokio::time::sleep(std::time::Duration::from_secs(ttl)).await;
        }
    });
}

/// One credential that can be asked for usage.
#[derive(Clone)]
pub struct CredentialTarget {
    /// Fingerprint (`usage_probe::credential_id`); never the raw key.
    pub credential: String,
    /// A provider id this credential is registered under (used for base URL).
    pub provider: String,
    pub key: String,
    pub base: String,
    /// `None` for the OpenCode lane (which keeps its own request shape);
    /// `Some` for every other probe.
    pub probe: Option<&'static dyn crate::usage_probe::UsageProbe>,
}

impl std::fmt::Debug for CredentialTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The probe is a trait object, so print its id rather than deriving.
        f.debug_struct("CredentialTarget")
            .field("credential", &self.credential)
            .field("provider", &self.provider)
            .field("base", &self.base)
            .field("probe", &self.probe.map(|p| p.id()))
            .finish()
    }
}

/// Every distinct credential the dashboard should report on.
///
/// Deduplicated by key: a subscription registered under several provider ids is
/// one quota and must be fetched once. Only *connected* providers are included,
/// so the dashboard never advertises a provider the operator has not set up.
pub fn credential_targets(state: &crate::state::AppState) -> Vec<CredentialTarget> {
    let mut out: Vec<CredentialTarget> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for conn in state.provider_connections.all_unmasked() {
        if !conn.enabled {
            continue;
        }
        let Some(probe) = crate::usage_probe::probe_for(&conn.provider) else {
            continue;
        };
        let _ = probe;
        let Some(key) = conn.api_key.clone().filter(|k| !k.trim().is_empty()) else {
            continue;
        };
        let credential = crate::usage_probe::credential_id(&key);
        if !seen.insert(credential.clone()) {
            continue;
        }
        let base = conn
            .base_url
            .clone()
            .filter(|b| !b.trim().is_empty())
            .or_else(|| state.base_url_for(&state.registry, &conn.provider))
            .unwrap_or_else(|| "https://opencode.ai/zen/go/v1".to_string());
        // The OpenCode lane keeps its dedicated request path (the free lane is
        // fingerprint-sensitive), so it is flagged as "no probe" here.
        let probe = (probe.id() != "opencode").then_some(probe);
        out.push(CredentialTarget {
            credential,
            provider: conn.provider.clone(),
            key,
            base,
            probe,
        });
    }

    // A single-credential deployment (env key, no managed connection) keeps the
    // previous behaviour so the routing gate still has a reading.
    if out.is_empty() {
        if let Some(key) = state
            .api_key_for("opencode-go")
            .or_else(|| std::env::var("OPENCODE_GO_API_KEY").ok())
        {
            let base = state
                .base_url_for(&state.registry, "opencode-go")
                .unwrap_or_else(|| "https://opencode.ai/zen/go/v1".to_string());
            out.push(CredentialTarget {
                credential: crate::usage_probe::credential_id(&key),
                provider: "opencode-go".to_string(),
                key,
                base,
                probe: None,
            });
        }
    }
    out
}

/// Refresh every credential, then publish the tightest reading to the
/// single-value slot the routing gate reads.
pub async fn refresh_all_credentials(
    state: &crate::state::AppState,
    client: &reqwest::Client,
) -> usize {
    let targets = credential_targets(state);
    let mut updated = 0usize;
    // Every reading of this run, so the gate can ask "is the whole provider
    // spent?" instead of trusting a single flattened value.
    let mut readings: Vec<Arc<Usage>> = Vec::new();

    for target in &targets {
        let outcome = match target.probe {
            // The OpenCode lane keeps its dedicated request and official CLI
            // user-agent; the lane is fingerprint-sensitive.
            None => fetch(client, &target.provider, &target.base, &target.key).await,
            Some(probe) => {
                fetch_probe(client, probe, &target.provider, &target.base, &target.key).await
            }
        };
        let usage = match outcome {
            Ok(usage) => usage,
            Err(error) => Usage {
                provider: target.provider.clone(),
                url: target
                    .probe
                    .map(|p| p.usage_url(&target.base))
                    .unwrap_or_else(|| usage_url(&target.base)),
                fetched_at_ms: now_ms(),
                error,
                ..Default::default()
            },
        };
        if usage.error.is_empty() {
            tracing::info!(
                provider = %target.provider,
                credential = %target.credential,
                balance = ?usage.balance,
                currency = ?usage.currency,
                "quota: rolling {:?}% weekly {:?}% monthly {:?}%",
                usage.rolling.as_ref().map(|w| w.used_percent),
                usage.weekly.as_ref().map(|w| w.used_percent),
                usage.monthly.as_ref().map(|w| w.used_percent)
            );
        } else {
            tracing::debug!(
                provider = %target.provider,
                credential = %target.credential,
                error = %usage.error,
                "opencode quota: reading failed"
            );
        }
        install_for(&target.credential, usage.clone());
        updated += 1;

        // The single-value slot drives `gated()`, which has no account
        // dimension. Keeping the *tightest* reading there made one exhausted
        // subscription stop the whole provider: the healthy siblings were never
        // tried even though each key has its own budget upstream — the same
        // mistake the account-scoped denials fix removed one layer down. Park
        // the provider only when **every** credential is out of headroom.
        let usage = Arc::new(usage);
        readings.push(usage);
    }

    if let Some(reading) = provider_gate_reading(&readings) {
        install(reading);
    }
    updated
}

/// The reading that should drive `gated()` after one refresh round.
///
/// `gated()` has no account dimension, so whatever lands in the single-value
/// slot speaks for the whole provider. Publishing the *tightest* credential made
/// one exhausted subscription stall every sibling — the healthy ones were never
/// tried even though each key has its own budget upstream. The provider is only
/// parked when **every** credential is out of headroom; otherwise a reading that
/// cannot trip the gate is published, so rotation keeps working.
fn provider_gate_reading(readings: &[Arc<Usage>]) -> Option<Usage> {
    if readings.is_empty() {
        return None;
    }
    if readings.iter().all(|reading| headroom(reading) <= 0.0) {
        // All spent: any reading describes the outage; keep the one with the
        // furthest reset so callers wait the shortest plausible time.
        return readings
            .iter()
            .max_by_key(|reading| {
                reading
                    .exhausted_window()
                    .and_then(|window| window.resets_at_ms)
                    .unwrap_or(0)
            })
            .map(|reading| (**reading).clone());
    }
    let roomiest = readings.iter().max_by(|a, b| {
        headroom(a)
            .partial_cmp(&headroom(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    })?;
    let mut healthy = (**roomiest).clone();
    healthy.error.clear();
    for window in [&mut healthy.rolling, &mut healthy.weekly, &mut healthy.monthly] {
        if let Some(window) = window.as_mut() {
            if window.exhausted() {
                // A spent window on this credential says nothing about the
                // provider: blank it instead of advertising its reset.
                window.status = "ok".to_string();
                window.used_percent = 0.0;
                window.resets_at_ms = None;
            }
        }
    }
    Some(healthy)
}

/// Smallest remaining percentage across the windows; an error or an exhausted
/// window means zero headroom.
fn headroom(usage: &Usage) -> f64 {
    if !usage.error.is_empty() {
        return 0.0;
    }
    [usage.rolling.as_ref(), usage.weekly.as_ref(), usage.monthly.as_ref()]
        .into_iter()
        .flatten()
        .map(|w| w.remaining_percent())
        .fold(f64::INFINITY, f64::min)
}

#[cfg(test)]
mod tests {
    /// Command Code's credits payload maps onto the shared window shape, and a
    /// missing field degrades instead of failing.
    #[test]
    fn command_code_credits_map_onto_the_window_shape() {
        let body: Value = serde_json::from_str(
            r#"{"credits":{"monthlyCredits":10,"purchasedCredits":2.5},
                "windowLimits":{"limited":true,
                  "fiveHour":{"used":0.5,"cap":14,"exceeded":false,"resetAt":1797561747516},
                  "weekly":{"used":35,"cap":35,"exceeded":true,"resetAt":1797600000000}}}"#,
        )
        .unwrap();
        let usage = super::parse_command_code_credits("u", &body).expect("windows present");
        assert_eq!(usage.provider, "command-code");
        assert_eq!(usage.balance, Some(12.5));
        let rolling = usage.rolling.clone().unwrap();
        assert!((rolling.used_percent - 3.571).abs() < 0.01, "{rolling:?}");
        assert_eq!(rolling.resets_at_ms, Some(1797561747516));
        assert!(!rolling.exhausted());
        let weekly = usage.weekly.clone().unwrap();
        assert!(weekly.exhausted(), "a full window is exhausted");
        assert_eq!(weekly.used_percent, 100.0, "over-cap usage is clamped");

        // No windows at all: nothing to report.
        let empty: Value = serde_json::from_str(r#"{"credits":{"monthlyCredits":1}}"#).unwrap();
        assert!(super::parse_command_code_credits("u", &empty).is_none());

        // A window without a cap is not reported as empty: the percentage would
        // be invented. Only a declared `exceeded` still yields a reading.
        let no_cap: Value =
            serde_json::from_str(r#"{"windowLimits":{"fiveHour":{"used":2}}}"#).unwrap();
        assert!(super::parse_command_code_credits("u", &no_cap).is_none());
        let no_cap_exceeded: Value = serde_json::from_str(
            r#"{"windowLimits":{"fiveHour":{"used":2,"exceeded":true}}}"#,
        )
        .unwrap();
        let usage = super::parse_command_code_credits("u", &no_cap_exceeded).unwrap();
        let rolling = usage.rolling.unwrap();
        assert_eq!(rolling.used_percent, 100.0);
        assert!(rolling.exhausted());
    }

    /// An exhausted window must block that key until its own reset, and only
    /// that key: the reading is per credential.
    #[test]
    fn an_exhausted_window_blocks_only_its_own_key() {
        let _serial = serial();
        let now = super::now_ms();
        let key = "spent-key";
        let mut usage = Usage {
            provider: "command-code".into(),
            fetched_at_ms: now,
            weekly: Some(Window {
                status: "rate-limited".into(),
                used_percent: 100.0,
                resets_at_ms: Some(now + 600_000),
            }),
            ..Default::default()
        };
        super::install_for(&crate::usage_probe::credential_id(key), usage.clone());
        let wait = super::exhausted_wait_ms(key, now).expect("blocked");
        assert!((590_000..=600_000).contains(&wait), "{wait}");

        // Another key has no reading and is not blocked.
        assert!(super::exhausted_wait_ms("other-key", now).is_none());

        // Past the reset the window no longer blocks.
        assert!(super::exhausted_wait_ms(key, now + 600_001).is_none());

        // A stale reading is ignored entirely.
        usage.fetched_at_ms = now - super::FRESH_MS - 1;
        super::install_for(&crate::usage_probe::credential_id(key), usage);
        assert!(super::exhausted_wait_ms(key, now).is_none());

        // A reset that is far behind "now" means the upstream switched units;
        // it must not silently disable the check, so it falls back to a short
        // block instead of being read as a past deadline.
        let seconds_instead_of_ms = Usage {
            provider: "command-code".into(),
            fetched_at_ms: now,
            weekly: Some(Window {
                status: "rate-limited".into(),
                used_percent: 100.0,
                // Seconds where milliseconds are expected: ~1970.
                resets_at_ms: Some(now / 1000),
            }),
            ..Default::default()
        };
        super::install_for(
            &crate::usage_probe::credential_id(key),
            seconds_instead_of_ms,
        );
        assert_eq!(super::exhausted_wait_ms(key, now), Some(super::DEFAULT_GATE_MS));
    }

    /// The production path is `fetch_probe`, not `fetch`: a probe registration
    /// alone is not enough, the payload must be parsed there too.
    #[tokio::test]
    async fn fetch_probe_parses_command_code_credits() {
        use axum::{routing::get, Router};

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let record = {
            let seen = seen.clone();
            move |headers: axum::http::HeaderMap| {
                let seen = seen.clone();
                async move {
                    let value = |name: &str| {
                        headers
                            .get(name)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string()
                    };
                    seen.lock()
                        .unwrap()
                        .push((value("user-agent"), value("x-command-code-version")));
                }
            }
        };
        let record_credits = record.clone();
        let record_summary = record.clone();
        let record_subscriptions = record;
        let app = Router::new()
            .route(
                "/alpha/billing/credits",
                get(move |headers: axum::http::HeaderMap| {
                    let record = record_credits.clone();
                    async move {
                        record(headers).await;
                        axum::Json(serde_json::json!({
                            // A purchased pool too: the monthly window must use
                            // the monthly pool alone, not the summed balance.
                            "credits": {"monthlyCredits": 30, "purchasedCredits": 20},
                            "windowLimits": {"fiveHour": {"used": 7, "cap": 14, "exceeded": false}}
                        }))
                    }
                }),
            )
            .route(
                "/alpha/usage/summary",
                get(move |headers: axum::http::HeaderMap| {
                    let record = record_summary.clone();
                    async move {
                        record(headers).await;
                        axum::Json(serde_json::json!({"totalMonthlyCredits": 10}))
                    }
                }),
            )
            .route(
                "/alpha/billing/subscriptions",
                get(move |headers: axum::http::HeaderMap| {
                    let record = record_subscriptions.clone();
                    async move {
                        record(headers).await;
                        axum::Json(serde_json::json!({
                            "data": {"currentPeriodEnd": "2027-01-11T12:00:00.000Z"}
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/provider/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let probe = crate::usage_probe::probe_for("command-code").expect("probe registered");
        let usage = super::fetch_probe(&client, probe, "command-code", &base, "k")
            .await
            .expect("credits payload parses");
        assert_eq!(usage.provider, "command-code");
        assert_eq!(usage.balance, Some(50.0), "the balance still sums every pool");
        assert!((usage.rolling.unwrap().used_percent - 50.0).abs() < 0.01);
        // 10 spent of a 10 + 30 period: a quarter used. Summing in the
        // purchased pool would give 10/60 instead.
        let monthly = usage.monthly.expect("monthly window reconstructed");
        assert!((monthly.used_percent - 25.0).abs() < 0.01, "{monthly:?}");
        // A literal expectation, so a change in the ISO parsing cannot hide
        // behind comparing the parser with itself.
        assert_eq!(
            monthly.resets_at_ms,
            Some(1_799_668_800_000),
            "the period end is the window's reset"
        );
        let identities = seen.lock().unwrap().clone();
        assert_eq!(
            identities.len(),
            3,
            "credits, summary and subscriptions must all carry the identity: {identities:?}"
        );
        assert!(
            identities
                .iter()
                .all(|(ua, version)| ua == "cli" && version == "1.100.3"),
            "{identities:?}"
        );
    }

    #[tokio::test]
    async fn opencode_quota_fetch_uses_the_official_cli_user_agent() {
        use axum::{routing::get, Router};

        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let app = Router::new().route(
            "/usage",
            get({
                let seen = seen.clone();
                move |headers: axum::http::HeaderMap| {
                    let seen = seen.clone();
                    async move {
                        *seen.lock().unwrap() = headers
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        axum::Json(serde_json::json!({"usage": {"rolling": {"percent": 5}}}))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let usage = super::fetch(&client, "opencode-go", &base, "k")
            .await
            .expect("usage payload parses");
        assert_eq!(usage.rolling.unwrap().used_percent, 5.0);
        assert_eq!(
            *seen.lock().unwrap(),
            crate::opencode_free::OFFICIAL_USER_AGENT
        );
        assert_eq!(crate::opencode_free::OFFICIAL_USER_AGENT, "opencode/latest/2.6.7/cli");
    }

    /// A failing summary endpoint must cost only the monthly window: the rest
    /// of the reading still lands.
    #[tokio::test]
    async fn a_failed_summary_only_drops_the_monthly_window() {
        use axum::{routing::get, Router};

        let app = Router::new()
            .route(
                "/alpha/billing/credits",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "credits": {"monthlyCredits": 30},
                        "windowLimits": {"fiveHour": {"used": 7, "cap": 14, "exceeded": false}}
                    }))
                }),
            )
            .route(
                "/alpha/usage/summary",
                get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/provider/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let probe = crate::usage_probe::probe_for("command-code").expect("probe registered");
        let usage = super::fetch_probe(&client, probe, "command-code", &base, "k")
            .await
            .expect("the credits reading still parses");
        assert!(usage.monthly.is_none());
        assert_eq!(usage.balance, Some(30.0));
        assert!((usage.rolling.unwrap().used_percent - 50.0).abs() < 0.01);
    }

    /// The `/alpha` surface hangs off the host root, not the provider path.
    #[test]
    fn command_code_origin_drops_the_provider_path() {
        assert_eq!(
            super::command_code_origin("https://api.commandcode.ai/provider/v1"),
            "https://api.commandcode.ai"
        );
        assert_eq!(
            super::command_code_origin("https://api.commandcode.ai/provider/v1/"),
            "https://api.commandcode.ai"
        );
        assert_eq!(
            super::command_code_origin("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
    }

    /// Serializes the tests that touch the process-wide quota reading: the
    /// module keeps one global snapshot and the suite runs in parallel, so two
    /// tests installing different readings used to make `gate_until_ms`
    /// assertions flaky. The routing-gate tests in `chat_core` share the same
    /// guard because they install the same snapshot.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        super::serial_test_guard()
    }

    use super::*;

    fn reading(percent: f64, status: &str, reset_at: Option<u128>) -> Arc<Usage> {
        Arc::new(Usage {
            provider: "opencode-go".into(),
            url: String::new(),
            fetched_at_ms: now_ms(),
            error: String::new(),
            balance: None,
            currency: None,
            rolling: Some(Window {
                status: status.to_string(),
                used_percent: percent,
                resets_at_ms: reset_at,
            }),
            weekly: None,
            monthly: None,
        })
    }

    /// One spent subscription must not stall the provider: every key has its own
    /// budget, so the gate may only close when all of them are out.
    #[test]
    fn a_single_exhausted_credential_does_not_gate_the_provider() {
        let readings = vec![
            reading(100.0, "rate-limited", Some(9_000_000_000_000)),
            reading(12.0, "ok", None),
            reading(40.0, "ok", None),
            reading(7.0, "ok", None),
        ];
        let published = provider_gate_reading(&readings).expect("a reading");
        assert_eq!(
            published.exhausted_window(),
            None,
            "healthy siblings keep the provider usable"
        );
        assert_eq!(published.rolling.as_ref().unwrap().used_percent, 7.0);
    }

    #[test]
    fn the_provider_is_gated_only_when_every_credential_is_spent() {
        let readings = vec![
            reading(100.0, "rate-limited", Some(9_000_000_000_000)),
            reading(100.0, "rate-limited", Some(9_000_000_000_000)),
        ];
        let published = provider_gate_reading(&readings).expect("a reading");
        assert!(
            published.exhausted_window().is_some(),
            "all credentials spent must close the gate"
        );
    }

    #[test]
    fn a_refresh_with_no_readings_publishes_nothing() {
        assert!(provider_gate_reading(&[]).is_none());
    }

    #[test]
    fn parses_the_documented_payload() {
        let body: Value = serde_json::from_str(
            r#"{"usage":{
                "rolling":{"status":"ok","percent":12.5,"resetsAt":"2026-10-16T12:00:00.000Z"},
                "weekly":{"status":"ok","percent":40.0,"resetsAt":"2026-10-20T00:00:00.000Z"},
                "monthly":{"status":"rate-limited","percent":100.0,"resetsAt":"2026-11-01T00:00:00.000Z"}}}"#,
        )
        .unwrap();
        let usage = parse_usage("opencode-go", "https://opencode.ai/zen/go/v1/usage", &body).unwrap();
        assert_eq!(usage.rolling.as_ref().unwrap().used_percent, 12.5);
        assert_eq!(usage.rolling.as_ref().unwrap().remaining_percent(), 87.5);
        assert!(usage.monthly.as_ref().unwrap().exhausted());
        assert!(usage.exhausted_window().is_some());
        assert!(usage.rolling.as_ref().unwrap().resets_at_ms.is_some());
    }

    #[test]
    fn relative_reset_spellings_are_accepted() {
        let body: Value = serde_json::from_str(
            r#"{"usage":{"rolling":{"percent":5,"resetInSec":600},"weekly":{"percent":0}}}"#,
        )
        .unwrap();
        let usage = parse_usage("opencode-go", "u", &body).unwrap();
        let reset = usage.rolling.as_ref().unwrap().resets_at_ms.unwrap();
        assert!(reset > now_ms());
    }

    #[test]
    fn a_window_without_a_window_is_not_a_reading() {
        assert!(parse_usage("opencode-go", "u", &serde_json::json!({"usage":{}})).is_none());
        assert!(parse_usage("opencode-go", "u", &serde_json::json!({})).is_none());
    }

    #[test]
    fn iso_timestamps_round_trip() {
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso_ms("2026-10-16T12:00:00.000Z"), Some(1_792_152_000_000));
        assert_eq!(parse_iso_ms("not-a-date"), None);
    }

    #[test]
    fn gate_only_fires_on_a_fresh_exhausted_reading() {
        let _guard = serial();
        let now = now_ms();
        install(Usage {
            provider: "opencode-go".into(),
            url: "u".into(),
            fetched_at_ms: now,
            monthly: Some(Window { status: "ok".into(), used_percent: 10.0, resets_at_ms: None }),
            ..Default::default()
        });
        assert_eq!(gate_until_ms(now), None, "a healthy reading must not gate");

        install(Usage {
            provider: "opencode-go".into(),
            url: "u".into(),
            fetched_at_ms: now,
            monthly: Some(Window {
                status: "rate-limited".into(),
                used_percent: 100.0,
                resets_at_ms: Some(now + 3_600_000),
            }),
            ..Default::default()
        });
        assert_eq!(gate_until_ms(now), Some(now + 3_600_000));

        // A stale reading never gates: a broken probe must not black-hole the provider.
        assert_eq!(gate_until_ms(now + FRESH_MS + 1), None);
    }

    #[test]
    fn a_published_reset_is_a_known_recovery_point() {
        let _guard = serial();
        let now = now_ms();
        install(Usage {
            provider: "opencode-go".into(),
            url: "u".into(),
            fetched_at_ms: now,
            rolling: Some(Window {
                status: "rate-limited".into(),
                used_percent: 100.0,
                resets_at_ms: Some(now + 3_600_000),
            }),
            ..Default::default()
        });
        assert!(gate_has_known_reset(now), "a future resetsAt is a known recovery");
        assert_eq!(gate_until_ms(now), Some(now + 3_600_000));

        // No reset time → the gate still applies but probing must stay allowed.
        install(Usage {
            provider: "opencode-go".into(),
            url: "u".into(),
            fetched_at_ms: now,
            rolling: Some(Window { status: "rate-limited".into(), used_percent: 100.0, resets_at_ms: None }),
            ..Default::default()
        });
        assert!(gate_until_ms(now).is_some());
        assert!(!gate_has_known_reset(now));

        // A reset already in the past is not a gate at all.
        install(Usage {
            provider: "opencode-go".into(),
            url: "u".into(),
            fetched_at_ms: now,
            rolling: Some(Window {
                status: "rate-limited".into(),
                used_percent: 100.0,
                resets_at_ms: Some(now - 1),
            }),
            ..Default::default()
        });
        install(Usage { fetched_at_ms: now, ..Default::default() });
        assert!(!gate_has_known_reset(now));
    }

    #[test]
    fn gate_is_bounded_when_the_reset_is_far_out() {
        let _guard = serial();
        let now = now_ms();
        install(Usage {
            provider: "opencode-go".into(),
            url: "u".into(),
            fetched_at_ms: now,
            rolling: Some(Window {
                status: "rate-limited".into(),
                used_percent: 100.0,
                resets_at_ms: Some(now + 10 * 3_600_000),
            }),
            ..Default::default()
        });
        assert_eq!(gate_until_ms(now), Some(now + MAX_GATE_MS));
    }

    /// A subscription belongs to a key, not to a provider id: the same key
    /// registered under two providers is one quota and must be fetched once.
    #[test]
    fn one_key_registered_twice_yields_one_credential_target() {
        use crate::server::providers_admin::ProviderConnection;
        let dir = tempfile::tempdir().unwrap();
        let state = crate::state::AppState::for_tests(Vec::new(), Some(dir.path().to_path_buf()));
        for (id, provider, name) in [
            ("c1", "opencode-go", "go1"),
            ("c2", "opencode-zen", "zen1"),
            ("c3", "opencode-go", "go2"),
        ] {
            let key = if id == "c3" { "key-second" } else { "key-shared" };
            state.provider_connections.upsert(ProviderConnection {
                oauth: Default::default(),
                id: id.into(),
                provider: provider.into(),
                name: name.into(),
                api_key: Some(key.into()),
                base_url: None,
                api_type: None,
                proxy_url: None,
                model_list: Vec::new(),
                synced_models: Vec::new(),
                model_metadata: std::collections::HashMap::new(),
                synced_at_ms: 0,
                hidden_models: Vec::new(),
                enabled: true,
                created_at_ms: 0,
            });
        }
        let targets = credential_targets(&state);
        assert_eq!(targets.len(), 2, "two distinct keys → two targets, saw {targets:?}", );
        let creds: std::collections::HashSet<&String> =
            targets.iter().map(|t| &t.credential).collect();
        assert_eq!(creds.len(), 2);
    }

    /// A provider with no usage endpoint must not be asked, and must not appear.
    #[test]
    fn providers_without_a_probe_are_not_targets() {
        use crate::server::providers_admin::ProviderConnection;
        let dir = tempfile::tempdir().unwrap();
        let state = crate::state::AppState::for_tests(Vec::new(), Some(dir.path().to_path_buf()));
        state.provider_connections.upsert(ProviderConnection {
            oauth: Default::default(),
            id: "x".into(),
            provider: "openai-compatible-plain".into(),
            name: "plain".into(),
            api_key: Some("sk-plain".into()),
            base_url: Some("http://127.0.0.1:1/v1".into()),
            api_type: None,
            proxy_url: None,
            model_list: Vec::new(),
            synced_models: Vec::new(),
            model_metadata: std::collections::HashMap::new(),
            synced_at_ms: 0,
            hidden_models: Vec::new(),
            enabled: true,
            created_at_ms: 0,
        });
        assert!(credential_targets(&state).is_empty(), "no probe → no target");
    }

    /// Readings are stored per credential: two keys never overwrite each other.
    #[test]
    fn per_credential_readings_do_not_overwrite_each_other() {
        let _guard = serial();
        clear();
        install_for(
            "aaa",
            Usage {
                provider: "opencode-go".into(),
                url: "u".into(),
                fetched_at_ms: 1,
                error: String::new(),
                rolling: Some(Window { status: "ok".into(), used_percent: 10.0, resets_at_ms: None }),
                ..Default::default()
            },
        );
        install_for(
            "bbb",
            Usage {
                provider: "opencode-zen".into(),
                url: "u".into(),
                fetched_at_ms: 2,
                error: String::new(),
                rolling: Some(Window { status: "ok".into(), used_percent: 90.0, resets_at_ms: None }),
                ..Default::default()
            },
        );
        let all = snapshot_all();
        assert_eq!(all.len(), 2);
        assert_eq!(all["aaa"].rolling.as_ref().unwrap().used_percent, 10.0);
        assert_eq!(all["bbb"].rolling.as_ref().unwrap().used_percent, 90.0);
        assert!(snapshot_for("missing").is_none());
        clear();
    }

    /// A failed reading must not be mistaken for "zero used".
    #[test]
    fn an_error_reading_has_no_headroom() {
        let _guard = serial();
        let ok = Usage {
            rolling: Some(Window { status: "ok".into(), used_percent: 10.0, resets_at_ms: None }),
            ..Default::default()
        };
        let failed = Usage { error: "boom".into(), ..Default::default() };
        assert!(headroom(&failed) < headroom(&ok), "an error must rank as the tightest");
    }

    /// Vendors disagree on both shape and field names; each documented spelling
    /// must land on the same number.
    #[test]
    fn balance_payloads_from_every_supported_vendor_parse() {
        // OpenRouter: grant minus spend (live-checked 2026-10-27).
        let u = parse_balance(
            "openrouter",
            "u",
            &serde_json::json!({"data": {"total_credits": 10, "total_usage": 9.570476099}}),
        )
        .expect("openrouter credits");
        let bal = u.balance.expect("balance");
        assert!((bal - 0.429523901).abs() < 1e-6, "got {bal}");
        assert_eq!(u.currency.as_deref(), Some("USD"));

        // DeepSeek: balance array with a currency.
        let u = parse_balance(
            "deepseek",
            "u",
            &serde_json::json!({"balance_infos": [{"total_balance": "12.34", "currency": "CNY"}]}),
        )
        .expect("deepseek balance");
        assert_eq!(u.balance, Some(12.34));
        assert_eq!(u.currency.as_deref(), Some("CNY"));

        // Moonshot.
        let u = parse_balance(
            "moonshot",
            "u",
            &serde_json::json!({"data": {"available_balance": 5.5}}),
        )
        .expect("moonshot balance");
        assert_eq!(u.balance, Some(5.5));

        // SiliconFlow keeps the number as a string.
        let u = parse_balance(
            "siliconflow",
            "u",
            &serde_json::json!({"data": {"balance": "7.25"}}),
        )
        .expect("siliconflow balance");
        assert_eq!(u.balance, Some(7.25));
    }

    /// A payload we do not recognise must read as "no reading", never as zero:
    /// a bogus 0 would look like an exhausted account.
    #[test]
    fn an_unrecognised_payload_is_not_a_zero_balance() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({"error": {"message": "unauthorized"}}),
            serde_json::json!({"data": {"unexpected": "shape"}}),
            serde_json::json!("<html>maintenance</html>"),
        ] {
            assert!(
                parse_balance("openrouter", "u", &body).is_none(),
                "must not invent a balance from {body}"
            );
        }
    }

    /// A windowed subscription must not be reported as a balance (and vice
    /// versa) — the dashboard picks its renderer from this.
    #[test]
    fn the_two_shapes_do_not_bleed_into_each_other() {
        let windowed = serde_json::json!({"usage": {"rolling": {"status": "ok", "percent": 5}}});
        assert!(parse_balance("opencode-go", "u", &windowed).is_none());
        let balance = serde_json::json!({"data": {"total_credits": 1, "total_usage": 0}});
        assert!(parse_usage("openrouter", "u", &balance).is_none());
    }
}