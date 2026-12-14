use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Result};
use oi_kit_providers::api_client::{ApiClient, AuthMethod};
use oi_kit_providers::decision::DecisionProvider;
use oi_kit_providers::subq::{SUBQ_DEFAULT_HOST, SUBQ_DEFAULT_MODEL};
use oi_kit_providers::typesafe::{TypeSafeProvider, TYPESAFE_DEFAULT_HOST, TYPESAFE_DEFAULT_MODEL};

use crate::acp::spawn_secrets::ONEPASSWORD_SCHEME;
use crate::config::Config;

pub(crate) const DECISION_PROVIDER_KEY: &str = "GOOSE_DECISION_PROVIDER";
pub(crate) const DECISION_MODEL_KEY: &str = "GOOSE_DECISION_MODEL";
/// Points the vendor's System One API somewhere else, such as a self-hosted
/// or test deployment.
pub(crate) const DECISION_HOST_KEY: &str = "GOOSE_DECISION_HOST";
/// Records and shows what model routing and automatic effort would pick without
/// applying it, to judge the decision model before trusting it.
pub(crate) const DECISION_SUGGEST_ONLY_KEY: &str = "GOOSE_DECISION_SUGGEST_ONLY";

pub(crate) fn decisions_suggest_only(config: &Config) -> bool {
    config
        .get_param::<bool>(DECISION_SUGGEST_ONLY_KEY)
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecisionVendor {
    TypeSafe,
    Subq,
}

impl DecisionVendor {
    fn from_config(config: &Config) -> Result<Self> {
        match config
            .get_param::<String>(DECISION_PROVIDER_KEY)
            .ok()
            .as_deref()
            .map(str::trim)
        {
            None | Some("") | Some("typesafe") => Ok(Self::TypeSafe),
            Some("subq") => Ok(Self::Subq),
            Some(other) => bail!("{DECISION_PROVIDER_KEY} must be typesafe or subq, not {other}"),
        }
    }

    fn host(self) -> &'static str {
        match self {
            Self::TypeSafe => TYPESAFE_DEFAULT_HOST,
            Self::Subq => SUBQ_DEFAULT_HOST,
        }
    }

    fn default_model(self) -> &'static str {
        match self {
            Self::TypeSafe => TYPESAFE_DEFAULT_MODEL,
            Self::Subq => SUBQ_DEFAULT_MODEL,
        }
    }

    pub(crate) fn secret_key(self) -> &'static str {
        match self {
            Self::TypeSafe => "TYPESAFE_API_KEY",
            Self::Subq => "SUBQ_API_KEY",
        }
    }
}

/// The key may be an `op://` reference, kept in `config.yaml` or as the secret
/// itself; it is read from 1Password once per launch.
fn decision_api_key(config: &Config, name: &str) -> Result<String> {
    let configured = config
        .get_param::<String>(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| value.starts_with(ONEPASSWORD_SCHEME));
    let key = match configured {
        Some(reference) => reference,
        None => config.get_secret::<String>(name)?.trim().to_string(),
    };
    ensure!(!key.is_empty(), "{name} is empty");
    if key.starts_with(ONEPASSWORD_SCHEME) {
        return crate::acp::spawn_secrets::resolve(&key);
    }
    Ok(key)
}

pub(crate) struct DecisionBackend {
    pub(crate) provider: Arc<dyn DecisionProvider>,
    pub(crate) model: String,
}

/// The decision model that per-turn choices (thinking effort, model routing)
/// consult: TypeSafe Jev by default, or SubQ Snap.
pub(crate) fn decision_backend(config: &Config, timeout: Duration) -> Result<DecisionBackend> {
    let vendor = DecisionVendor::from_config(config)?;
    let key = decision_api_key(config, vendor.secret_key())?;
    let model = config
        .get_param::<String>(DECISION_MODEL_KEY)
        .ok()
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| vendor.default_model().to_string());
    let host = config
        .get_param::<String>(DECISION_HOST_KEY)
        .ok()
        .map(|host| host.trim().to_string())
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| vendor.host().to_string());
    let tls = crate::config::tls::provider_tls_config_from_config(config)?;
    let client = ApiClient::with_timeout_and_tls(host, AuthMethod::BearerToken(key), timeout, tls)?;
    Ok(DecisionBackend {
        provider: Arc::new(TypeSafeProvider::new(client)),
        model,
    })
}
