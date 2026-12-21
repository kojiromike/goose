use anyhow::Result;
use futures::future::BoxFuture;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::acp::llm_backend::load_settings;
use crate::acp::{
    configured_model_for_provider, extension_configs_to_mcp_servers, AcpProvider,
    AcpProviderConfig, ACP_CURRENT_MODEL,
};
use crate::config::search_path::SearchPaths;
use crate::config::{Config, GooseMode};
use crate::providers::base::{
    current_working_dir, ProviderDef, ProviderDescriptor, ProviderMetadata,
};
use crate::providers::catalog::ProviderSetupMetadata;

pub(crate) const CLAUDE_ACP_PROVIDER_NAME: &str = "claude-acp";
const CLAUDE_ACP_DOC_URL: &str = "https://github.com/agentclientprotocol/claude-agent-acp";
const GOOSE_SESSION_ID_ENV: &str = "GOOSE_SESSION_ID";
const CLAUDE_SESSION_NAME_ENV: &str = "CLAUDE_CODE_SESSION_NAME";
/// Names the backend the agent was started on, for tools that inspect a live
/// child. Two accounts can both arrive by setup-token, so the token's presence
/// alone does not say which.
const GOOSE_LLM_BACKEND_ENV: &str = "GOOSE_LLM_BACKEND";
pub(crate) const CLAUDE_ACP_BINARY: &str = "claude-agent-acp";

pub struct ClaudeAcpProvider;

impl oi_kit_providers::base::ProviderDescriptor for ClaudeAcpProvider {
    fn metadata() -> ProviderMetadata {
        ProviderMetadata::new(
            CLAUDE_ACP_PROVIDER_NAME,
            "Claude Code ACP",
            "Use goose with your Claude Code subscription via the claude-agent-acp adapter.",
            ACP_CURRENT_MODEL,
            vec![],
            CLAUDE_ACP_DOC_URL,
            vec![],
        )
        .with_setup_steps(vec![
            "Install the ACP adapter: `npm install -g @agentclientprotocol/claude-agent-acp`",
            "Ensure your Claude CLI is authenticated (run `claude` to verify)",
        ])
        .with_setup(
            ProviderSetupMetadata::cli_agent(
                CLAUDE_ACP_BINARY,
                &["claude-acp", "claude_code", "claude"],
            )
            .with_acp()
            .with_docs_url("https://docs.anthropic.com/en/docs/claude-code")
            .with_capabilities(true, true, true),
        )
    }
}

fn mode_mapping() -> HashMap<GooseMode, Vec<String>> {
    HashMap::from([
        // Closest to "autonomous": bypassPermissions skips confirmations.
        (GooseMode::Auto, vec!["bypassPermissions".to_string()]),
        // Claude Code's default matches "ask before risky actions".
        (GooseMode::Approve, vec!["default".to_string()]),
        // acceptEdits auto-accepts file edits but still prompts for risky ops.
        (GooseMode::SmartApprove, vec!["acceptEdits".to_string()]),
    ])
}

/// Claude Code derives peer names from the working directory's name, so keep
/// that prefix and replace its random suffix with the goose session id.
fn peer_name(working_dir: &Path, session_id: &str) -> String {
    match working_dir.file_name().and_then(|name| name.to_str()) {
        Some(dir) if !dir.is_empty() => format!("{}-{session_id}", dir.to_lowercase()),
        _ => session_id.to_string(),
    }
}

fn provider_config(
    extensions: &[crate::config::ExtensionConfig],
    working_dir: PathBuf,
    goose_mode: GooseMode,
) -> Result<AcpProviderConfig> {
    // with_npm() includes npm global bin dir (desktop app PATH may not)
    let resolved_command = SearchPaths::builder()
        .with_npm()
        .resolve(CLAUDE_ACP_BINARY)?;
    let mode_mapping = mode_mapping();

    // Pin the configured model at session creation, before the first prompt.
    // Sending it only via the later apply_model_if_changed path leaves the
    // session on the adapter's default model until the first stream, and
    // context-window hints like "[1m]" in the model name only reliably select
    // the extended window when the backing session starts on that spelling —
    // on Vertex a bare model id is a hard 200k window.
    let model = configured_model_for_provider(Config::global(), CLAUDE_ACP_PROVIDER_NAME);
    let session_config_options = if model == ACP_CURRENT_MODEL {
        vec![]
    } else {
        vec![("model".to_string(), model)]
    };

    let settings = load_settings(Config::global(), CLAUDE_ACP_PROVIDER_NAME);
    // A session that chose its own backend (at spawn, say) keeps it; the
    // saved selection is only the default for sessions that did not.
    let active = crate::acp::resume_context::current_session_backend().or(settings.active);
    let backend = match active {
        Some(kind) => settings.backend(kind)?,
        None => None,
    };
    let mut env = backend
        .as_ref()
        .map(|backend| backend.spawn_env())
        .unwrap_or_default();
    // The token account's token is read now, from the reference the settings
    // hold, rather than stored anywhere goose writes.
    if let Some(backend) = backend.as_ref() {
        env.extend(crate::acp::spawn_secrets::resolve_env(
            backend.spawn_secret_env(),
        )?);
    }
    if let Some(proxy) = settings.proxy_for(backend.as_ref()) {
        let key = crate::acp::spawn_secrets::resolve(&proxy.key_ref)?;
        let tag = active.map(crate::acp::llm_backend::backend_id);
        env.extend(proxy.spawn_env(&key, tag));
    }
    if let Some(kind) = active {
        env.push((
            GOOSE_LLM_BACKEND_ENV.to_string(),
            crate::acp::llm_backend::backend_id(kind).to_string(),
        ));
    }
    // The adapter serves one goose session, and Claude Code inherits its
    // environment. Naming the peer after the chat lets other sessions find it
    // in ListAgents by the id the sidebar shows, even after goose has lost the
    // connection.
    if let Some(session_id) = crate::acp::resume_context::current_goose_session_id() {
        env.push((
            CLAUDE_SESSION_NAME_ENV.to_string(),
            peer_name(&working_dir, &session_id),
        ));
        env.push((GOOSE_SESSION_ID_ENV.to_string(), session_id));
    }
    // A backend carried by the environment is already in effect once the agent
    // starts; asking for it again over the wire would install the endpoint
    // override that made it unusable.
    let llm_backend = backend.filter(|backend| backend.is_routable());

    Ok(AcpProviderConfig {
        command: resolved_command,
        args: vec![],
        env,
        // Prevent nested-session detection in claude-agent-acp (wraps Claude Code)
        env_remove: vec!["CLAUDECODE".to_string()],
        work_dir: working_dir,
        mcp_servers: extension_configs_to_mcp_servers(extensions),
        session_mode_id: mode_mapping[&goose_mode].first().cloned(),
        session_config_options,
        // claude-agent-acp advertises the model as a "model" select config
        // option and applies session/set_config_option for it via
        // query.setModel, so forward the picker's selection.
        model_config_option_id: Some("model".to_string()),
        mode_mapping,
        llm_backend,
        spawn_backend: active,
        notification_callback: None,
        negotiate_terminal_output: true,
    })
}

impl ClaudeAcpProvider {
    /// Sessions the Claude adapter already has on disk, for a resume picker.
    /// Runs without establishing a session, so it leaves no trace in the
    /// user's Claude history.
    pub async fn list_sessions(
        working_dir: PathBuf,
        cwd: Option<PathBuf>,
    ) -> Result<Vec<agent_client_protocol::schema::v1::SessionInfo>> {
        let goose_mode = Config::global().resolve_goose_mode()?;
        let config = provider_config(&[], working_dir, goose_mode)?;
        AcpProvider::query_sessions(config, cwd).await
    }
}

impl ProviderDef for ClaudeAcpProvider {
    type Provider = AcpProvider;
    const SESSION_BOUND: bool = true;
    const RUNS_OWN_TOOL_LOOP: bool = true;

    fn from_env(
        extensions: Vec<crate::config::ExtensionConfig>,
        tls_config: Option<crate::providers::api_client::TlsConfig>,
    ) -> BoxFuture<'static, Result<AcpProvider>> {
        Self::from_env_with_working_dir(extensions, current_working_dir(), tls_config)
    }

    fn from_env_with_working_dir(
        extensions: Vec<crate::config::ExtensionConfig>,
        working_dir: PathBuf,
        _tls_config: Option<crate::providers::api_client::TlsConfig>,
    ) -> BoxFuture<'static, Result<AcpProvider>> {
        Box::pin(async move {
            let goose_mode = Config::global().resolve_goose_mode()?;
            let provider_config = provider_config(&extensions, working_dir, goose_mode)?;
            let metadata = Self::metadata();

            match crate::acp::resume_context::current_resume_session_id() {
                Some(session_id) => {
                    AcpProvider::connect_resuming(
                        metadata.name,
                        goose_mode,
                        provider_config,
                        session_id,
                    )
                    .await
                }
                None => AcpProvider::connect(metadata.name, goose_mode, provider_config).await,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_name_keeps_directory_prefix() {
        assert_eq!(
            peer_name(Path::new("/Users/me/dev/oce-ops-infra"), "20261203_12"),
            "oce-ops-infra-20261203_12"
        );
        assert_eq!(
            peer_name(Path::new("/Users/me/dev/Goose"), "20261203_12"),
            "goose-20261203_12"
        );
    }

    #[test]
    fn peer_name_without_directory_is_session_id() {
        assert_eq!(peer_name(Path::new("/"), "20261203_12"), "20261203_12");
    }
}
