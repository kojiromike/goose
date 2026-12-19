//! Which LLM backend a provider's traffic reaches.
//!
//! Providers that front an external harness (an ACP agent, a CLI) may let the
//! client choose the backend the harness talks to, without reconfiguring and
//! restarting that harness.
//!
//! Note what is *not* here: the harness's own credentials, and any secret at
//! all — a token account is named by a reference to its token, which is read
//! only when the harness starts. Handing routing back to the agent is the
//! absence of a backend, not a variant — see
//! `providers/disable` in the ACP client. A harness told to route "to Anthropic"
//! is being told to use a gateway, and blanks its local credentials to do it.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "api_type", rename_all = "snake_case")]
pub enum LlmBackend {
    /// A gateway or proxy that supplies its own credentials. The agent blanks
    /// the local ones and sends a placeholder token, so this must never point
    /// at the first-party API — that returns 401.
    AnthropicGateway {
        base_url: String,
    },
    Vertex(VertexRouting),
    /// A Claude subscription reached by starting the agent with that
    /// account's long-lived `claude setup-token` token instead of the login in
    /// its keychain. Everything else the agent reads from its config directory
    /// (settings, hooks, skills, memory) stays shared with the keychain login.
    #[serde(alias = "second_account")]
    TokenAccount(TokenAccount),
    /// The Anthropic subscription reached by its own setup-token rather than
    /// by the keychain login, so no Claude Code login is needed at all. Its
    /// kind stays [`LlmBackendKind::Anthropic`]: it is the same account choice,
    /// only reached with a token goose supplies.
    AnthropicToken(TokenAccount),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenAccount {
    /// Where the token lives, as a secret reference such as an
    /// `op://vault/item/field` 1Password URI. Only the reference is stored;
    /// the token itself is read when an agent starts on this account.
    pub token_ref: String,
}

/// The variable Claude Code reads a `claude setup-token` token from. It ranks
/// above the keychain login, so setting it is enough to switch accounts.
pub const CLAUDE_OAUTH_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VertexRouting {
    pub project_id: String,
    pub region: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmBackendKind {
    /// The agent's own login. Selecting it removes goose's routing rather than
    /// installing routing of its own.
    Anthropic,
    Vertex,
    /// Saved as `second_account` before it was renamed.
    #[serde(alias = "second_account")]
    TokenAccount,
}

/// A provider's current backend routing. `active: None` means the harness is
/// using the credentials it was started with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmBackendState {
    pub active: Option<LlmBackend>,
    /// The backend this harness's traffic actually reaches, which for a
    /// backend carried by the spawn environment is decided once and cannot be
    /// changed while the harness runs. `active` only covers routing installed
    /// over the wire, so it is silent about exactly the case that bills the
    /// wrong account.
    pub in_use: Option<LlmBackendKind>,
}

impl LlmBackend {
    /// Environment the harness must be started with, for backends that cannot
    /// be installed over the wire.
    ///
    /// Claude Code treats a Vertex deployment as *custom* the moment
    /// `ANTHROPIC_VERTEX_BASE_URL` is set, and then resolves models against a
    /// conservative catalogue that rejects current ids. The protocol's
    /// `providers/set` always sets that variable, so a plain Vertex account is
    /// only reachable by starting the agent with the same environment a user
    /// would put in settings.json — and no base URL at all.
    pub fn spawn_env(&self) -> Vec<(String, String)> {
        match self {
            Self::AnthropicGateway { .. } => vec![],
            Self::Vertex(vertex) if vertex.base_url.is_some() => vec![],
            Self::Vertex(vertex) => vec![
                ("CLAUDE_CODE_USE_VERTEX".to_string(), "1".to_string()),
                (
                    "ANTHROPIC_VERTEX_PROJECT_ID".to_string(),
                    vertex.project_id.clone(),
                ),
                ("CLOUD_ML_REGION".to_string(), vertex.region.clone()),
            ],
            Self::TokenAccount(_) | Self::AnthropicToken(_) => vec![],
        }
    }

    /// Environment the harness must be started with whose values are secrets,
    /// as `(variable, secret reference)` pairs. The caller resolves each
    /// reference when it spawns the harness, so no secret is held in settings.
    pub fn spawn_secret_env(&self) -> Vec<(String, String)> {
        match self {
            Self::TokenAccount(account) | Self::AnthropicToken(account) => vec![(
                CLAUDE_OAUTH_TOKEN_ENV.to_string(),
                account.token_ref.clone(),
            )],
            Self::AnthropicGateway { .. } | Self::Vertex(_) => vec![],
        }
    }

    /// Whether this backend is installed with `providers/set` rather than with
    /// the environment the agent starts in.
    pub fn is_routable(&self) -> bool {
        self.spawn_env().is_empty() && self.spawn_secret_env().is_empty()
    }

    pub fn kind(&self) -> LlmBackendKind {
        match self {
            Self::AnthropicGateway { .. } => LlmBackendKind::Anthropic,
            Self::Vertex(_) => LlmBackendKind::Vertex,
            Self::TokenAccount(_) => LlmBackendKind::TokenAccount,
            Self::AnthropicToken(_) => LlmBackendKind::Anthropic,
        }
    }

    pub fn base_url(&self) -> String {
        match self {
            Self::AnthropicGateway { base_url } => base_url.clone(),
            Self::Vertex(vertex) => vertex
                .base_url
                .clone()
                .unwrap_or_else(|| vertex_base_url(&vertex.region)),
            Self::TokenAccount(_) | Self::AnthropicToken(_) => ANTHROPIC_API_URL.to_string(),
        }
    }

    /// Short label for logs and error messages.
    pub fn label(&self) -> &'static str {
        match self {
            Self::AnthropicGateway { .. } => "anthropic gateway",
            Self::Vertex(_) => "vertex",
            Self::TokenAccount(_) => "token account",
            Self::AnthropicToken(_) => "anthropic token",
        }
    }
}

/// The first-party API, which a token account reaches with its own token.
pub const ANTHROPIC_API_URL: &str = "https://api.anthropic.com";

/// The endpoint Claude Code derives for a Vertex region when
/// `ANTHROPIC_VERTEX_BASE_URL` is unset. Reproduced here because the wire
/// protocol requires an explicit base URL, and a guessed one would silently
/// route somewhere else.
pub fn vertex_base_url(region: &str) -> String {
    match region {
        "global" => "https://aiplatform.googleapis.com".to_string(),
        "us" | "eu" => format!("https://aiplatform.{region}.rep.googleapis.com"),
        _ => format!("https://{region}-aiplatform.googleapis.com"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertex_endpoints_follow_the_cli_region_rule() {
        assert_eq!(
            vertex_base_url("global"),
            "https://aiplatform.googleapis.com"
        );
        assert_eq!(
            vertex_base_url("us"),
            "https://aiplatform.us.rep.googleapis.com"
        );
        assert_eq!(
            vertex_base_url("eu"),
            "https://aiplatform.eu.rep.googleapis.com"
        );
        assert_eq!(
            vertex_base_url("us-east5"),
            "https://us-east5-aiplatform.googleapis.com"
        );
    }

    #[test]
    fn a_vertex_backend_can_override_the_derived_endpoint() {
        let backend = LlmBackend::Vertex(VertexRouting {
            project_id: "my-project".to_string(),
            region: "us-east5".to_string(),
            base_url: Some("https://proxy.internal".to_string()),
        });

        assert_eq!(backend.base_url(), "https://proxy.internal");
        assert_eq!(backend.kind(), LlmBackendKind::Vertex);
    }

    /// The token is a secret, so the backend carries only where to find it,
    /// and it reaches the agent at spawn rather than over the wire.
    #[test]
    fn a_token_account_is_started_with_its_token_reference() {
        let backend = LlmBackend::TokenAccount(TokenAccount {
            token_ref: "op://vault/item/token".to_string(),
        });

        assert!(backend.spawn_env().is_empty());
        assert_eq!(
            backend.spawn_secret_env(),
            vec![(
                "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
                "op://vault/item/token".to_string()
            )]
        );
        assert!(!backend.is_routable());
        assert_eq!(backend.kind(), LlmBackendKind::TokenAccount);
    }
}
