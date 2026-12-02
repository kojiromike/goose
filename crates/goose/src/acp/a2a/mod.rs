//! Serves goose as an [A2A](https://a2a-protocol.org) agent from inside `goose serve`,
//! so a peer agent's tasks open as chats in the user's goose window.

mod contexts;
mod executor;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use a2a::{
    AgentCapabilities, AgentCard, AgentInterface, AgentSkill, HttpAuthSecurityScheme,
    SecurityScheme, TRANSPORT_PROTOCOL_JSONRPC,
};
use a2a_server::agent_card::agent_card_router;
use a2a_server::jsonrpc::jsonrpc_router;
use a2a_server::{DefaultRequestHandler, InMemoryTaskStore, StaticAgentCard};
use anyhow::{Context, Result};
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use axum::Router;

use self::contexts::ContextSessions;
use self::executor::GooseExecutor;
use crate::acp::server_factory::AcpServer;
use crate::acp::transport::auth::token_matches;
use crate::config::paths::Paths;
use crate::config::Config;

const LISTEN_KEY: &str = "GOOSE_A2A_LISTEN";
const TOKEN_KEY: &str = "GOOSE_A2A_TOKEN";
const PUBLIC_URL_KEY: &str = "GOOSE_A2A_PUBLIC_URL";
const WORKING_DIR_KEY: &str = "GOOSE_A2A_WORKING_DIR";
const RPC_PATH: &str = "/a2a";
const BEARER_SCHEME: &str = "bearer";

#[derive(Debug, Clone, PartialEq)]
pub struct A2aSettings {
    pub listen: SocketAddr,
    pub token: String,
    pub public_url: String,
    pub working_dir: PathBuf,
}

impl A2aSettings {
    /// `None` when A2A is not configured. A listen address without a token is an
    /// error: the endpoint runs the user's agent, so it never opens unauthenticated.
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        let Ok(listen) = config.get_param::<String>(LISTEN_KEY) else {
            return Ok(None);
        };
        let listen: SocketAddr = listen
            .parse()
            .with_context(|| format!("{LISTEN_KEY} must be an address like 127.0.0.1:7860"))?;
        let token = config
            .get_secret::<String>(TOKEN_KEY)
            .ok()
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty())
            .with_context(|| format!("{TOKEN_KEY} must be set to serve A2A on {listen}"))?;
        let public_url = config
            .get_param::<String>(PUBLIC_URL_KEY)
            .unwrap_or_else(|_| format!("http://{listen}"))
            .trim_end_matches('/')
            .to_string();
        let working_dir = config
            .get_param::<String>(WORKING_DIR_KEY)
            .map(|dir| PathBuf::from(shellexpand::tilde(&dir).into_owned()))
            .ok()
            .or_else(dirs::home_dir)
            .context("no working directory for A2A sessions")?;
        Ok(Some(Self {
            listen,
            token,
            public_url,
            working_dir,
        }))
    }
}

/// Starts the A2A listener in the background when it is configured.
pub fn spawn_if_configured(server: Arc<AcpServer>) {
    let settings = match A2aSettings::from_config(Config::global()) {
        Ok(Some(settings)) => settings,
        Ok(None) => return,
        Err(error) => {
            tracing::error!("A2A is not served: {error:#}");
            return;
        }
    };
    tokio::spawn(async move {
        if let Err(error) = serve(server, settings).await {
            tracing::error!("A2A server stopped: {error:#}");
        }
    });
}

async fn serve(server: Arc<AcpServer>, settings: A2aSettings) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(settings.listen).await?;
    tracing::info!(
        "Serving A2A on http://{} as {}",
        settings.listen,
        settings.public_url
    );
    axum::serve(listener, router(server, &settings)).await?;
    Ok(())
}

pub fn router(server: Arc<AcpServer>, settings: &A2aSettings) -> Router {
    let contexts = ContextSessions::load(Paths::data_dir().join("a2a").join("contexts.json"));
    let executor = GooseExecutor::new(server, settings.working_dir.clone(), contexts);
    let handler = Arc::new(DefaultRequestHandler::new(
        executor,
        InMemoryTaskStore::new(),
    ));
    let token: Arc<str> = settings.token.as_str().into();
    let rpc =
        jsonrpc_router(handler).layer(axum::middleware::from_fn_with_state(token, require_bearer));
    let card = Arc::new(StaticAgentCard::new(agent_card(settings)));
    Router::new()
        .nest(RPC_PATH, rpc)
        .merge(agent_card_router(card))
}

async fn require_bearer(
    State(token): State<Arc<str>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if token_matches(presented, &token) {
        Ok(next.run(request).await)
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

fn agent_card(settings: &A2aSettings) -> AgentCard {
    AgentCard {
        name: "goose".to_string(),
        description: format!(
            "The user's goose desktop agent. Each task opens a chat in their goose, \
             working in {} with their model, extensions, and memory.",
            settings.working_dir.display()
        ),
        version: env!("CARGO_PKG_VERSION").to_string(),
        supported_interfaces: vec![AgentInterface::new(
            format!("{}{RPC_PATH}", settings.public_url),
            TRANSPORT_PROTOCOL_JSONRPC,
        )],
        capabilities: AgentCapabilities {
            streaming: Some(true),
            push_notifications: Some(false),
            extensions: None,
            extended_agent_card: None,
        },
        default_input_modes: vec!["text/plain".to_string()],
        default_output_modes: vec!["text/plain".to_string()],
        skills: vec![AgentSkill {
            id: "ask".to_string(),
            name: "Ask goose".to_string(),
            description: "Ask a question or hand over a task. A follow-up with the same \
                          contextId continues the same chat."
                .to_string(),
            tags: vec!["coding".to_string(), "questions".to_string()],
            examples: None,
            input_modes: None,
            output_modes: None,
            security_requirements: None,
        }],
        provider: None,
        documentation_url: None,
        icon_url: None,
        security_schemes: Some(HashMap::from([(
            BEARER_SCHEME.to_string(),
            SecurityScheme::HttpAuth(HttpAuthSecurityScheme {
                scheme: "Bearer".to_string(),
                description: None,
                bearer_format: None,
            }),
        )])),
        security_requirements: Some(vec![HashMap::from([(
            BEARER_SCHEME.to_string(),
            Vec::new(),
        )])]),
        signatures: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(entries: &[(&str, &str)]) -> (tempfile::TempDir, Config) {
        let directory = tempfile::tempdir().unwrap();
        let config = Config::new_with_file_secrets(
            directory.path().join("config.yaml"),
            directory.path().join("secrets.yaml"),
        )
        .unwrap();
        for (key, value) in entries {
            config.set_param(key, *value).unwrap();
        }
        (directory, config)
    }

    #[test]
    fn unconfigured_a2a_stays_off() {
        let (_directory, config) = config_with(&[]);
        assert_eq!(A2aSettings::from_config(&config).unwrap(), None);
    }

    #[test]
    fn a_listen_address_without_a_token_is_refused() {
        let (_directory, config) = config_with(&[(LISTEN_KEY, "127.0.0.1:7860")]);
        let error = A2aSettings::from_config(&config).unwrap_err();
        assert!(error.to_string().contains(TOKEN_KEY));
    }

    #[test]
    fn public_url_defaults_to_the_listen_address() {
        let (_directory, config) =
            config_with(&[(LISTEN_KEY, "127.0.0.1:7860"), (WORKING_DIR_KEY, "/tmp")]);
        config.set_secret(TOKEN_KEY, &"secret").unwrap();
        let settings = A2aSettings::from_config(&config).unwrap().unwrap();
        assert_eq!(settings.public_url, "http://127.0.0.1:7860");
        assert_eq!(settings.working_dir, PathBuf::from("/tmp"));
    }

    #[test]
    fn the_card_points_peers_at_the_rpc_path_behind_a_bearer_token() {
        let settings = A2aSettings {
            listen: "127.0.0.1:7860".parse().unwrap(),
            token: "secret".to_string(),
            public_url: "http://goose.tailnet:7860".to_string(),
            working_dir: PathBuf::from("/work"),
        };
        let card = serde_json::to_value(agent_card(&settings)).unwrap();
        assert_eq!(
            card["supportedInterfaces"][0]["url"],
            "http://goose.tailnet:7860/a2a"
        );
        assert_eq!(card["supportedInterfaces"][0]["protocolBinding"], "JSONRPC");
        assert!(card["securitySchemes"][BEARER_SCHEME].is_object());
    }
}
