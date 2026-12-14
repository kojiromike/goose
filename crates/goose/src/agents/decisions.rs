use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Result};
use oi_kit_providers::api_client::{ApiClient, AuthMethod};
use oi_kit_providers::decision::DecisionProvider;
use oi_kit_providers::subq::{SUBQ_DEFAULT_HOST, SUBQ_DEFAULT_MODEL};
use oi_kit_providers::typesafe::{TypeSafeProvider, TYPESAFE_DEFAULT_HOST, TYPESAFE_DEFAULT_MODEL};

use crate::config::Config;

pub(crate) const DECISION_PROVIDER_KEY: &str = "GOOSE_DECISION_PROVIDER";
pub(crate) const DECISION_MODEL_KEY: &str = "GOOSE_DECISION_MODEL";
/// Points the vendor's System One API somewhere else, such as a self-hosted
/// or test deployment.
pub(crate) const DECISION_HOST_KEY: &str = "GOOSE_DECISION_HOST";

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

pub(crate) struct DecisionBackend {
    pub(crate) provider: Arc<dyn DecisionProvider>,
    pub(crate) model: String,
}

/// The decision model that per-turn choices (thinking effort, model routing)
/// consult: TypeSafe Jev by default, or SubQ Snap.
pub(crate) fn decision_backend(config: &Config, timeout: Duration) -> Result<DecisionBackend> {
    let vendor = DecisionVendor::from_config(config)?;
    let key = config
        .get_secret::<String>(vendor.secret_key())?
        .trim()
        .to_string();
    ensure!(!key.is_empty(), "{} is empty", vendor.secret_key());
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
