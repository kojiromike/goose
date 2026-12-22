use crate::acp::llm_backend::{backend_id, backend_kind, load_settings, LlmBackendKind};
use crate::agents::extension::PlatformExtensionContext;
use crate::agents::platform_extensions::PlatformExtension;
use crate::agents::platform_extensions::SessionDriver;
use crate::agents::provider_manager::{model_config_for, provider_name_for};
use crate::agents::tool_execution::ToolCallContext;
use crate::config::{Config, GooseMode};
use crate::context_mgmt::format_message_for_compacting;
use crate::conversation::message::Message;
use crate::conversation::Conversation;
use crate::providers::base::Provider;
use crate::providers::claude_acp::CLAUDE_ACP_PROVIDER_NAME;
use crate::providers::get_from_registry;
use crate::session::extension_data::EnabledExtensionsState;
use crate::session::raised_hands;
use crate::session::session_manager::{Session, SessionType};
use crate::session::{ExtensionState, LlmBackendChoice, StagedPromptState, TrialState};
use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::mcp::client::Error;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, InitializeResult, JsonObject, ServerCapabilities,
    Tool,
};
use schemars::{schema_for, JsonSchema};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub static EXTENSION_NAME: &str = "orchestrator";

const DEFAULT_LIST_LIMIT: usize = 10;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct ListSessionsParams {
    /// Filter by session type: "user", "sub_agent", "scheduled", "hidden", "terminal", "gateway".
    /// If omitted, returns all session types.
    session_type: Option<String>,
    /// Maximum number of sessions to return (most recent first). Defaults to 10.
    last_n: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct ViewSessionParams {
    /// The session ID to inspect
    session_id: String,
    /// How to view the conversation: "first_last" returns the first and last message,
    /// "summarize" calls the LLM to produce a summary. If omitted, returns first and last.
    mode: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct StartAgentParams {
    /// Working directory for the new agent session
    working_dir: String,
    /// Human-readable name for the session
    name: Option<String>,
    /// First message for the new session. It starts working on it right away, and
    /// start_agent returns without waiting for the reply.
    prompt: Option<String>,
    /// Stage the prompt instead of running it: the session appears in the user's session
    /// list with the prompt waiting in its input, and nothing runs until the user sends it.
    #[serde(default)]
    stage: bool,
    /// Provider for the new session (e.g. "claude-acp", "anthropic", "openai").
    /// Defaults to the caller's provider.
    provider: Option<String>,
    /// Model for the new session. Defaults to the caller's model when the provider is
    /// the caller's, otherwise to the model configured for that provider, otherwise
    /// to the provider's default model.
    model: Option<String>,
    /// LLM backend for a claude-acp session: "anthropic" (the Claude Code login),
    /// "token_account" (the Claude subscription reached by its setup-token), or "vertex". Defaults to the
    /// caller's own backend choice, else the saved default. Without a model, the
    /// session runs the model last used on that backend.
    backend: Option<String>,
    /// Put the session in a trial: an experiment run as many sessions, such as a
    /// model comparison. The user's session list files trial sessions under a
    /// heading of their own, away from the user's work, its switcher ranks them
    /// last, and goose never retitles them. Defaults to the caller's own trial.
    trial: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct SetTrialParams {
    /// The session to file under a trial
    session_id: String,
    /// The trial's name. Omit it, or pass an empty string, to take the session
    /// out of its trial.
    trial: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct SendMessageParams {
    /// The session ID of the agent to send a message to
    session_id: String,
    /// The message text to send
    message: String,
    /// Return as soon as the message is delivered instead of waiting for the reply.
    #[serde(default)]
    background: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct InterruptAgentParams {
    /// The session ID of the agent to interrupt
    session_id: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct RaiseHandParams {
    /// Why the user should look, in a few words; shown when the user points at the hand.
    reason: Option<String>,
    /// The session whose hand to raise. Defaults to your own session.
    session_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct LowerHandParams {
    /// The session whose hand to lower. Defaults to your own session.
    session_id: Option<String>,
}

pub struct OrchestratorClient {
    info: InitializeResult,
    context: PlatformExtensionContext,
}

impl OrchestratorClient {
    pub fn new(context: PlatformExtensionContext) -> Result<Self> {
        let info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new(EXTENSION_NAME, "1.0.0").with_title("Orchestrator"),
            )
            .with_instructions(
                "Manage agent sessions: list, view, start, send messages, and interrupt agents.",
            );

        Ok(Self { info, context })
    }

    /// Present when a client owns the caller's session (the ACP server). Sessions this
    /// extension starts or messages run through that client, so the user sees them.
    fn session_driver(&self, session_id: &str) -> Option<Arc<dyn SessionDriver>> {
        self.context
            .extension_manager
            .as_ref()?
            .upgrade()?
            .session_driver(session_id)
    }

    fn require_session_driver(&self, session_id: &str) -> Result<Arc<dyn SessionDriver>, String> {
        self.session_driver(session_id).ok_or_else(|| {
            "The orchestrator needs a client that shows the sessions it runs, such as goose desktop"
                .to_string()
        })
    }

    async fn get_provider(&self, session_id: &str) -> Result<Arc<dyn Provider>, String> {
        self.context.provider_for_session(session_id).await
    }

    async fn parent_model_config(
        &self,
        session_id: &str,
    ) -> Result<oi_kit_providers::model::ModelConfig, String> {
        self.context.model_config_for_session(session_id).await
    }

    async fn handle_list_sessions(
        &self,
        caller_session_id: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        let type_filter = arguments
            .as_ref()
            .and_then(|args| args.get("session_type"))
            .and_then(|v| v.as_str());

        let limit = arguments
            .as_ref()
            .and_then(|args| args.get("last_n"))
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .unwrap_or(DEFAULT_LIST_LIMIT);

        let driver = self.session_driver(caller_session_id);

        let mut sessions = if let Some(type_str) = type_filter {
            let session_type: SessionType = type_str
                .parse()
                .map_err(|e| format!("Invalid session type '{}': {}", type_str, e))?;
            self.context
                .session_manager
                .list_sessions_by_types(&[session_type])
                .await
                .map_err(|e| format!("Failed to list sessions: {}", e))?
        } else {
            self.context
                .session_manager
                .list_sessions()
                .await
                .map_err(|e| format!("Failed to list sessions: {}", e))?
        };

        // Most recent first
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        let total = sessions.len();
        sessions.truncate(limit);

        if sessions.is_empty() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "No sessions found.",
            )]));
        }

        let mut lines = vec![format!(
            "Showing {} of {} session(s):\n",
            sessions.len(),
            total
        )];
        for session in &sessions {
            let is_loaded = driver
                .as_ref()
                .is_some_and(|driver| driver.is_loaded(&session.id));
            let is_busy = driver
                .as_ref()
                .is_some_and(|driver| driver.is_running(&session.id));

            let status = if is_busy {
                "🔄 busy"
            } else if is_loaded {
                "✓ loaded"
            } else {
                "○ idle"
            };

            lines.push(format!(
                "- **{}** ({})\n  Type: {} | Status: {} | Messages: {} | Updated: {}",
                session.name,
                session.id,
                session.session_type,
                status,
                session.message_count,
                session.updated_at.format("%Y-%m-%d %H:%M"),
            ));
        }

        Ok(CallToolResult::success(vec![ContentBlock::text(
            lines.join("\n"),
        )]))
    }

    async fn handle_view_session(
        &self,
        session_id_for_llm: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        let args = arguments.ok_or("Missing arguments")?;
        let session_id = extract_string(&args, "session_id")?;
        let mode = args
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("first_last");

        let session = self
            .context
            .session_manager
            .get_session(&session_id, true)
            .await
            .map_err(|e| format!("Session '{}' not found: {}", session_id, e))?;

        let is_busy = self
            .session_driver(session_id_for_llm)
            .is_some_and(|driver| driver.is_running(&session_id));
        let status = if is_busy {
            "🔄 busy"
        } else if session.archived_at.is_some() {
            "📦 archived (hidden from the user's session list)"
        } else {
            "idle"
        };

        let mut output = vec![format!(
            "# Session: {} ({})\n\nType: {} | Status: {} | Working dir: {}\nMessages: {} | Updated: {}\n",
            session.name,
            session.id,
            session.session_type,
            status,
            session.working_dir.display(),
            session.message_count,
            session.updated_at.format("%Y-%m-%d %H:%M"),
        )];

        match mode {
            "first_last" => {
                if let Some(conversation) = &session.conversation {
                    let messages = agent_visible_session_messages(conversation);
                    if messages.is_empty() {
                        output.push("No messages in this session.".to_string());
                    } else {
                        output.push("## First message\n".to_string());
                        output.push(format_message_for_compacting(&messages[0]));

                        if messages.len() > 1 {
                            output.push(format!("\n*({} messages omitted)*\n", messages.len() - 2));
                            output.push("## Last message\n".to_string());
                            output
                                .push(format_message_for_compacting(&messages[messages.len() - 1]));
                        }
                    }
                } else {
                    output.push("No messages in this session.".to_string());
                }
            }
            "summarize" => {
                if let Some(conversation) = &session.conversation {
                    let messages = conversation.messages();
                    if messages.is_empty() {
                        output.push("No messages to summarize.".to_string());
                    } else {
                        let summary = self
                            .summarize_conversation(session_id_for_llm, messages)
                            .await?;
                        output.push(format!("## Summary\n\n{}", summary));
                    }
                } else {
                    output.push("No messages to summarize.".to_string());
                }
            }
            other => {
                return Err(format!(
                    "Unknown mode '{}'. Use 'first_last' or 'summarize'.",
                    other
                ));
            }
        }

        Ok(CallToolResult::success(vec![ContentBlock::text(
            output.join("\n"),
        )]))
    }

    async fn summarize_conversation(
        &self,
        session_id: &str,
        messages: &[Message],
    ) -> Result<String, String> {
        let provider = self.get_provider(session_id).await?;

        let conversation_text = agent_visible_session_messages(&Conversation::new_unvalidated(
            messages.iter().cloned(),
        ))
        .iter()
        .map(format_message_for_compacting)
        .collect::<Vec<_>>()
        .join("\n");

        let system =
            "You are a helpful assistant. Summarize the following conversation concisely, \
                       capturing the key topics, decisions, and current state. Be brief.";

        let user_message = Message::user().with_text(format!(
            "Summarize this conversation ({} messages):\n\n{}",
            messages.len(),
            conversation_text
        ));

        let model_config = self.parent_model_config(session_id).await?;
        let (response, _usage) = crate::model_config::complete_one_shot(
            provider.as_ref(),
            &model_config,
            session_id,
            system,
            &[user_message],
            &[],
        )
        .await
        .map_err(|e| format!("LLM summarization failed: {}", e))?;

        Ok(response
            .content
            .iter()
            .filter_map(|c| {
                if let crate::conversation::message::MessageContent::Text(t) = c {
                    Some(t.text.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }

    async fn handle_start_agent(
        &self,
        session_id: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        self.authorize_start_agent(session_id).await?;

        let args = arguments.ok_or("Missing arguments")?;
        let working_dir = extract_string(&args, "working_dir")?;
        let requested_name = optional_string(&args, "name");
        let name = requested_name
            .clone()
            .unwrap_or_else(|| "Orchestrated Agent".to_string());

        let raw_path = PathBuf::from(&working_dir);
        let path = if raw_path.is_absolute() {
            raw_path
        } else {
            let base = self.caller_session(session_id).await?.working_dir;
            base.join(&raw_path)
        };

        let path = path
            .canonicalize()
            .map_err(|e| format!("Invalid working directory '{}': {}", working_dir, e))?;

        if !path.is_dir() {
            return Err(format!("'{}' is not a directory", working_dir));
        }

        let prompt = args
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let stage = args.get("stage").and_then(|v| v.as_bool()).unwrap_or(false);
        if stage && prompt.is_none() {
            return Err("stage needs a prompt to stage".to_string());
        }

        let driver = self.require_session_driver(session_id)?;
        // Resolve before creating the session, so a bad provider, model or backend
        // leaves nothing behind.
        let caller = self.caller_session(session_id).await?;
        let provider = optional_string(&args, "provider");
        let child_provider = match &provider {
            Some(provider) => provider.clone(),
            None => provider_name_for(&caller).map_err(|e| e.to_string())?,
        };
        let model = optional_string(&args, "model");
        let requested_backend = optional_string(&args, "backend");
        // A child that inherits a backend goose picked for its caller may be
        // moved the same way; one asked for by name stays where it was put.
        let backend_movable = requested_backend.is_none()
            && LlmBackendChoice::read(&caller.extension_data)
                .is_some_and(|choice| choice.movable());
        let (backend, backend_model) =
            child_backend(&caller, &child_provider, requested_backend, model.is_some())?;
        let (provider_name, model_config) = self
            .child_provider_and_model(session_id, provider, model.or(backend_model))
            .await?;
        let trial = optional_string(&args, "trial").or_else(|| TrialState::of(&caller));
        let mode = GooseMode::default();

        let session = self
            .context
            .session_manager
            .create_session(path, name.clone(), SessionType::User, mode)
            .await
            .map_err(|e| format!("Failed to create session: {}", e))?;

        // The client activates the session from what is saved, so save the
        // provider, model, and extensions this session runs with.
        // Copy only the caller's extension set. The rest of its extension data is
        // per-session state (todos, the provider's resumable session id) that
        // belongs to the caller alone.
        let mut extension_data = session.extension_data.clone();
        if let Some(enabled) = EnabledExtensionsState::from_extension_data(&caller.extension_data) {
            enabled
                .to_extension_data(&mut extension_data)
                .map_err(|e| format!("Failed to copy extensions: {}", e))?;
        }
        if let Some(backend) = backend {
            let choice = if backend_movable {
                LlmBackendChoice::picked(backend)
            } else {
                LlmBackendChoice::chosen(backend)
            };
            choice
                .to_extension_data(&mut extension_data)
                .map_err(|e| format!("Failed to record the backend: {}", e))?;
        }
        if let Some(name) = &trial {
            TrialState { name: name.clone() }
                .to_extension_data(&mut extension_data)
                .map_err(|e| format!("Failed to record the trial: {}", e))?;
        }
        let staged = prompt.as_ref().filter(|_| stage);
        if let Some(text) = staged {
            StagedPromptState { text: text.clone() }
                .to_extension_data(&mut extension_data)
                .map_err(|e| format!("Failed to stage prompt: {}", e))?;
        }
        let mut update = self
            .context
            .session_manager
            .update(&session.id)
            .provider_name(&provider_name)
            .model_config(model_config.clone())
            .extension_data(extension_data);
        // A name the caller chose is the session's name, as if the user had typed
        // it, so goose does not retitle it later.
        if let Some(requested) = requested_name {
            update = update.user_provided_name(requested);
        }
        update
            .apply()
            .await
            .map_err(|e| format!("Failed to configure session: {}", e))?;
        driver.announce_session(&session.id).await;
        let runs_on = match backend {
            Some(backend) => format!(
                "{}/{} (backend {})",
                provider_name,
                model_config.model_name,
                backend_id(backend)
            ),
            None => format!("{}/{}", provider_name, model_config.model_name),
        };
        if staged.is_some() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Staged session '{}' with ID: {} on {}. It appears in the user's session list with the prompt waiting in its input; nothing runs until the user sends it.",
                name, session.id, runs_on
            ))]));
        }
        if let Some(prompt) = prompt {
            prompt_in_background(driver, session.id.clone(), prompt);
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Started agent session '{}' with ID: {} on {}. It appears in the user's session list.\n\nUse send_message with this session_id to interact with it.",
            name, session.id, runs_on
        ))]))
    }

    async fn handle_set_trial(
        &self,
        caller_session_id: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        self.authorize_start_agent(caller_session_id).await?;
        let args = arguments.ok_or("Missing arguments")?;
        let session_id = extract_string(&args, "session_id")?;
        let trial = optional_string(&args, "trial");

        let session = self.target_session(&session_id).await?;
        let mut extension_data = session.extension_data.clone();
        match &trial {
            Some(name) => TrialState { name: name.clone() }
                .to_extension_data(&mut extension_data)
                .map_err(|e| format!("Failed to record the trial: {}", e))?,
            None => {
                TrialState::remove_from(&mut extension_data);
            }
        }
        self.context
            .session_manager
            .update(&session_id)
            .extension_data(extension_data)
            .apply()
            .await
            .map_err(|e| format!("Failed to update session '{}': {}", session_id, e))?;
        if let Some(driver) = self.session_driver(caller_session_id) {
            driver.announce_session(&session_id).await;
        }

        let text = match trial {
            Some(name) => format!(
                "Filed session {session_id} under trial '{name}'. goose will not retitle it."
            ),
            None => format!("Took session {session_id} out of its trial."),
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    async fn child_provider_and_model(
        &self,
        session_id: &str,
        provider: Option<String>,
        model: Option<String>,
    ) -> Result<(String, oi_kit_providers::model::ModelConfig), String> {
        let caller = self.caller_session(session_id).await?;
        let caller_provider = provider_name_for(&caller).map_err(|e| e.to_string())?;
        let caller_model_config = model_config_for(&caller).map_err(|e| e.to_string())?;
        let provider = provider.unwrap_or_else(|| caller_provider.clone());

        if provider == caller_provider {
            let Some(model) = model else {
                return Ok((provider, caller_model_config));
            };
            // Same provider: keep the caller's session settings (thinking effort and the like).
            let model_config =
                crate::model_config::model_config_from_user_config_with_session_settings(
                    &provider,
                    &model,
                    Some(&caller_model_config),
                    None,
                    None,
                )
                .map_err(|e| format!("Invalid model '{model}' for provider '{provider}': {e}"))?;
            return Ok((provider, model_config));
        }

        let entry = get_from_registry(&provider).await.map_err(|e| {
            let configured =
                crate::config::providers::configured_provider_names(Config::global()).join(", ");
            format!("{e}. Configured providers: {configured}")
        })?;
        let model = model
            .or_else(|| {
                crate::config::providers::get_provider_entry(Config::global(), &provider)
                    .map(|entry| entry.model)
                    .filter(|model| !model.is_empty())
            })
            .unwrap_or_else(|| entry.metadata().default_model.clone());
        let model_config = crate::model_config::model_config_from_user_config(&provider, &model)
            .map_err(|e| format!("Invalid model '{model}' for provider '{provider}': {e}"))?;
        Ok((provider, model_config))
    }

    async fn authorize_start_agent(&self, session_id: &str) -> Result<(), String> {
        if self.caller_session(session_id).await?.session_type == SessionType::SubAgent {
            return Err("Delegated tasks cannot start agent sessions".to_string());
        }
        Ok(())
    }

    async fn caller_session(&self, session_id: &str) -> Result<Session, String> {
        self.context
            .session_manager
            .get_session(session_id, false)
            .await
            .map_err(|error| format!("Failed to get caller session: {error}"))
    }

    async fn authorize_send_message(
        &self,
        caller_session_id: &str,
        target_session_id: &str,
    ) -> Result<(), String> {
        let caller = self.caller_session(caller_session_id).await?;

        if target_session_id == caller_session_id {
            return Err("Cannot send a message to the orchestrator's own session".into());
        }

        if caller.session_type != SessionType::SubAgent {
            return Ok(());
        }

        let caller_parent_id = caller
            .parent_session_id
            .as_deref()
            .ok_or("Delegated tasks without a parent session cannot send messages")?;
        let target = self
            .context
            .session_manager
            .get_session(target_session_id, false)
            .await
            .map_err(|error| format!("Failed to get target session: {error}"))?;
        if target.session_type != SessionType::SubAgent
            || target.parent_session_id.as_deref() != Some(caller_parent_id)
        {
            return Err(
                "Delegated tasks can only send messages to sibling delegated sessions".into(),
            );
        }

        Ok(())
    }

    async fn handle_send_message(
        &self,
        parent_session_id: &str,
        parent_cancel: &CancellationToken,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        let args = arguments.ok_or("Missing arguments")?;
        let session_id = extract_string(&args, "session_id")?;
        let message_text = extract_string(&args, "message")?;

        self.authorize_send_message(parent_session_id, &session_id)
            .await?;
        self.refuse_archived(&session_id, "send it a message")
            .await?;

        let driver = self.require_session_driver(parent_session_id)?;
        let background = args
            .get("background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if background {
            prompt_in_background(driver, session_id.clone(), message_text);
            return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Sent to session {}. It is working on the message; use view_session to check on it.",
                session_id
            ))]));
        }
        let reply = driver
            .prompt(&session_id, &message_text, parent_cancel.clone())
            .await?;
        Ok(reply_result(&session_id, reply))
    }

    async fn hand_target(
        &self,
        caller_session_id: &str,
        args: &JsonObject,
    ) -> Result<String, String> {
        let Some(session_id) = optional_string(args, "session_id") else {
            return Ok(caller_session_id.to_string());
        };
        if session_id != caller_session_id {
            self.target_session(&session_id).await?;
        }
        Ok(session_id)
    }

    async fn target_session(&self, session_id: &str) -> Result<Session, String> {
        self.context
            .session_manager
            .get_session(session_id, false)
            .await
            .map_err(|error| format!("Failed to get session '{session_id}': {error}"))
    }

    /// The user's session list hides archived sessions, so whatever an agent does
    /// to one goes unseen; a prompt would also unarchive it behind the user's back.
    async fn refuse_archived(&self, session_id: &str, action: &str) -> Result<(), String> {
        if self.target_session(session_id).await?.archived_at.is_some() {
            return Err(format!(
                "Session {session_id} is archived, so it is hidden from the user's session list. Ask the user to unarchive it before you {action}."
            ));
        }
        Ok(())
    }

    async fn handle_raise_hand(
        &self,
        caller_session_id: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        let args = arguments.unwrap_or_default();
        let session_id = self.hand_target(caller_session_id, &args).await?;
        self.refuse_archived(&session_id, "raise its hand").await?;
        raised_hands::raise(&session_id, optional_string(&args, "reason"));
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Raised the hand of session {session_id}. The user sees a blinking hand on it until they open it."
        ))]))
    }

    async fn handle_lower_hand(
        &self,
        caller_session_id: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        let args = arguments.unwrap_or_default();
        let session_id = self.hand_target(caller_session_id, &args).await?;
        let text = if raised_hands::lower(&session_id) {
            format!("Lowered the hand of session {session_id}.")
        } else {
            format!("Session {session_id} had no hand raised.")
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    async fn handle_interrupt_agent(
        &self,
        caller_session_id: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        let args = arguments.ok_or("Missing arguments")?;
        let session_id = extract_string(&args, "session_id")?;

        self.require_session_driver(caller_session_id)?
            .interrupt(&session_id)
            .await
            .map_err(|e| format!("Failed to interrupt session '{}': {}", session_id, e))?;

        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Interrupted agent session '{}'.",
            session_id
        ))]))
    }
}

fn reply_result(session_id: &str, reply: String) -> CallToolResult {
    let text = if reply.is_empty() {
        "Agent completed without producing text output.".to_string()
    } else {
        format!("## Response from session {}\n\n{}", session_id, reply)
    };
    CallToolResult::success(vec![ContentBlock::text(text)])
}

fn prompt_in_background(driver: Arc<dyn SessionDriver>, session_id: String, message: String) {
    tokio::spawn(async move {
        if let Err(error) = driver
            .prompt(&session_id, &message, CancellationToken::new())
            .await
        {
            tracing::warn!(session_id, error, "Background orchestrator message failed");
        }
    });
}

fn agent_visible_session_messages(conversation: &Conversation) -> Vec<Message> {
    conversation
        .agent_visible_messages()
        .into_iter()
        .filter(|message| !message.is_turn_context())
        .collect()
}

#[async_trait]
impl PlatformExtension for OrchestratorClient {
    async fn list_tools(&self, session_id: &str) -> Result<Vec<Tool>, Error> {
        let mut tools = vec![
            Tool::new(
                "list_sessions".to_string(),
                "List agent sessions with their status (loaded, busy, idle). Archived sessions are left out, as in the user's session list. Returns the most recent 10 by default. Optionally filter by session type."
                    .to_string(),
                schema::<ListSessionsParams>(),
            ),
            Tool::new(
                "view_session".to_string(),
                "View a session's details and conversation. Mode 'first_last' (default) returns the first and last message. Mode 'summarize' calls the LLM to produce a conversation summary."
                    .to_string(),
                schema::<ViewSessionParams>(),
            ),
        ];

        if self.authorize_start_agent(session_id).await.is_ok() {
            tools.push(Tool::new(
                "start_agent".to_string(),
                "Start a new agent session with its own working directory. Runs on the current provider, model and backend unless you pass provider, model and/or backend. Returns a session_id for future interaction."
                    .to_string(),
                schema::<StartAgentParams>(),
            ));
            tools.push(Tool::new(
                "set_trial".to_string(),
                "File an existing session under a trial (an experiment run as many sessions, such as a model comparison), or take it out of one. The user's session list keeps trial sessions under a heading of their own, away from the user's work, its switcher ranks them last, and goose stops retitling them. To start a session in a trial, pass trial to start_agent instead."
                    .to_string(),
                schema::<SetTrialParams>(),
            ));
        }

        tools.extend([
            Tool::new(
                "send_message".to_string(),
                "Send a message to an existing agent session and get the response. Returns an error if the agent is currently busy or its session is archived."
                    .to_string(),
                schema::<SendMessageParams>(),
            ),
            Tool::new(
                "interrupt_agent".to_string(),
                "Interrupt a busy agent by cancelling its current operation."
                    .to_string(),
                schema::<InterruptAgentParams>(),
            ),
            Tool::new(
                "raise_hand".to_string(),
                "Ask the user to look at a session: its marker in the user's session list becomes a blinking hand until the user opens it. Use it when the user, or another session, asks you to get the user's attention, or when the user must act in this session in particular. Raises your own session's hand unless you pass session_id. Fails for an archived session, which the user's session list hides."
                    .to_string(),
                schema::<RaiseHandParams>(),
            ),
            Tool::new(
                "lower_hand".to_string(),
                "Lower a hand raised with raise_hand before the user opens the session, once it no longer needs the user. Lowers your own session's hand unless you pass session_id."
                    .to_string(),
                schema::<LowerHandParams>(),
            ),
        ]);

        Ok(tools)
    }

    async fn call_tool(
        &self,
        ctx: &ToolCallContext,
        name: &str,
        arguments: Option<JsonObject>,
        cancel_token: CancellationToken,
    ) -> Result<CallToolResult, Error> {
        let result = match name {
            "list_sessions" => self.handle_list_sessions(&ctx.session_id, arguments).await,
            "view_session" => self.handle_view_session(&ctx.session_id, arguments).await,
            "start_agent" => self.handle_start_agent(&ctx.session_id, arguments).await,
            "set_trial" => self.handle_set_trial(&ctx.session_id, arguments).await,
            "send_message" => {
                self.handle_send_message(&ctx.session_id, &cancel_token, arguments)
                    .await
            }
            "interrupt_agent" => {
                self.handle_interrupt_agent(&ctx.session_id, arguments)
                    .await
            }
            "raise_hand" => self.handle_raise_hand(&ctx.session_id, arguments).await,
            "lower_hand" => self.handle_lower_hand(&ctx.session_id, arguments).await,
            _ => Err(format!("Unknown tool: {}", name)),
        };

        match result {
            Ok(result) => Ok(result),
            Err(error) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error: {}",
                error
            ))])),
        }
    }

    fn get_info(&self) -> Option<&InitializeResult> {
        Some(&self.info)
    }
}

fn schema<T: JsonSchema>() -> JsonObject {
    let mut obj = serde_json::to_value(schema_for!(T))
        .map(|v| v.as_object().unwrap().clone())
        .expect("valid schema");
    obj.entry("properties")
        .or_insert_with(|| serde_json::json!({}));
    obj
}

/// The backend a new claude-acp session records as its own, and the model last
/// used on it when one was asked for by name.
///
/// Without a request, a child on the caller's provider inherits the caller's own
/// choice, so a session spawned from one on the token account stays there; a
/// caller that made no choice leaves the child on the saved default too.
fn child_backend(
    caller: &Session,
    child_provider: &str,
    requested: Option<String>,
    model_given: bool,
) -> Result<(Option<LlmBackendKind>, Option<String>), String> {
    let Some(id) = requested else {
        let inherited = (provider_name_for(caller).ok().as_deref() == Some(child_provider))
            .then(|| LlmBackendChoice::of(&caller.extension_data))
            .flatten();
        return Ok((inherited, None));
    };
    if child_provider != CLAUDE_ACP_PROVIDER_NAME {
        return Err(format!(
            "backend applies only to {CLAUDE_ACP_PROVIDER_NAME} sessions, not {child_provider}"
        ));
    }
    let kind = backend_kind(&id).ok_or_else(|| {
        format!("Unknown backend '{id}'. Use \"anthropic\", \"token_account\" or \"vertex\".")
    })?;
    let settings = load_settings(Config::global(), child_provider);
    settings.backend(kind).map_err(|e| e.to_string())?;
    let remembered = settings.model_for(kind).map(str::to_string);
    if !model_given && remembered.is_none() && settings.requires_model(kind) {
        return Err(format!(
            "Pass a model for backend '{id}': it serves only the models enabled for it"
        ));
    }
    Ok((Some(kind), remembered.filter(|_| !model_given)))
}

fn optional_string(args: &JsonObject, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_string(args: &JsonObject, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Missing or invalid '{}'", key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::message::MessageContent;
    use crate::session::SessionManager;
    use rmcp::model::{Annotations, Role, TextContent};

    fn client_for(
        session_manager: Arc<SessionManager>,
        _session: Option<crate::session::Session>,
    ) -> OrchestratorClient {
        OrchestratorClient::new(PlatformExtensionContext {
            extension_manager: None,
            providers: Default::default(),
            session_manager,
            scheduler: None,
        })
        .unwrap()
    }

    async fn create_session(
        session_manager: &SessionManager,
        working_dir: &std::path::Path,
        session_type: SessionType,
    ) -> crate::session::Session {
        session_manager
            .create_session(
                working_dir.to_path_buf(),
                "orchestrator test".to_string(),
                session_type,
                GooseMode::default(),
            )
            .await
            .unwrap()
    }

    async fn create_subagent_session(
        session_manager: &SessionManager,
        working_dir: &std::path::Path,
        parent_session_id: &str,
    ) -> crate::session::Session {
        let session = create_session(session_manager, working_dir, SessionType::SubAgent).await;
        session_manager
            .update(&session.id)
            .parent_session_id(Some(parent_session_id.to_string()))
            .apply()
            .await
            .unwrap();
        session_manager
            .get_session(&session.id, false)
            .await
            .unwrap()
    }

    async fn start_agent(
        client: &OrchestratorClient,
        session_id: &str,
        working_dir: &std::path::Path,
    ) -> CallToolResult {
        let arguments = serde_json::json!({
            "working_dir": working_dir.to_string_lossy(),
        })
        .as_object()
        .unwrap()
        .clone();
        client
            .call_tool(
                &ToolCallContext::new(session_id.to_string(), None, None),
                "start_agent",
                Some(arguments),
                CancellationToken::default(),
            )
            .await
            .unwrap()
    }

    fn send_message_arguments(session_id: &str) -> JsonObject {
        serde_json::json!({
            "session_id": session_id,
            "message": "invoke a privileged tool",
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn first_last_projection_drops_hidden_endpoints_and_content() {
        let user_only = |text: &str| {
            MessageContent::Text(
                TextContent::new(text)
                    .with_annotations(Annotations::default().with_audience(vec![Role::User])),
            )
        };
        let conversation = Conversation::new_unvalidated([
            Message::assistant().with_content(user_only("hidden first")),
            Message::user().with_text("visible first"),
            Message::assistant()
                .with_content(user_only("hidden block"))
                .with_text("visible last"),
            Message::assistant().with_content(user_only("hidden last")),
        ]);

        let messages = agent_visible_session_messages(&conversation);

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].as_concat_text(), "visible first");
        assert_eq!(messages[1].as_concat_text(), "visible last");
    }

    #[tokio::test]
    async fn subagent_direct_call_cannot_persist_peer_user_session() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let subagent =
            create_session(&session_manager, temp_dir.path(), SessionType::SubAgent).await;
        let client = client_for(Arc::clone(&session_manager), Some(subagent.clone()));

        let result = start_agent(&client, &subagent.id, temp_dir.path()).await;

        assert!(result.is_error.unwrap_or(false));
        assert!(session_manager
            .list_sessions_by_types(&[SessionType::User])
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn start_agent_listing_is_scoped_to_authorized_callers() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let user = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let subagent =
            create_session(&session_manager, temp_dir.path(), SessionType::SubAgent).await;
        let client = client_for(Arc::clone(&session_manager), Some(user.clone()));

        assert!(client.authorize_start_agent(&user.id).await.is_ok());
        let user_tools = client.list_tools(&user.id).await.unwrap();
        assert!(user_tools.iter().any(|tool| tool.name == "start_agent"));

        for session_id in [&subagent.id, "missing-session"] {
            let tools = client.list_tools(session_id).await.unwrap();
            assert!(tools.iter().all(|tool| tool.name != "start_agent"));
            assert!(tools.iter().any(|tool| tool.name == "send_message"));
        }

        assert!(client
            .authorize_start_agent("missing-session")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn unknown_caller_cannot_persist_user_session() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let client = client_for(Arc::clone(&session_manager), None);

        let result = start_agent(&client, "missing-session", temp_dir.path()).await;

        assert!(result.is_error.unwrap_or(false));
        assert!(session_manager
            .list_sessions_by_types(&[SessionType::User])
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn subagent_cannot_send_message_to_parent_user_session() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let user = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let subagent = create_subagent_session(&session_manager, temp_dir.path(), &user.id).await;
        let client = client_for(Arc::clone(&session_manager), Some(subagent.clone()));

        let error = client
            .handle_send_message(
                &subagent.id,
                &CancellationToken::default(),
                Some(send_message_arguments(&user.id)),
            )
            .await
            .unwrap_err();

        assert_eq!(
            error,
            "Delegated tasks can only send messages to sibling delegated sessions"
        );
        assert_eq!(
            session_manager
                .get_session(&user.id, true)
                .await
                .unwrap()
                .message_count,
            0
        );
    }

    #[tokio::test]
    async fn subagent_can_send_message_to_sibling_session() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let parent = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let caller = create_subagent_session(&session_manager, temp_dir.path(), &parent.id).await;
        let target = create_subagent_session(&session_manager, temp_dir.path(), &parent.id).await;
        let client = client_for(Arc::clone(&session_manager), Some(caller.clone()));

        assert!(client
            .authorize_send_message(&caller.id, &target.id)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn subagent_cannot_send_message_across_delegation_trees() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller_parent =
            create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let target_parent =
            create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let caller =
            create_subagent_session(&session_manager, temp_dir.path(), &caller_parent.id).await;
        let target =
            create_subagent_session(&session_manager, temp_dir.path(), &target_parent.id).await;
        let client = client_for(Arc::clone(&session_manager), Some(caller.clone()));

        let error = client
            .handle_send_message(
                &caller.id,
                &CancellationToken::default(),
                Some(send_message_arguments(&target.id)),
            )
            .await
            .unwrap_err();

        assert_eq!(
            error,
            "Delegated tasks can only send messages to sibling delegated sessions"
        );
        assert_eq!(
            session_manager
                .get_session(&target.id, true)
                .await
                .unwrap()
                .message_count,
            0
        );
    }

    #[tokio::test]
    async fn subagent_cannot_send_message_to_descendant_session() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let parent = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let caller = create_subagent_session(&session_manager, temp_dir.path(), &parent.id).await;
        let descendant =
            create_subagent_session(&session_manager, temp_dir.path(), &caller.id).await;
        let client = client_for(Arc::clone(&session_manager), Some(caller.clone()));

        let error = client
            .authorize_send_message(&caller.id, &descendant.id)
            .await
            .unwrap_err();

        assert_eq!(
            error,
            "Delegated tasks can only send messages to sibling delegated sessions"
        );
    }

    #[tokio::test]
    async fn subagent_without_parent_cannot_send_message() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = create_session(&session_manager, temp_dir.path(), SessionType::SubAgent).await;
        let target = create_session(&session_manager, temp_dir.path(), SessionType::SubAgent).await;
        let client = client_for(Arc::clone(&session_manager), Some(caller.clone()));

        let error = client
            .authorize_send_message(&caller.id, &target.id)
            .await
            .unwrap_err();

        assert_eq!(
            error,
            "Delegated tasks without a parent session cannot send messages"
        );
    }

    #[tokio::test]
    async fn user_can_send_message_to_user_session() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let target = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let client = client_for(Arc::clone(&session_manager), Some(caller.clone()));

        assert!(client
            .authorize_send_message(&caller.id, &target.id)
            .await
            .is_ok());
    }

    async fn caller_on(
        session_manager: &SessionManager,
        working_dir: &std::path::Path,
        provider: &str,
        model: &str,
    ) -> crate::session::Session {
        let session = create_session(session_manager, working_dir, SessionType::User).await;
        session_manager
            .update(&session.id)
            .provider_name(provider)
            .model_config(oi_kit_providers::model::ModelConfig::new(model))
            .apply()
            .await
            .unwrap();
        session
    }

    #[tokio::test]
    async fn child_inherits_caller_provider_and_model_by_default() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = caller_on(&session_manager, temp_dir.path(), "openai", "gpt-caller").await;
        let client = client_for(Arc::clone(&session_manager), None);

        let (provider, model_config) = client
            .child_provider_and_model(&caller.id, None, None)
            .await
            .unwrap();

        assert_eq!(provider, "openai");
        assert_eq!(model_config.model_name, "gpt-caller");
    }

    #[tokio::test]
    async fn child_can_choose_another_model_on_the_caller_provider() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = caller_on(&session_manager, temp_dir.path(), "openai", "gpt-caller").await;
        let client = client_for(Arc::clone(&session_manager), None);

        let (provider, model_config) = client
            .child_provider_and_model(&caller.id, None, Some("gpt-child".to_string()))
            .await
            .unwrap();

        assert_eq!(provider, "openai");
        assert_eq!(model_config.model_name, "gpt-child");
    }

    #[tokio::test]
    async fn child_can_choose_another_provider_and_model() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = caller_on(&session_manager, temp_dir.path(), "openai", "gpt-caller").await;
        let client = client_for(Arc::clone(&session_manager), None);

        let (provider, model_config) = client
            .child_provider_and_model(
                &caller.id,
                Some("anthropic".to_string()),
                Some("claude-child".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(provider, "anthropic");
        assert_eq!(model_config.model_name, "claude-child");
    }

    #[tokio::test]
    async fn child_rejects_unknown_provider() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = caller_on(&session_manager, temp_dir.path(), "openai", "gpt-caller").await;
        let client = client_for(Arc::clone(&session_manager), None);

        let error = client
            .child_provider_and_model(&caller.id, Some("no-such-provider".to_string()), None)
            .await
            .unwrap_err();

        assert!(
            error.contains("Unknown provider: no-such-provider"),
            "{error}"
        );
    }

    async fn claude_caller(
        session_manager: &SessionManager,
        working_dir: &std::path::Path,
        choice: Option<LlmBackendKind>,
    ) -> crate::session::Session {
        let session = caller_on(session_manager, working_dir, "claude-acp", "opus").await;
        if let Some(backend) = choice {
            let mut extension_data = session.extension_data.clone();
            LlmBackendChoice::chosen(backend)
                .to_extension_data(&mut extension_data)
                .unwrap();
            session_manager
                .update(&session.id)
                .extension_data(extension_data)
                .apply()
                .await
                .unwrap();
        }
        session_manager
            .get_session(&session.id, false)
            .await
            .unwrap()
    }

    /// A session spawned from one on the token account stays on it, so a
    /// fan-out started while the main login is spent does not land back there.
    #[tokio::test]
    async fn child_inherits_the_callers_backend_choice() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = SessionManager::new(temp_dir.path().to_path_buf());
        let caller = claude_caller(
            &session_manager,
            temp_dir.path(),
            Some(LlmBackendKind::TokenAccount),
        )
        .await;

        assert_eq!(
            child_backend(&caller, "claude-acp", None, false).unwrap(),
            (Some(LlmBackendKind::TokenAccount), None)
        );
        assert_eq!(
            child_backend(&caller, "openai", None, false).unwrap(),
            (None, None)
        );
    }

    #[tokio::test]
    async fn a_caller_without_a_choice_leaves_the_child_on_the_default() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = SessionManager::new(temp_dir.path().to_path_buf());
        let caller = claude_caller(&session_manager, temp_dir.path(), None).await;

        assert_eq!(
            child_backend(&caller, "claude-acp", None, false).unwrap(),
            (None, None)
        );
    }

    #[tokio::test]
    async fn a_backend_applies_only_to_claude_acp() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = SessionManager::new(temp_dir.path().to_path_buf());
        let caller = claude_caller(&session_manager, temp_dir.path(), None).await;

        let error =
            child_backend(&caller, "openai", Some("vertex".to_string()), false).unwrap_err();
        assert!(error.contains("only to claude-acp"), "{error}");

        let error =
            child_backend(&caller, "claude-acp", Some("bedrock".to_string()), false).unwrap_err();
        assert!(error.contains("Unknown backend 'bedrock'"), "{error}");
    }

    #[tokio::test]
    async fn unknown_caller_cannot_send_message() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let target = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let client = client_for(Arc::clone(&session_manager), None);

        let error = client
            .authorize_send_message("missing-session", &target.id)
            .await
            .unwrap_err();

        assert!(error.starts_with("Failed to get caller session:"));
    }

    async fn call(
        client: &OrchestratorClient,
        caller: &str,
        tool: &str,
        arguments: serde_json::Value,
    ) -> CallToolResult {
        client
            .call_tool(
                &ToolCallContext::new(caller.to_string(), None, None),
                tool,
                arguments.as_object().cloned(),
                CancellationToken::default(),
            )
            .await
            .unwrap()
    }

    fn hand_of(session_id: &str) -> Option<raised_hands::RaisedHand> {
        raised_hands::all()
            .into_iter()
            .find(|hand| hand.session_id == session_id)
    }

    #[tokio::test]
    async fn set_trial_files_a_session_and_takes_it_out_again() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let child = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let client = client_for(Arc::clone(&session_manager), None);
        let trial_of = |session_manager: Arc<SessionManager>, id: String| async move {
            TrialState::of(&session_manager.get_session(&id, false).await.unwrap())
        };

        let filed = call(
            &client,
            &caller.id,
            "set_trial",
            serde_json::json!({ "session_id": child.id, "trial": " savant-vs-opus " }),
        )
        .await;
        assert_ne!(filed.is_error, Some(true));
        assert_eq!(
            trial_of(Arc::clone(&session_manager), child.id.clone())
                .await
                .as_deref(),
            Some("savant-vs-opus")
        );

        call(
            &client,
            &caller.id,
            "set_trial",
            serde_json::json!({ "session_id": child.id }),
        )
        .await;
        assert_eq!(
            trial_of(Arc::clone(&session_manager), child.id.clone()).await,
            None
        );
    }

    #[tokio::test]
    async fn delegated_tasks_cannot_set_a_trial() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let target = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let subagent = create_subagent_session(&session_manager, temp_dir.path(), &target.id).await;
        let client = client_for(Arc::clone(&session_manager), None);

        let result = call(
            &client,
            &subagent.id,
            "set_trial",
            serde_json::json!({ "session_id": target.id, "trial": "t" }),
        )
        .await;
        assert_eq!(result.is_error, Some(true));
        let tools = client.list_tools(&subagent.id).await.unwrap();
        assert!(tools.iter().all(|tool| tool.name != "set_trial"));
    }

    #[tokio::test]
    async fn raise_hand_defaults_to_the_caller_and_lower_hand_takes_it_down() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let client = client_for(Arc::clone(&session_manager), None);

        let raised = call(
            &client,
            &caller.id,
            "raise_hand",
            serde_json::json!({ "reason": "session 7 asked for you" }),
        )
        .await;
        assert_ne!(raised.is_error, Some(true));
        assert_eq!(
            hand_of(&caller.id).and_then(|hand| hand.reason).as_deref(),
            Some("session 7 asked for you")
        );

        call(&client, &caller.id, "lower_hand", serde_json::json!({})).await;
        assert_eq!(hand_of(&caller.id), None);
    }

    #[tokio::test]
    async fn raise_hand_reaches_another_session_but_not_a_missing_one() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let target = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let client = client_for(Arc::clone(&session_manager), None);

        call(
            &client,
            &caller.id,
            "raise_hand",
            serde_json::json!({ "session_id": target.id }),
        )
        .await;
        assert!(hand_of(&target.id).is_some());
        assert_eq!(hand_of(&caller.id), None);
        raised_hands::lower(&target.id);

        let missing = call(
            &client,
            &caller.id,
            "raise_hand",
            serde_json::json!({ "session_id": "no-such-session" }),
        )
        .await;
        assert_eq!(missing.is_error, Some(true));
        assert_eq!(hand_of("no-such-session"), None);
    }

    #[tokio::test]
    async fn every_caller_can_raise_a_hand() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let user = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let subagent = create_subagent_session(&session_manager, temp_dir.path(), &user.id).await;
        let client = client_for(Arc::clone(&session_manager), None);

        for session in [&user, &subagent] {
            let tools = client.list_tools(&session.id).await.unwrap();
            for name in ["raise_hand", "lower_hand"] {
                assert!(tools.iter().any(|tool| tool.name == name));
            }
        }
    }

    async fn archive(session_manager: &SessionManager, session_id: &str) {
        session_manager
            .update(session_id)
            .archived_at(Some(chrono::Utc::now()))
            .apply()
            .await
            .unwrap();
    }

    fn result_text(result: &CallToolResult) -> String {
        serde_json::to_string(&result.content).unwrap()
    }

    #[tokio::test]
    async fn view_session_reports_an_archived_session_that_list_sessions_hides() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let target = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        archive(&session_manager, &target.id).await;
        let client = client_for(Arc::clone(&session_manager), None);

        let viewed = call(
            &client,
            &caller.id,
            "view_session",
            serde_json::json!({ "session_id": target.id }),
        )
        .await;
        assert_ne!(viewed.is_error, Some(true));
        assert!(result_text(&viewed).contains("Status: 📦 archived"));

        let listed =
            result_text(&call(&client, &caller.id, "list_sessions", serde_json::json!({})).await);
        assert!(listed.contains(&caller.id));
        assert!(!listed.contains(&target.id));
    }

    #[tokio::test]
    async fn raise_hand_and_send_message_refuse_an_archived_session() {
        let temp_dir = tempfile::tempdir().unwrap();
        let session_manager = Arc::new(SessionManager::new(temp_dir.path().to_path_buf()));
        let caller = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        let target = create_session(&session_manager, temp_dir.path(), SessionType::User).await;
        archive(&session_manager, &target.id).await;
        let client = client_for(Arc::clone(&session_manager), None);

        let raised = call(
            &client,
            &caller.id,
            "raise_hand",
            serde_json::json!({ "session_id": target.id }),
        )
        .await;
        assert_eq!(raised.is_error, Some(true));
        assert!(result_text(&raised).contains("is archived"));
        assert_eq!(hand_of(&target.id), None);

        let sent = call(
            &client,
            &caller.id,
            "send_message",
            serde_json::Value::Object(send_message_arguments(&target.id)),
        )
        .await;
        assert_eq!(sent.is_error, Some(true));
        assert!(result_text(&sent).contains("is archived"));
        assert!(session_manager
            .get_session(&target.id, false)
            .await
            .unwrap()
            .archived_at
            .is_some());
    }
}
