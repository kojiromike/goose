use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use a2a::{Message, Part, Role, SendMessageRequest, SendMessageResponse, Task, TaskState};
use a2a_client::agent_card::AgentCardResolver;
use a2a_client::auth::AuthInterceptor;
use a2a_client::A2AClientFactory;
use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::mcp::client::Error;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, InitializeResult, JsonObject, ServerCapabilities,
    Tool,
};
use schemars::{schema_for, JsonSchema};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::agents::extension::PlatformExtensionContext;
use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::tool_execution::ToolCallContext;
use crate::config::Config;

pub static EXTENSION_NAME: &str = "a2a";

const PEERS_KEY: &str = "A2A_PEERS";
const DEFAULT_TIMEOUT_SECS: u64 = 600;
const CARD_TIMEOUT: Duration = Duration::from_secs(15);

/// A remote agent the user configured under `A2A_PEERS` in config.yaml. The
/// token itself stays in goose's secret store, named by `token_secret`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
struct PeerConfig {
    url: String,
    token_secret: Option<String>,
    timeout_secs: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct ListAgentsParams {}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct SendMessageParams {
    /// The peer agent's name, as list_agents shows it
    agent: String,
    /// The message to send
    message: String,
    /// The context_id from an earlier reply, to continue that conversation.
    /// Omit it to start a new one.
    context_id: Option<String>,
}

pub struct A2aPeersClient {
    info: InitializeResult,
}

impl A2aPeersClient {
    pub fn new(_context: PlatformExtensionContext) -> Result<Self> {
        Ok(Self {
            info: InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
                .with_server_info(
                    Implementation::new(EXTENSION_NAME, "1.0.0").with_title("A2A Agents"),
                )
                .with_instructions(
                    "Talk to other agents over the A2A protocol. list_agents shows the configured \
                     agents and what they can do; send_message asks one of them and returns its reply.",
                ),
        })
    }

    fn peers() -> Result<BTreeMap<String, PeerConfig>, String> {
        match Config::global().get_param::<BTreeMap<String, PeerConfig>>(PEERS_KEY) {
            Ok(peers) => Ok(peers),
            Err(crate::config::ConfigError::NotFound(_)) => Ok(BTreeMap::new()),
            Err(error) => Err(format!("{PEERS_KEY} in config.yaml is invalid: {error}")),
        }
    }

    fn peer(name: &str) -> Result<PeerConfig, String> {
        let peers = Self::peers()?;
        peers.get(name).cloned().ok_or_else(|| {
            let known = peers.keys().cloned().collect::<Vec<_>>().join(", ");
            format!("No A2A agent named '{name}'. Configured agents: {known}")
        })
    }

    async fn handle_list_agents(&self) -> Result<String, String> {
        let peers = Self::peers()?;
        if peers.is_empty() {
            return Ok(format!(
                "No A2A agents are configured. Add them under {PEERS_KEY} in goose's config.yaml."
            ));
        }
        let resolver = AgentCardResolver::new(None);
        let mut lines = Vec::new();
        for (name, peer) in &peers {
            match tokio::time::timeout(CARD_TIMEOUT, resolver.resolve(&peer.url)).await {
                Ok(Ok(card)) => {
                    lines.push(format!("## {name}\n{}", card.description));
                    for skill in card.skills {
                        lines.push(format!("- {}: {}", skill.name, skill.description));
                    }
                }
                Ok(Err(error)) => lines.push(format!("## {name}\nUnreachable: {error}")),
                Err(_) => lines.push(format!("## {name}\nUnreachable: timed out")),
            }
        }
        Ok(lines.join("\n"))
    }

    async fn handle_send_message(
        &self,
        params: SendMessageParams,
        cancel: CancellationToken,
    ) -> Result<String, String> {
        let peer = Self::peer(&params.agent)?;
        let timeout = Duration::from_secs(peer.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS));
        let request = SendMessageRequest {
            message: Message {
                context_id: params.context_id,
                ..Message::new(Role::User, vec![Part::text(params.message)])
            },
            configuration: None,
            metadata: None,
            tenant: None,
        };

        let token = peer_token(&peer)?;
        let exchange = send(&peer.url, token, &request);

        let response = tokio::select! {
            result = tokio::time::timeout(timeout, exchange) => result
                .map_err(|_| format!("no reply within {} seconds", timeout.as_secs()))?,
            _ = cancel.cancelled() => return Err("Cancelled".to_string()),
        }
        .map_err(|error| format!("{} did not answer: {error}", params.agent))?;

        Ok(describe_reply(&params.agent, response))
    }
}

async fn send(
    url: &str,
    token: Option<String>,
    request: &SendMessageRequest,
) -> Result<SendMessageResponse, String> {
    let card = tokio::time::timeout(CARD_TIMEOUT, AgentCardResolver::new(None).resolve(url))
        .await
        .map_err(|_| "timed out fetching its agent card".to_string())?
        .map_err(|error| error.to_string())?;
    let mut factory = A2AClientFactory::builder();
    if let Some(token) = token {
        factory = factory.with_interceptor(Arc::new(AuthInterceptor::bearer(token)));
    }
    let client = factory
        .build()
        .create_from_card(&card)
        .await
        .map_err(|error| error.to_string())?;
    client
        .send_message(request)
        .await
        .map_err(|error| error.to_string())
}

fn peer_token(peer: &PeerConfig) -> Result<Option<String>, String> {
    let Some(secret) = &peer.token_secret else {
        return Ok(None);
    };
    Config::global()
        .get_secret::<String>(secret)
        .map(Some)
        .map_err(|_| format!("the secret {secret} holding its token is not set"))
}

fn describe_reply(agent: &str, response: SendMessageResponse) -> String {
    match response {
        SendMessageResponse::Message(message) => {
            let context = message
                .context_id
                .as_deref()
                .map(|id| format!(" (context_id: {id})"))
                .unwrap_or_default();
            format!(
                "Reply from {agent}{context}:\n\n{}",
                text_of(&message.parts)
            )
        }
        SendMessageResponse::Task(task) => describe_task(agent, &task),
    }
}

fn describe_task(agent: &str, task: &Task) -> String {
    let artifact_text = task
        .artifacts
        .iter()
        .flatten()
        .map(|artifact| text_of(&artifact.parts))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let status_text = task
        .status
        .message
        .as_ref()
        .map(|message| text_of(&message.parts))
        .unwrap_or_default();
    let body = [artifact_text, status_text]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_else(|| "(no text in the reply)".to_string());
    let state = match task.status.state {
        TaskState::Completed => "completed",
        TaskState::InputRequired => "waiting for your answer",
        TaskState::Failed => "failed",
        TaskState::Canceled => "canceled",
        TaskState::Rejected => "rejected",
        TaskState::AuthRequired => "needs authorization",
        TaskState::Working | TaskState::Submitted => "still working",
        TaskState::Unspecified => "unknown",
    };
    format!(
        "Reply from {agent} ({state}, context_id: {}):\n\n{body}\n\n\
         Pass context_id {} to send_message to continue this conversation.",
        task.context_id, task.context_id
    )
}

fn text_of(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(Part::as_text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[async_trait]
impl PlatformExtension for A2aPeersClient {
    async fn list_tools(&self, _session_id: &str) -> Result<Vec<Tool>, Error> {
        Ok(vec![
            Tool::new(
                "list_agents".to_string(),
                "List the A2A agents goose can talk to, with what each one says it can do."
                    .to_string(),
                schema::<ListAgentsParams>(),
            ),
            Tool::new(
                "send_message".to_string(),
                "Send a message to an A2A agent and wait for its reply. The reply includes a \
                 context_id; pass it back to continue the same conversation."
                    .to_string(),
                schema::<SendMessageParams>(),
            ),
        ])
    }

    async fn call_tool(
        &self,
        _ctx: &ToolCallContext,
        name: &str,
        arguments: Option<JsonObject>,
        cancel_token: CancellationToken,
    ) -> Result<CallToolResult, Error> {
        let result = match name {
            "list_agents" => self.handle_list_agents().await,
            "send_message" => {
                match serde_json::from_value::<SendMessageParams>(serde_json::Value::Object(
                    arguments.unwrap_or_default(),
                )) {
                    Ok(params) => self.handle_send_message(params, cancel_token).await,
                    Err(error) => Err(format!("Invalid arguments: {error}")),
                }
            }
            _ => Err(format!("Unknown tool: {name}")),
        };
        Ok(match result {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(error) => {
                CallToolResult::error(vec![ContentBlock::text(format!("Error: {error}"))])
            }
        })
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        Some(&self.info)
    }
}

fn schema<T: JsonSchema>() -> JsonObject {
    let mut object = serde_json::to_value(schema_for!(T))
        .map(|value| value.as_object().unwrap().clone())
        .expect("valid schema");
    object
        .entry("properties")
        .or_insert_with(|| serde_json::json!({}));
    object
}

#[cfg(test)]
mod tests {
    use super::*;
    use a2a::{Artifact, TaskStatus};

    fn task(state: TaskState, artifact: Option<&str>, status: Option<&str>) -> Task {
        Task {
            id: "t1".to_string(),
            context_id: "c1".to_string(),
            status: TaskStatus {
                state,
                message: status.map(|text| Message::new(Role::Agent, vec![Part::text(text)])),
                timestamp: None,
            },
            artifacts: artifact.map(|text| {
                vec![Artifact {
                    artifact_id: "a1".to_string(),
                    name: None,
                    description: None,
                    parts: vec![Part::text(text)],
                    metadata: None,
                    extensions: None,
                }]
            }),
            history: None,
            metadata: None,
        }
    }

    #[test]
    fn a_completed_task_reports_its_artifact_and_context() {
        let text = describe_task("hermes", &task(TaskState::Completed, Some("42"), None));
        assert!(text.starts_with("Reply from hermes (completed, context_id: c1):\n\n42"));
    }

    #[test]
    fn a_task_waiting_for_input_reports_its_question() {
        let text = describe_task(
            "hermes",
            &task(TaskState::InputRequired, None, Some("Which repo?")),
        );
        assert!(text.contains("waiting for your answer"));
        assert!(text.contains("Which repo?"));
    }

    #[test]
    fn peers_parse_from_config_yaml() {
        let yaml = "hermes:\n  url: http://hermes:8000\n  token_secret: HERMES_A2A_TOKEN\n";
        let peers: BTreeMap<String, PeerConfig> = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            peers["hermes"],
            PeerConfig {
                url: "http://hermes:8000".to_string(),
                token_secret: Some("HERMES_A2A_TOKEN".to_string()),
                timeout_secs: None,
            }
        );
    }

    #[cfg(feature = "acp-http")]
    #[tokio::test]
    async fn goose_reaches_a_goose_a2a_server_with_its_token() {
        use crate::acp::a2a::{router, A2aSettings};
        use crate::acp::server::AcpBuiltinSelection;
        use crate::acp::server_factory::{AcpServer, AcpServerFactoryConfig};
        use crate::agents::GoosePlatform;

        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");
        let server = Arc::new(AcpServer::new(AcpServerFactoryConfig {
            builtins: AcpBuiltinSelection::default(),
            config_dir: dir.path().join("config"),
            goose_platform: GoosePlatform::GooseCli,
            additional_source_roots: Vec::new(),
            session_cwd: None,
            enable_scheduler: false,
        }));
        let app = router(
            server,
            &A2aSettings {
                listen: address,
                token: "loopback-token".to_string(),
                public_url: url.clone(),
                working_dir: dir.path().to_path_buf(),
            },
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        let request = SendMessageRequest {
            message: Message {
                context_id: Some("ctx-loopback".to_string()),
                ..Message::new(Role::User, vec![Part::text("hello")])
            },
            configuration: None,
            metadata: None,
            tenant: None,
        };

        let refused = send(&url, Some("wrong".to_string()), &request).await;
        assert!(refused.is_err(), "{refused:?}");

        let reply = describe_reply(
            "goose",
            send(&url, Some("loopback-token".to_string()), &request)
                .await
                .unwrap(),
        );
        assert!(
            reply.starts_with("Reply from goose (failed, context_id: ctx-loopback)"),
            "{reply}"
        );
        assert!(reply.contains("no window open"), "{reply}");
    }
}
