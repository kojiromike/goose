//! Starting a new chat on whichever Claude subscription has the most usage left.
//!
//! Each subscription has a five-hour and a seven-day allowance, and the API
//! reports how much of each is spent in `anthropic-ratelimit-unified-*` headers
//! on every reply. One one-token request per account therefore reads both. The
//! usage endpoint behind Claude Code's `/usage` is no use here: a
//! `claude setup-token` token lacks the `user:profile` scope it needs.
//!
//! Only subscriptions take part. Vertex bills per token, so it has no
//! allowance to compare and is never picked this way.

use std::collections::HashMap;
use std::process::Command;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use futures::future::join_all;
use reqwest::header::HeaderMap;
use tracing::{info, warn};

use super::llm_backend::{backend_id, load_settings, LlmBackendKind, LlmBackendSettings};
use crate::config::Config;
use oi_kit_providers::llm_backend::ANTHROPIC_API_URL;

const PROBE_MODEL: &str = "claude-haiku-4-5";
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// Several chats started together share one reading per account.
const READING_LIFETIME: Duration = Duration::from_secs(60);
const OAUTH_BETA: &str = "oauth-2025-04-20";
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
const SECURITY_CLI: &str = "/usr/bin/security";
/// A token this close to expiry may lapse before the probe lands.
const EXPIRY_MARGIN_MS: i64 = 60_000;

const FIVE_HOUR_HEADER: &str = "anthropic-ratelimit-unified-5h-utilization";
const SEVEN_DAY_HEADER: &str = "anthropic-ratelimit-unified-7d-utilization";
const STATUS_HEADER: &str = "anthropic-ratelimit-unified-status";

static READINGS: LazyLock<Mutex<HashMap<&'static str, (Instant, Usage)>>> =
    LazyLock::new(Default::default);

/// How much of one subscription's allowances is spent, each from 0 to 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Usage {
    pub five_hour: f64,
    pub seven_day: f64,
    /// The account is refusing requests until an allowance resets.
    pub limited: bool,
}

impl Usage {
    fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let header = |name: &str| headers.get(name)?.to_str().ok();
        let share = |name: &str| header(name)?.parse::<f64>().ok();
        let (five_hour, seven_day) = (share(FIVE_HOUR_HEADER), share(SEVEN_DAY_HEADER));
        if five_hour.is_none() && seven_day.is_none() {
            return None;
        }
        // A window the account has not touched since it last reset is left out
        // of the reply rather than reported as zero.
        Some(Self {
            five_hour: five_hour.unwrap_or_default(),
            seven_day: seven_day.unwrap_or_default(),
            limited: header(STATUS_HEADER) == Some("rejected"),
        })
    }

    /// What is left of the tighter allowance, which is the one a chat hits first.
    pub fn remaining(&self) -> f64 {
        if self.limited {
            return 0.0;
        }
        (1.0 - self.five_hour.max(self.seven_day)).max(0.0)
    }
}

/// The subscription a new chat on `provider_name` should start on, or `None`
/// to leave it on the saved default: picking is off, there is nothing to pick
/// between, or no account's usage could be read.
pub async fn pick_for_new_chat(provider_name: &str) -> Option<LlmBackendKind> {
    let settings = load_settings(Config::global(), provider_name);
    if !settings.pick_by_usage {
        return None;
    }
    let candidates = subscriptions(&settings);
    if candidates.len() < 2 {
        return None;
    }
    let readings = join_all(
        candidates
            .iter()
            .map(|kind| async { (*kind, read_usage(*kind, &settings).await) }),
    )
    .await;
    let chosen = choose(&readings, settings.active);
    info!(
        provider = provider_name,
        ?readings,
        chosen = chosen.map(backend_id),
        "Picked a subscription for a new chat by usage left"
    );
    chosen
}

/// The configured accounts that carry their own allowance. Anthropic routed
/// through a gateway is somebody else's account, not the login's.
fn subscriptions(settings: &LlmBackendSettings) -> Vec<LlmBackendKind> {
    let mut kinds = Vec::new();
    let gateway = settings
        .anthropic_base_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty());
    if !gateway {
        kinds.push(LlmBackendKind::Anthropic);
    }
    if matches!(settings.backend(LlmBackendKind::SecondAccount), Ok(Some(_))) {
        kinds.push(LlmBackendKind::SecondAccount);
    }
    kinds
}

/// The account with the most left. An account whose usage could not be read is
/// taken only when every account that could be read is spent, since nothing
/// says it is any fuller. A tie goes to `preferred`, the saved default.
fn choose(
    readings: &[(LlmBackendKind, Option<Usage>)],
    preferred: Option<LlmBackendKind>,
) -> Option<LlmBackendKind> {
    let mut best: Option<(LlmBackendKind, f64)> = None;
    for (kind, usage) in readings {
        let Some(remaining) = usage.map(|usage| usage.remaining()) else {
            continue;
        };
        if remaining <= 0.0 {
            continue;
        }
        let better = match best {
            None => true,
            Some((_, most)) if remaining > most => true,
            Some((_, most)) => remaining == most && Some(*kind) == preferred,
        };
        if better {
            best = Some((*kind, remaining));
        }
    }
    best.map(|(kind, _)| kind).or_else(|| {
        readings
            .iter()
            .find(|(_, usage)| usage.is_none())
            .map(|(kind, _)| *kind)
    })
}

async fn read_usage(kind: LlmBackendKind, settings: &LlmBackendSettings) -> Option<Usage> {
    let id = backend_id(kind);
    if let Some(usage) = cached(id) {
        return Some(usage);
    }
    match probe(kind, settings).await {
        Ok(usage) => {
            readings().insert(id, (Instant::now(), usage));
            Some(usage)
        }
        Err(error) => {
            warn!(
                backend = id,
                "Could not read the account's usage: {error:#}"
            );
            None
        }
    }
}

fn cached(id: &str) -> Option<Usage> {
    readings()
        .get(id)
        .filter(|(read_at, _)| read_at.elapsed() < READING_LIFETIME)
        .map(|(_, usage)| *usage)
}

fn readings() -> std::sync::MutexGuard<'static, HashMap<&'static str, (Instant, Usage)>> {
    READINGS.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn probe(kind: LlmBackendKind, settings: &LlmBackendSettings) -> Result<Usage> {
    let token_ref = settings
        .second_account
        .as_ref()
        .map(|account| account.token_ref.clone());
    let token = tokio::task::spawn_blocking(move || match kind {
        LlmBackendKind::SecondAccount => {
            super::spawn_secrets::resolve(token_ref.as_deref().unwrap_or_default())
        }
        _ => login_token(),
    })
    .await??;

    let response = reqwest::Client::new()
        .post(format!("{ANTHROPIC_API_URL}/v1/messages"))
        .timeout(PROBE_TIMEOUT)
        .bearer_auth(token)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", OAUTH_BETA)
        .json(&serde_json::json!({
            "model": PROBE_MODEL,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "."}],
        }))
        .send()
        .await?;
    // A spent account answers 429 and still reports its allowances.
    match Usage::from_headers(response.headers()) {
        Some(usage) => Ok(usage),
        None => bail!("no usage headers on a {} reply", response.status()),
    }
}

/// The access token of the login Claude Code keeps in the keychain. An expired
/// one is not refreshed here: refreshing rotates the refresh token Claude Code
/// holds, which would sign it out.
fn login_token() -> Result<String> {
    let output = Command::new(SECURITY_CLI)
        .args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"])
        .output()
        .context("Failed to run the security CLI")?;
    if !output.status.success() {
        bail!("No Claude Code login in the keychain");
    }
    let credentials: serde_json::Value = serde_json::from_slice(&output.stdout)
        .context("The Claude Code login in the keychain is not JSON")?;
    let oauth = &credentials["claudeAiOauth"];
    let expires_at = oauth["expiresAt"].as_i64().unwrap_or(i64::MAX);
    if expires_at <= now_ms() + EXPIRY_MARGIN_MS {
        bail!("The Claude Code login's access token has expired");
    }
    match oauth["accessToken"].as_str() {
        Some(token) if !token.is_empty() => Ok(token.to_string()),
        _ => bail!("The Claude Code login in the keychain has no access token"),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::llm_backend::SecondAccount;
    use reqwest::header::HeaderValue;

    fn usage(five_hour: f64, seven_day: f64) -> Option<Usage> {
        Some(Usage {
            five_hour,
            seven_day,
            limited: false,
        })
    }

    const MAIN: LlmBackendKind = LlmBackendKind::Anthropic;
    const SECOND: LlmBackendKind = LlmBackendKind::SecondAccount;

    #[test]
    fn the_account_with_more_left_wins() {
        let readings = [(MAIN, usage(0.6, 0.2)), (SECOND, usage(0.1, 0.3))];

        assert_eq!(choose(&readings, Some(MAIN)), Some(SECOND));
    }

    /// A fresh five-hour window says nothing about a nearly spent week.
    #[test]
    fn the_tighter_allowance_decides() {
        let readings = [(MAIN, usage(0.0, 0.9)), (SECOND, usage(0.5, 0.5))];

        assert_eq!(choose(&readings, None), Some(SECOND));
    }

    #[test]
    fn a_tie_stays_on_the_saved_default() {
        let readings = [(MAIN, usage(0.2, 0.0)), (SECOND, usage(0.2, 0.1))];

        assert_eq!(choose(&readings, Some(SECOND)), Some(SECOND));
        assert_eq!(choose(&readings, Some(MAIN)), Some(MAIN));
    }

    #[test]
    fn a_limited_account_is_passed_over() {
        let limited = Some(Usage {
            five_hour: 0.0,
            seven_day: 0.0,
            limited: true,
        });
        let readings = [(MAIN, limited), (SECOND, usage(0.95, 0.5))];

        assert_eq!(choose(&readings, Some(MAIN)), Some(SECOND));
    }

    #[test]
    fn an_unreadable_account_is_taken_only_once_the_rest_are_spent() {
        assert_eq!(
            choose(&[(MAIN, None), (SECOND, usage(0.4, 0.0))], Some(MAIN)),
            Some(SECOND)
        );
        assert_eq!(
            choose(&[(MAIN, None), (SECOND, usage(1.0, 0.0))], Some(SECOND)),
            Some(MAIN)
        );
    }

    #[test]
    fn nothing_readable_and_nothing_left_keeps_the_saved_default() {
        assert_eq!(
            choose(&[(MAIN, usage(1.0, 1.0)), (SECOND, usage(0.3, 1.0))], None),
            None
        );
    }

    #[test]
    fn usage_is_read_from_the_unified_rate_limit_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(FIVE_HOUR_HEADER, HeaderValue::from_static("0.25"));
        headers.insert(SEVEN_DAY_HEADER, HeaderValue::from_static("0.4"));
        headers.insert(STATUS_HEADER, HeaderValue::from_static("allowed"));

        let usage = Usage::from_headers(&headers).expect("usage");
        assert_eq!(usage, usage_of(0.25, 0.4, false));
        assert!((usage.remaining() - 0.6).abs() < 1e-9);

        headers.insert(STATUS_HEADER, HeaderValue::from_static("rejected"));
        assert_eq!(Usage::from_headers(&headers).unwrap().remaining(), 0.0);

        assert_eq!(Usage::from_headers(&HeaderMap::new()), None);
    }

    /// An account idle for five hours reports only its weekly allowance.
    #[test]
    fn a_window_missing_from_the_reply_counts_as_unused() {
        let mut headers = HeaderMap::new();
        headers.insert(SEVEN_DAY_HEADER, HeaderValue::from_static("0.99"));
        headers.insert(STATUS_HEADER, HeaderValue::from_static("allowed_warning"));

        assert_eq!(
            Usage::from_headers(&headers),
            Some(usage_of(0.0, 0.99, false))
        );
    }

    fn usage_of(five_hour: f64, seven_day: f64, limited: bool) -> Usage {
        Usage {
            five_hour,
            seven_day,
            limited,
        }
    }

    #[test]
    fn only_subscriptions_are_compared() {
        let second_account = Some(SecondAccount {
            token_ref: "op://vault/item/token".to_string(),
        });
        let settings = LlmBackendSettings {
            second_account: second_account.clone(),
            ..Default::default()
        };
        assert_eq!(subscriptions(&settings), vec![MAIN, SECOND]);

        let gateway = LlmBackendSettings {
            anthropic_base_url: Some("https://gateway.internal".to_string()),
            second_account,
            ..Default::default()
        };
        assert_eq!(subscriptions(&gateway), vec![SECOND]);

        assert_eq!(subscriptions(&LlmBackendSettings::default()), vec![MAIN]);
    }
}
