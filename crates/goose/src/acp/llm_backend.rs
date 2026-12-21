//! Client-side support for the ACP `providers/*` methods.
//!
//! An ACP agent that advertises the `providers` capability lets its client pick
//! which LLM backend the agent's API traffic reaches. claude-agent-acp maps a
//! `providers/set` onto the Claude Code routing environment, so goose can move a
//! Claude Code ACP session between the first-party Anthropic API and Vertex AI
//! without the user editing `~/.claude/settings.json` and restarting.
//!
//! The typed payloads come from `agent-client-protocol-schema`, but the
//! `agent-client-protocol` crate does not yet forward the schema's
//! `unstable_llm_providers` feature, so the JSON-RPC glue for these three
//! methods lives here. Delete [`SetProvider`], [`DisableProvider`] and
//! [`ListProviders`] once upstream ships it.

use agent_client_protocol::{JsonRpcRequest, JsonRpcResponse};
use agent_client_protocol_schema::v1::{
    DisableProviderRequest, ListProvidersRequest, ListProvidersResponse, LlmProtocol, Meta,
    ProviderId, SetProviderRequest,
};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::config::{Config, ConfigError};

pub use oi_kit_providers::llm_backend::{
    LlmBackend, LlmBackendKind, LlmBackendState, TokenAccount, VertexRouting,
};

/// The single mutually exclusive backend slot claude-agent-acp exposes.
pub const MAIN_PROVIDER_ID: &str = "main";

/// The id a backend goes by on the wire and in tool arguments.
pub fn backend_id(kind: LlmBackendKind) -> &'static str {
    match kind {
        LlmBackendKind::Anthropic => "anthropic",
        LlmBackendKind::Vertex => "vertex",
        LlmBackendKind::TokenAccount => "token_account",
    }
}

/// What the token account was called before it was renamed. Sessions and
/// config written then still carry it.
const LEGACY_TOKEN_ACCOUNT_ID: &str = "second_account";

pub fn backend_kind(id: &str) -> Option<LlmBackendKind> {
    if id == LEGACY_TOKEN_ACCOUNT_ID {
        return Some(LlmBackendKind::TokenAccount);
    }
    [
        LlmBackendKind::Anthropic,
        LlmBackendKind::Vertex,
        LlmBackendKind::TokenAccount,
    ]
    .into_iter()
    .find(|kind| backend_id(*kind) == id)
}

/// `config.yaml` key holding one [`LlmBackendSettings`] per ACP provider.
const CONFIG_KEY: &str = "acp_llm_backends";

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "providers/set", response = serde_json::Value)]
#[serde(transparent)]
pub struct SetProvider(pub SetProviderRequest);

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "providers/disable", response = serde_json::Value)]
#[serde(transparent)]
pub struct DisableProvider(pub DisableProviderRequest);

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "providers/list", response = ProvidersListed)]
#[serde(transparent)]
pub struct ListProviders(pub ListProvidersRequest);

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
#[serde(transparent)]
pub struct ProvidersListed(pub ListProvidersResponse);

pub fn set_provider_request(backend: &LlmBackend) -> SetProvider {
    let request = SetProviderRequest::new(
        ProviderId::new(MAIN_PROVIDER_ID),
        protocol(backend),
        backend.base_url(),
    );
    SetProvider(match backend {
        LlmBackend::AnthropicGateway { .. }
        | LlmBackend::TokenAccount(_)
        | LlmBackend::AnthropicToken(_) => request,
        LlmBackend::Vertex(vertex) => request.meta(vertex_meta(vertex)),
    })
}

pub fn disable_request() -> DisableProvider {
    DisableProvider(DisableProviderRequest::new(ProviderId::new(
        MAIN_PROVIDER_ID,
    )))
}

fn protocol(backend: &LlmBackend) -> LlmProtocol {
    match backend {
        LlmBackend::AnthropicGateway { .. }
        | LlmBackend::TokenAccount(_)
        | LlmBackend::AnthropicToken(_) => LlmProtocol::Anthropic,
        LlmBackend::Vertex(_) => LlmProtocol::Vertex,
    }
}

/// Vertex AI needs a project and region the standard `providers/set` payload
/// cannot carry; claude-agent-acp reads them from `_meta.claudeCode.vertex`.
fn vertex_meta(vertex: &VertexRouting) -> Meta {
    let mut claude_code = serde_json::Map::new();
    claude_code.insert(
        "vertex".to_string(),
        serde_json::json!({
            "projectId": vertex.project_id,
            "region": vertex.region,
        }),
    );
    let mut meta = Meta::new();
    meta.insert(
        "claudeCode".to_string(),
        serde_json::Value::Object(claude_code),
    );
    meta
}

/// Persisted per-provider backend selection. Routing for the backend that is
/// not active is kept so switching back is a single choice rather than a
/// re-entry of the project and region.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmBackendSettings {
    /// `None` leaves the agent on its own routing — the behaviour goose had
    /// before it spoke `providers/*` at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<LlmBackendKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vertex: Option<VertexRouting>,
    /// The Anthropic account's setup-token. When set, the Anthropic backend
    /// starts the agent with this token instead of relying on a keychain
    /// login, which expires and can be signed in as any account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic: Option<TokenAccount>,
    /// A Claude subscription reached by its setup-token, to fall back on when the Anthropic account
    /// nears its usage limit. Offered only once this is set.
    #[serde(
        default,
        alias = "second_account",
        skip_serializing_if = "Option::is_none"
    )]
    pub token_account: Option<TokenAccount>,
    /// Start each new chat that has no backend of its own on whichever Claude
    /// subscription has the most usage left, rather than on `active`. Vertex
    /// bills per token, so it is never picked this way; `active` stays the
    /// default whenever usage cannot be read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pick_by_usage: bool,
    /// Model to re-pin after a switch, per backend: a Vertex project enables
    /// models one by one, so carrying one model across a switch can strand the
    /// session on an id the new backend does not have.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub models: HashMap<String, String>,
    /// The account each Claude subscription signs in as, per backend, shown in
    /// place of its generic label. Display only: nothing routes by it. A
    /// setup-token cannot read its own profile, so it is entered by hand.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub accounts: HashMap<String, String>,
    /// A local proxy every Anthropic-bound child is started behind, so all
    /// Claude Code traffic shares one request log whichever model serves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ClaudeProxy>,
}

/// Claude Code reads its API endpoint from this variable.
pub const ANTHROPIC_BASE_URL_ENV: &str = "ANTHROPIC_BASE_URL";
/// Claude Code adds these newline-separated `Name: value` headers to every
/// API request.
pub const ANTHROPIC_CUSTOM_HEADERS_ENV: &str = "ANTHROPIC_CUSTOM_HEADERS";

/// An Anthropic-format proxy, such as LiteLLM, that a claude-acp child is
/// started pointed at.
///
/// This is not a gateway installed with `providers/set`: that makes the agent
/// blank its own credentials, which would lose the Claude subscription. A
/// child started behind the proxy keeps the login or setup-token it would
/// have used anyway, the proxy forwards that token, and the same account
/// still bills. The key named here only admits the child to the proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeProxy {
    pub base_url: String,
    /// Reference to the proxy's own key, such as an `op://` URI. It is read
    /// when a child starts, like a setup-token.
    pub key_ref: String,
    /// Header that carries the proxy key. It must not be `Authorization`,
    /// which carries the Claude account's token through to Anthropic.
    #[serde(default = "default_proxy_key_header")]
    pub key_header: String,
    /// Header that tags each request with the child's backend id, so the
    /// proxy's spend log can tell the accounts apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_header: Option<String>,
}

fn default_proxy_key_header() -> String {
    "x-litellm-api-key".to_string()
}

impl ClaudeProxy {
    fn is_configured(&self) -> bool {
        !self.base_url.trim().is_empty() && !self.key_ref.trim().is_empty()
    }

    /// Environment that starts a child behind the proxy. `key` is the
    /// resolved proxy key; `tag` is the child's backend id, when it has one.
    pub fn spawn_env(&self, key: &str, tag: Option<&str>) -> Vec<(String, String)> {
        let mut headers = vec![format!("{}: Bearer {key}", self.key_header.trim())];
        if let (Some(tag_header), Some(tag)) = (self.tag_header.as_deref(), tag) {
            headers.push(format!("{}: {tag}", tag_header.trim()));
        }
        vec![
            (
                ANTHROPIC_BASE_URL_ENV.to_string(),
                self.base_url.trim().to_string(),
            ),
            (ANTHROPIC_CUSTOM_HEADERS_ENV.to_string(), headers.join("\n")),
        ]
    }
}

impl LlmBackendSettings {
    /// The proxy a child on `backend` is started behind. Only children that
    /// reach Anthropic with a Claude login or setup-token get it: a Vertex
    /// child talks to Google and would send the proxy key there in a header,
    /// and a gateway installed over the wire replaces the base URL anyway.
    pub fn proxy_for(&self, backend: Option<&LlmBackend>) -> Option<&ClaudeProxy> {
        let proxy = self.proxy.as_ref().filter(|proxy| proxy.is_configured())?;
        match backend {
            None | Some(LlmBackend::AnthropicToken(_)) | Some(LlmBackend::TokenAccount(_)) => {
                Some(proxy)
            }
            Some(LlmBackend::Vertex(_)) | Some(LlmBackend::AnthropicGateway { .. }) => None,
        }
    }

    pub fn resolve(&self) -> Result<Option<LlmBackend>> {
        match self.active {
            Some(kind) => self.backend(kind),
            None => Ok(None),
        }
    }

    /// Routing to install for `kind`, or `None` when the answer is to install
    /// none. Selecting Anthropic normally means "use the login the agent
    /// already has", which is the absence of routing: pointing the agent's
    /// anthropic protocol at the first-party API makes it blank its own
    /// credentials and send a placeholder token, which the API rejects with
    /// 401. Only an explicit gateway URL is worth routing to, and a configured
    /// setup-token is started with rather than routed to.
    pub fn backend(&self, kind: LlmBackendKind) -> Result<Option<LlmBackend>> {
        match kind {
            LlmBackendKind::Anthropic => {
                if let Some(base_url) = self
                    .anthropic_base_url
                    .clone()
                    .filter(|base_url| !base_url.trim().is_empty())
                {
                    return Ok(Some(LlmBackend::AnthropicGateway { base_url }));
                }
                Ok(self
                    .anthropic_token()
                    .cloned()
                    .map(LlmBackend::AnthropicToken))
            }
            LlmBackendKind::Vertex => match self.vertex.clone() {
                Some(vertex)
                    if !vertex.project_id.trim().is_empty() && !vertex.region.trim().is_empty() =>
                {
                    Ok(Some(LlmBackend::Vertex(vertex)))
                }
                _ => bail!("Vertex AI is selected but its project and region are not configured"),
            },
            LlmBackendKind::TokenAccount => match self.token_account.clone() {
                Some(account) if !account.token_ref.trim().is_empty() => {
                    Ok(Some(LlmBackend::TokenAccount(account)))
                }
                _ => {
                    bail!("The token account is selected but its token reference is not configured")
                }
            },
        }
    }

    /// The Anthropic account's setup-token, when one is configured.
    pub fn anthropic_token(&self) -> Option<&TokenAccount> {
        self.anthropic
            .as_ref()
            .filter(|account| !account.token_ref.trim().is_empty())
    }

    /// Whether a model has to be chosen before this backend can be used.
    /// A Vertex project enables models one by one, so a model that works on
    /// the first-party API may simply not exist there — carrying the current
    /// one over fails the next turn with `model_not_found`.
    ///
    /// The `[1m]` context spellings do work on Vertex and should be kept.
    pub fn requires_model(&self, kind: LlmBackendKind) -> bool {
        matches!(kind, LlmBackendKind::Vertex) && self.model_for(kind).is_none()
    }

    pub fn model_for(&self, kind: LlmBackendKind) -> Option<&str> {
        self.models.get(model_key(kind)).map(String::as_str)
    }

    /// The account `kind` signs in as, when one is configured.
    pub fn account_for(&self, kind: LlmBackendKind) -> Option<&str> {
        self.accounts
            .get(model_key(kind))
            .map(|account| account.trim())
            .filter(|account| !account.is_empty())
    }

    /// Moves `models` and `accounts` entries saved under the token account's
    /// old id to its current one, so the next save writes only the new key.
    fn migrate_legacy_ids(&mut self) {
        let current = model_key(LlmBackendKind::TokenAccount);
        for entries in [&mut self.models, &mut self.accounts] {
            if let Some(value) = entries.remove(LEGACY_TOKEN_ACCOUNT_ID) {
                entries.entry(current.to_string()).or_insert(value);
            }
        }
    }

    pub fn remember_model(&mut self, kind: LlmBackendKind, model: impl Into<String>) {
        self.models
            .insert(model_key(kind).to_string(), model.into());
    }
}

fn model_key(kind: LlmBackendKind) -> &'static str {
    match kind {
        LlmBackendKind::Anthropic => "anthropic",
        LlmBackendKind::Vertex => "vertex",
        LlmBackendKind::TokenAccount => "token_account",
    }
}

type SettingsByProvider = HashMap<String, LlmBackendSettings>;

pub fn load_settings(config: &Config, provider_name: &str) -> LlmBackendSettings {
    config
        .get_param::<SettingsByProvider>(CONFIG_KEY)
        .unwrap_or_default()
        .remove(provider_name)
        .map(|mut settings| {
            settings.migrate_legacy_ids();
            settings
        })
        .unwrap_or_default()
}

pub fn save_settings(
    config: &Config,
    provider_name: &str,
    settings: &LlmBackendSettings,
) -> Result<(), ConfigError> {
    let provider_name = provider_name.to_string();
    let settings = settings.clone();
    config.update_param::<SettingsByProvider, _, _>(CONFIG_KEY, |mut all| {
        all.insert(provider_name, settings);
        all.values_mut()
            .for_each(LlmBackendSettings::migrate_legacy_ids);
        all
    })
}

/// The backend an ACP provider should start on, or `None` for the agent's own
/// routing. A selection that is present but unusable is an error rather than a
/// silent fall back to the wrong account.
pub fn configured_backend(config: &Config, provider_name: &str) -> Result<Option<LlmBackend>> {
    load_settings(config, provider_name).resolve()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> (tempfile::TempDir, Config) {
        let directory = tempfile::tempdir().unwrap();
        let config = Config::new(directory.path().join("config.yaml"), "test").unwrap();
        (directory, config)
    }

    fn vertex_settings() -> LlmBackendSettings {
        LlmBackendSettings {
            active: Some(LlmBackendKind::Vertex),
            anthropic_base_url: None,
            vertex: Some(VertexRouting {
                project_id: "my-project".to_string(),
                region: "us-east5".to_string(),
                base_url: None,
            }),
            anthropic: None,
            token_account: None,
            pick_by_usage: false,
            models: HashMap::new(),
            accounts: HashMap::new(),
            proxy: None,
        }
    }

    #[test]
    fn vertex_request_carries_project_and_region_in_meta() {
        let SetProvider(request) =
            set_provider_request(&vertex_settings().resolve().unwrap().unwrap());

        assert_eq!(request.provider_id.0.as_ref(), MAIN_PROVIDER_ID);
        assert_eq!(request.api_type, LlmProtocol::Vertex);
        assert_eq!(
            request.base_url,
            "https://us-east5-aiplatform.googleapis.com"
        );
        assert_eq!(
            request.meta.expect("vertex meta")["claudeCode"]["vertex"],
            serde_json::json!({"projectId": "my-project", "region": "us-east5"})
        );
    }

    /// Routing the agent's anthropic protocol at the first-party API makes it
    /// blank its own credentials and send a placeholder token, so selecting
    /// Anthropic must install no routing at all.
    #[test]
    fn anthropic_leaves_the_agent_on_its_own_login() {
        let settings = LlmBackendSettings {
            active: Some(LlmBackendKind::Anthropic),
            ..vertex_settings()
        };

        assert_eq!(settings.resolve().unwrap(), None);
    }

    #[test]
    fn an_explicit_gateway_url_is_the_only_anthropic_routing() {
        let settings = LlmBackendSettings {
            active: Some(LlmBackendKind::Anthropic),
            anthropic_base_url: Some("https://gateway.internal".to_string()),
            ..Default::default()
        };

        let backend = settings.resolve().unwrap().expect("gateway routing");
        assert_eq!(
            backend,
            LlmBackend::AnthropicGateway {
                base_url: "https://gateway.internal".to_string()
            }
        );

        let SetProvider(request) = set_provider_request(&backend);
        assert_eq!(request.api_type, LlmProtocol::Anthropic);
        assert_eq!(request.base_url, "https://gateway.internal");
        assert!(request.meta.is_none());
    }

    /// Setting `ANTHROPIC_VERTEX_BASE_URL` makes Claude Code treat the
    /// deployment as custom and reject current model ids, and `providers/set`
    /// always sets it — so a plain Vertex account has to arrive in the agent's
    /// environment instead.
    #[test]
    fn plain_vertex_is_carried_by_the_environment_not_the_wire() {
        let backend = vertex_settings().resolve().unwrap().expect("vertex");

        assert!(!backend.is_routable());
        assert_eq!(
            backend.spawn_env(),
            vec![
                ("CLAUDE_CODE_USE_VERTEX".to_string(), "1".to_string()),
                (
                    "ANTHROPIC_VERTEX_PROJECT_ID".to_string(),
                    "my-project".to_string()
                ),
                ("CLOUD_ML_REGION".to_string(), "us-east5".to_string()),
            ]
        );
    }

    /// An explicit endpoint is a gateway, which is what `providers/set` is for.
    #[test]
    fn a_vertex_gateway_still_goes_over_the_wire() {
        let mut settings = vertex_settings();
        settings.vertex.as_mut().unwrap().base_url = Some("https://proxy.internal".to_string());

        let backend = settings.resolve().unwrap().expect("vertex");

        assert!(backend.is_routable());
        assert!(backend.spawn_env().is_empty());
    }

    #[test]
    fn vertex_cannot_be_selected_until_a_model_is_chosen() {
        let mut settings = vertex_settings();
        assert!(settings.requires_model(LlmBackendKind::Vertex));

        settings.remember_model(LlmBackendKind::Vertex, "claude-opus-5@20260514");

        assert!(!settings.requires_model(LlmBackendKind::Vertex));
    }

    #[test]
    fn no_active_backend_leaves_the_agent_on_its_own_routing() {
        assert_eq!(LlmBackendSettings::default().resolve().unwrap(), None);
    }

    #[test]
    fn selecting_vertex_without_a_project_is_an_error() {
        let settings = LlmBackendSettings {
            active: Some(LlmBackendKind::Vertex),
            ..Default::default()
        };

        assert!(settings.resolve().is_err());
    }

    /// Only the reference is stored; the agent is started with the token it
    /// names, so the backend never goes over the wire.
    #[test]
    fn a_token_account_starts_the_agent_with_its_token() {
        let settings = LlmBackendSettings {
            active: Some(LlmBackendKind::TokenAccount),
            token_account: Some(TokenAccount {
                token_ref: "op://vault/item/token".to_string(),
            }),
            ..Default::default()
        };

        let backend = settings.resolve().unwrap().expect("token account");
        assert!(!backend.is_routable());
        assert!(!settings.requires_model(LlmBackendKind::TokenAccount));
    }

    /// With its own setup-token configured, the Anthropic account no longer
    /// depends on a keychain login: the agent starts with that token, and the
    /// backend still reports itself as Anthropic.
    #[test]
    fn an_anthropic_token_starts_the_agent_with_its_token() {
        let settings: LlmBackendSettings = serde_json::from_value(serde_json::json!({
            "active": "anthropic",
            "anthropic": {"tokenRef": "op://vault/anthropic/token"},
            "token_account": {"tokenRef": "op://vault/item/token"},
        }))
        .unwrap();

        let backend = settings.resolve().unwrap().expect("anthropic token");
        assert_eq!(backend.kind(), LlmBackendKind::Anthropic);
        assert!(!backend.is_routable());
        assert_eq!(
            backend.spawn_secret_env(),
            vec![(
                "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
                "op://vault/anthropic/token".to_string()
            )]
        );
    }

    #[test]
    fn selecting_a_token_account_without_a_token_reference_is_an_error() {
        let settings = LlmBackendSettings {
            active: Some(LlmBackendKind::TokenAccount),
            ..Default::default()
        };

        assert!(settings.resolve().is_err());
    }

    #[test]
    fn switching_back_to_anthropic_keeps_the_vertex_routing() {
        let settings = LlmBackendSettings {
            active: Some(LlmBackendKind::Anthropic),
            ..vertex_settings()
        };

        assert_eq!(settings.resolve().unwrap(), None);
        assert!(settings.vertex.is_some());
    }

    #[test]
    fn each_backend_remembers_its_own_model() {
        let mut settings = vertex_settings();
        settings.remember_model(LlmBackendKind::Anthropic, "claude-opus-5[1m]");
        settings.remember_model(LlmBackendKind::Vertex, "claude-opus-5@20260514");

        assert_eq!(
            settings.model_for(LlmBackendKind::Anthropic),
            Some("claude-opus-5[1m]")
        );
        assert_eq!(
            settings.model_for(LlmBackendKind::Vertex),
            Some("claude-opus-5@20260514")
        );
    }

    #[test]
    fn settings_round_trip_per_provider() {
        let (_directory, config) = test_config();
        let settings = vertex_settings();

        save_settings(&config, "claude-acp", &settings).unwrap();

        assert_eq!(load_settings(&config, "claude-acp"), settings);
        assert_eq!(
            load_settings(&config, "codex-acp"),
            LlmBackendSettings::default()
        );
        assert!(matches!(
            configured_backend(&config, "claude-acp").unwrap(),
            Some(LlmBackend::Vertex(_))
        ));
    }

    /// Config and sessions saved before the rename still name the token
    /// account `second_account`; they keep working and the next save moves
    /// them to the new key.
    #[test]
    fn the_old_token_account_id_still_loads() {
        let (_directory, config) = test_config();
        config
            .set_param(
                CONFIG_KEY,
                serde_json::json!({"claude-acp": {
                    "active": "second_account",
                    "second_account": {"tokenRef": "op://vault/item/token"},
                    "models": {"second_account": "claude-opus"},
                    "accounts": {"second_account": "dev@example.com"},
                }}),
            )
            .unwrap();

        let settings = load_settings(&config, "claude-acp");
        assert_eq!(settings.active, Some(LlmBackendKind::TokenAccount));
        assert!(matches!(
            settings.resolve().unwrap(),
            Some(LlmBackend::TokenAccount(_))
        ));
        assert_eq!(
            settings.model_for(LlmBackendKind::TokenAccount),
            Some("claude-opus")
        );
        assert_eq!(
            settings.account_for(LlmBackendKind::TokenAccount),
            Some("dev@example.com")
        );
        assert_eq!(
            backend_kind("second_account"),
            Some(LlmBackendKind::TokenAccount)
        );

        save_settings(&config, "claude-acp", &settings).unwrap();
        let saved = config.get_param::<serde_json::Value>(CONFIG_KEY).unwrap();
        assert!(!saved.to_string().contains("second_account"), "{saved}");
        assert_eq!(load_settings(&config, "claude-acp"), settings);
    }

    #[test]
    fn an_unconfigured_provider_stays_on_agent_routing() {
        let (_directory, config) = test_config();

        assert_eq!(configured_backend(&config, "claude-acp").unwrap(), None);
    }

    fn proxy() -> ClaudeProxy {
        ClaudeProxy {
            base_url: "http://127.0.0.1:4000".to_string(),
            key_ref: "op://vault/proxy/credential".to_string(),
            key_header: default_proxy_key_header(),
            tag_header: Some("x-litellm-tags".to_string()),
        }
    }

    fn token() -> TokenAccount {
        TokenAccount {
            token_ref: "op://vault/token/credential".to_string(),
        }
    }

    #[test]
    fn the_proxy_fronts_every_claude_login_but_not_vertex_or_a_gateway() {
        let settings = LlmBackendSettings {
            proxy: Some(proxy()),
            ..vertex_settings()
        };
        let vertex = settings.backend(LlmBackendKind::Vertex).unwrap();

        assert!(settings.proxy_for(None).is_some());
        assert!(settings
            .proxy_for(Some(&LlmBackend::AnthropicToken(token())))
            .is_some());
        assert!(settings
            .proxy_for(Some(&LlmBackend::TokenAccount(token())))
            .is_some());
        assert!(settings.proxy_for(vertex.as_ref()).is_none());
        assert!(settings
            .proxy_for(Some(&LlmBackend::AnthropicGateway {
                base_url: "https://gateway.internal".to_string()
            }))
            .is_none());
    }

    #[test]
    fn an_incomplete_proxy_is_ignored() {
        let settings = LlmBackendSettings {
            proxy: Some(ClaudeProxy {
                key_ref: " ".to_string(),
                ..proxy()
            }),
            ..LlmBackendSettings::default()
        };

        assert!(settings.proxy_for(None).is_none());
    }

    #[test]
    fn the_proxy_key_and_tag_ride_in_custom_headers_not_authorization() {
        assert_eq!(
            proxy().spawn_env("sk-proxy", Some("token_account")),
            vec![
                (
                    ANTHROPIC_BASE_URL_ENV.to_string(),
                    "http://127.0.0.1:4000".to_string()
                ),
                (
                    ANTHROPIC_CUSTOM_HEADERS_ENV.to_string(),
                    "x-litellm-api-key: Bearer sk-proxy\nx-litellm-tags: token_account".to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_proxy_reads_from_config_with_its_default_key_header() {
        let settings: LlmBackendSettings = serde_json::from_value(serde_json::json!({
            "proxy": {"baseUrl": "http://127.0.0.1:4000", "keyRef": "op://v/i/f"}
        }))
        .unwrap();

        let proxy = settings.proxy.unwrap();
        assert_eq!(proxy.key_header, "x-litellm-api-key");
        assert_eq!(proxy.tag_header, None);
    }
}
